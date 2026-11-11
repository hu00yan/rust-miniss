//! Shard-local (thread-per-core) synchronization primitives.
//!
//! Every type in this module is `!Send` and `!Sync` on purpose. A primitive
//! obtained on one shard can only be used on that shard, which is exactly the
//! thread-per-core execution model (AGENTS.md MUST #1–#3): no locks, no
//! atomics, no cross-thread hand-off, no reactor dependency. Internally the
//! primitives are `Rc`/`Cell`/`RefCell` state machines plus a per-primitive
//! FIFO queue of local wakers — the same construction monoio's `local-sync`
//! uses.
//!
//! The public API is ours (this module), not the dependency's:
//! [`oneshot`], [`mpsc`] and [`Semaphore`] are thin wrappers over the vetted
//! `local-sync` crate (owner ruling 2026-11-11: reuse vetted crates, do not
//! hand-roll), while [`watch`], [`Notify`], [`Mutex`] and [`RwLock`] are
//! implemented here because `local-sync` 0.1.1 does not ship them.
//!
//! # Choosing a sharing tool (owner ruling 2026-11-11)
//!
//! Locks in a thread-per-core runtime are a design smell, not a default.
//! Everything here is uncontended bookkeeping (no atomic instructions —
//! tokio's `Send` locks cannot say that), but needing *any* shared-mutable
//! primitive means ownership was not transferred where it could have been.
//! Reach for tools in this order:
//!
//! 1. **Ownership transfer first.** Pass the state, send it through
//!    [`mpsc`]/[`oneshot`], or keep it in a `Cell`. No sharing, no primitive.
//! 2. **`Rc<RefCell<T>>` for plain shared-mutable state** — the tonic case:
//!    one service `Clone` per connection, same shard, shared counters or
//!    cache tables. Legal exactly when every borrow is short and **never
//!    held across `.await`**. Conflict is a `borrow_mut` panic, which is a
//!    programming bug, not a runtime condition to handle.
//! 3. **[`Mutex`]/[`RwLock`] only when state must be held across `.await`
//!    under contention** — e.g. read shared state, `.await` one I/O, write
//!    back, with several tasks interleaving. There `RefCell` is not a style
//!    violation but a correctness bug (panic); the async mutex exists to
//!    replace that bug with a queue, not to replace `RefCell`.
//!
//! # Cross-shard communication is NOT in this module
//!
//! Nothing here can move data between shards, and nothing here should be
//! reached for to do so. Cross-core traffic is contract-reserved to two shapes
//! (AGENTS.md MUST NOT #11):
//!
//! * the bounded control-plane inbox (`CoreMessage`, including
//!   `CoreMessage::StartTask` construction recipes — factories are `Send`,
//!   futures are built and polled only on the owner shard), and
//! * SPMR monitoring slots (shard-private write, global read).
//!
//! Sharing a `sync` primitive across shards requires a `Send` primitive, which
//! this module deliberately does not provide. A work item that wants one is
//! asking for a design change, not for a facade method.
//!
//! # Semantics mapping (AGENTS.md MUST #10)
//!
//! Each primitive documents its own table in the "Semantics mapping" section of
//! its module docs: tokio semantics → miniss semantics → wait/blocking
//! difference → pinning test. All pinning tests live in
//! `tests/sync_primitives.rs` and fail (never hang) if the promise is removed:
//! they are driven by a deterministic bounded poller, not by a timeout.
//!
//! # Verification of the `local-sync` claim
//!
//! `local-sync` 0.1.1 was inspected at the source level before being depended
//! on: `oneshot::{Sender, Receiver}` hold `Rc<Inner>`, `mpsc::bounded::{Tx, Rx}`
//! hold `Rc` channel state, and `semaphore::Semaphore` holds a `RefCell`-based
//! inner with a `NonNull`-linked waiter list. The only `unsafe impl Send/Sync`
//! in the crate are on its internal `LinkedList`/`Pointers` helpers bounded by
//! `T: Send`/`T: Sync`; no public type is manually marked `Send`. The
//! `!Send`/`!Sync` claim is additionally pinned at compile time by
//! `static_assertions::assert_not_impl_any!` in
//! `tests/sync_primitives.rs::sync_primitives_are_not_send_or_sync`.
//!
//! ```
//! use rust_miniss::sync::oneshot;
//!
//! // Handoff between two tasks on the same shard.
//! fn make() -> (oneshot::Sender<u8>, oneshot::Receiver<u8>) {
//!     oneshot::channel()
//! }
//! let (tx, _rx) = make();
//! assert!(tx.send(1).is_ok());
//! ```

use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::poll_fn;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

// ─── Local waker queue ──────────────────────────────────────────────────────
//
// One `WaitSlot` per waiting future, one `WaitQueue` per condition. Wakers are
// only ever touched from the owning shard's thread; the queue holds `Weak`
// references so a dropped (cancelled) future removes itself on the next wake
// without any bookkeeping in its `Drop`.

/// Waker slot owned by one waiting future.
#[derive(Default)]
struct WaitSlot {
    waker: RefCell<Option<Waker>>,
    /// Set when a wake is handed to this waiter (`Notify` reads it to tell a
    /// real notification from a spurious poll).
    notified: Cell<bool>,
}

impl WaitSlot {
    fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }
}

/// FIFO queue of local waiters for one condition.
///
/// Not a channel: it carries no data and stores no permits. It exists so a
/// primitive can register "wake me when this changes" without locks.
#[derive(Default)]
struct WaitQueue {
    slots: RefCell<Vec<Weak<WaitSlot>>>,
}

impl WaitQueue {
    /// Register (or refresh) the waker for `slot`. Idempotent per slot.
    fn register(&self, slot: &Rc<WaitSlot>, cx: &Context<'_>) {
        *slot.waker.borrow_mut() = Some(cx.waker().clone());
        let mut slots = self.slots.borrow_mut();
        let ptr = Rc::as_ptr(slot);
        if !slots.iter().any(|weak| weak.as_ptr() == ptr) {
            slots.push(Rc::downgrade(slot));
        }
    }

    /// Take the waker of the oldest live waiter, marking its slot as notified.
    fn take_oldest(&self) -> Option<(Rc<WaitSlot>, Waker)> {
        let mut slots = self.slots.borrow_mut();
        let mut found = None;
        slots.retain(|weak| match weak.upgrade() {
            Some(slot) => {
                if found.is_none() {
                    let waker = slot.waker.borrow_mut().take();
                    if let Some(waker) = waker {
                        found = Some((slot, waker));
                    }
                }
                true
            }
            // Cancelled future: drop the dead entry (there is no explicit
            // cleanup in `Drop`, so this is the only place it is reclaimed).
            None => false,
        });
        found
    }

    /// Wake every live waiter. Wakers are collected before being called so a
    /// wake cannot re-enter this queue's `RefCell` borrow while it is held.
    fn wake_all(&self) {
        let wakers: Vec<(Rc<WaitSlot>, Waker)> = {
            let mut slots = self.slots.borrow_mut();
            let mut collected = Vec::new();
            slots.retain(|weak| match weak.upgrade() {
                Some(slot) => {
                    let waker = slot.waker.borrow_mut().take();
                    if let Some(waker) = waker {
                        collected.push((slot, waker));
                    }
                    true
                }
                None => false,
            });
            collected
        };
        for (slot, waker) in wakers {
            slot.notified.set(true);
            waker.wake();
        }
    }

    /// Wake the oldest live waiter. Returns `true` if a waiter was woken.
    fn wake_one(&self) -> bool {
        match self.take_oldest() {
            Some((slot, waker)) => {
                slot.notified.set(true);
                waker.wake();
                true
            }
            None => false,
        }
    }
}

// ─── oneshot ────────────────────────────────────────────────────────────────

/// A single-value, single-use channel (facade over `local-sync`).
///
/// # Semantics mapping
///
/// | tokio semantics | miniss semantics | wait/blocking difference | pinning test |
/// |---|---|---|---|
/// | `oneshot::channel::<T>()` → `(Sender, Receiver)` | same | none | `oneshot_hands_off_exactly_one_value` |
/// | `Sender::send(t)` consumes the sender, returns `Err(t)` when the receiver is gone | same (delegated) | none, never blocks | `oneshot_send_fails_after_receiver_dropped` |
/// | `Receiver: Future<Output = Result<T, RecvError>>`, `Err` when the sender is dropped without sending | same | async wait, waker-only | `oneshot_receiver_errors_when_sender_dropped` |
/// | `Receiver::try_recv` → `Ok(v)` / `Err(Empty)` / `Err(Closed)` | same | none | `oneshot_try_recv_reports_empty_then_value` |
/// | `Sender::is_closed` / `poll_closed` | same | none | `oneshot_sender_observes_receiver_close` |
/// | `Receiver::close` discards the value; a later send fails | same | none | `oneshot_receiver_close_discards` |
pub mod oneshot {
    use super::{Context, Future, Pin, Poll};

    pub use local_sync::oneshot::error::{RecvError, TryRecvError};
    use std::fmt;

    /// Sending half. Consumed by [`send`](Sender::send).
    pub struct Sender<T>(local_sync::oneshot::Sender<T>);

    /// Receiving half; a `Future` that resolves once.
    pub struct Receiver<T>(local_sync::oneshot::Receiver<T>);

    /// Create a one-shot channel.
    pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let (tx, rx) = local_sync::oneshot::channel();
        (Sender(tx), Receiver(rx))
    }

    impl<T> Sender<T> {
        /// Send the single value. Returns it back if the receiver is gone.
        ///
        /// Never blocks: a oneshot send needs no capacity.
        pub fn send(self, value: T) -> Result<(), T> {
            self.0.send(value)
        }

        /// Whether the receiving half has been dropped or closed.
        pub fn is_closed(&self) -> bool {
            self.0.is_closed()
        }

        /// Resolve when the receiver closes; read it with [`poll_closed`].
        ///
        /// [`poll_closed`]: Sender::poll_closed
        pub fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
            self.0.poll_closed(cx)
        }
    }

    impl<T> Receiver<T> {
        /// Close the channel, making a later send fail.
        pub fn close(&mut self) {
            self.0.close();
        }

        /// Non-blocking receive.
        pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
            self.0.try_recv()
        }
    }

    impl<T> Future for Receiver<T> {
        type Output = Result<T, RecvError>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.get_mut();
            Pin::new(&mut this.0).poll(cx)
        }
    }

    impl<T> fmt::Debug for Sender<T>
    where
        T: fmt::Debug,
    {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("oneshot::Sender").finish_non_exhaustive()
        }
    }

    impl<T> fmt::Debug for Receiver<T>
    where
        T: fmt::Debug,
    {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("oneshot::Receiver").finish_non_exhaustive()
        }
    }
}

// ─── mpsc (bounded) ─────────────────────────────────────────────────────────

/// Multi-producer, single-consumer **bounded** channel (facade over
/// `local-sync`).
///
/// There is no unbounded variant here on purpose: unbounded data-plane queues
/// are forbidden by AGENTS.md MUST NOT #5 because they hide backpressure.
///
/// # Semantics mapping
///
/// | tokio semantics | miniss semantics | wait/blocking difference | pinning test |
/// |---|---|---|---|
/// | `mpsc::channel::<T>(n)`, `n >= 1` (0 panics) | `mpsc::bounded::<T>(n)`, `n == 0` panics with an explicit message | none | `mpsc_zero_capacity_is_rejected` |
/// | `Sender::send(t).await` waits for capacity | same (delegated) | async wait only while the buffer is full | `mpsc_send_waits_for_capacity` |
/// | `Receiver::recv().await -> Option<T>`, `None` once all senders dropped | same | async wait | `mpsc_recv_yields_values_then_none` |
/// | `Sender::clone`, `Receiver::recv(&mut self)` | same | none | `mpsc_send_waits_for_capacity` |
/// | `Receiver::close()` stops further sends | same | none | `mpsc_close_rejects_further_sends` |
/// | `Sender::try_send`, `capacity()`, `len()`, `is_closed()` | **not provided** (no `try_send`/`capacity` in `local-sync` 0.1.1); `is_closed()` is | `try_send` callers must use `send().await` | `mpsc_close_rejects_further_sends` (pins `is_closed`) |
pub mod mpsc {
    use super::{Context, Poll};

    pub use local_sync::mpsc::{SendError, TryRecvError};

    /// Bounded channel capacity must be non-zero, matching tokio.
    const MIN_CAPACITY: usize = 1;

    /// Create a bounded channel with room for `buffer` values.
    ///
    /// # Panics
    ///
    /// Panics if `buffer` is zero (`tokio::sync::mpsc::channel(0)` panics for
    /// the same reason: a zero-capacity rendezvous would be a different
    /// primitive, not a bounded channel).
    pub fn bounded<T>(buffer: usize) -> (Sender<T>, Receiver<T>) {
        assert!(
            buffer >= MIN_CAPACITY,
            "mpsc::bounded requires a capacity of at least 1 (tokio panics on channel(0) too)"
        );
        let (tx, rx) = local_sync::mpsc::bounded::channel(buffer);
        (Sender(tx), Receiver(rx))
    }

    /// Cloneable sending half.
    pub struct Sender<T>(local_sync::mpsc::bounded::Tx<T>);

    /// Receiving half.
    pub struct Receiver<T>(local_sync::mpsc::bounded::Rx<T>);

    impl<T> Sender<T> {
        /// Send one value, waiting while the buffer is full.
        pub async fn send(&self, value: T) -> Result<(), SendError> {
            self.0.send(value).await
        }

        /// Whether the receiver has been closed or dropped.
        pub fn is_closed(&self) -> bool {
            self.0.is_closed()
        }

        /// Whether both senders belong to the same channel.
        pub fn same_channel(&self, other: &Self) -> bool {
            self.0.same_channel(&other.0)
        }
    }

    impl<T> Clone for Sender<T> {
        fn clone(&self) -> Self {
            Self(self.0.clone())
        }
    }

    impl<T> Receiver<T> {
        /// Receive the next value; `None` once every sender is gone.
        pub async fn recv(&mut self) -> Option<T> {
            self.0.recv().await
        }

        /// Poll-based receive for hand-written state machines.
        pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>> {
            self.0.poll_recv(cx)
        }

        /// Non-blocking receive.
        pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
            self.0.try_recv()
        }

        /// Close the channel; pending and future sends fail.
        pub fn close(&mut self) {
            self.0.close()
        }
    }
}

// ─── Semaphore ──────────────────────────────────────────────────────────────

/// Counting semaphore with FIFO waiters (facade over `local-sync`).
///
/// Cloning a `Semaphore` yields another handle to the *same* semaphore (an
/// `Rc` clone, not a new semaphore), so `Rc<Semaphore>` is unnecessary.
///
/// # Semantics mapping
///
/// | tokio semantics | miniss semantics | wait/blocking difference | pinning test |
/// |---|---|---|---|
/// | `Semaphore::new(n)` | same | none | `semaphore_acquire_release_roundtrip` |
/// | `acquire().await -> Result<SemaphorePermit, AcquireError>` | same, permit borrows the semaphore | async wait while no permits | `semaphore_acquire_waits_until_add_permits` |
/// | `try_acquire()` → `Err(TryAcquireError::NoPermits)` / `Err(Closed)` | same | none | `semaphore_try_acquire_reports_no_permits` |
/// | `add_permits(n)`, `available_permits()` | same | none | `semaphore_permit_releases_on_drop` |
/// | `close()`, `is_closed()`, acquires fail after close | same | none | `semaphore_close_fails_pending_acquire` |
/// | `Arc<Semaphore>::acquire_owned()` (owned permit) | `Rc<Self>::acquire_owned()` — `Rc`, not `Arc` | none | `semaphore_owned_permit_survives_handle_drop` |
/// | `SemaphorePermit::forget` leaks the permit | same | none | `semaphore_forget_does_not_return_permit` |
/// | `acquire_many` / `acquire_many_owned` | **not provided** (kept minimal; single-permit shape only) | callers loop | — |
pub struct Semaphore {
    inner: Rc<local_sync::semaphore::Semaphore>,
}

pub use local_sync::semaphore::{AcquireError, TryAcquireError};

impl Semaphore {
    /// Create a semaphore with `permits` available permits.
    pub fn new(permits: usize) -> Self {
        Self {
            inner: Rc::new(local_sync::semaphore::Semaphore::new(permits)),
        }
    }

    /// Currently available permits.
    pub fn available_permits(&self) -> usize {
        self.inner.available_permits()
    }

    /// Add `n` permits, waking waiters in FIFO order.
    pub fn add_permits(&self, n: usize) {
        self.inner.add_permits(n);
    }

    /// Acquire one permit, waiting while none are available.
    pub async fn acquire(&self) -> Result<SemaphorePermit<'_>, AcquireError> {
        let permit = self.inner.acquire().await?;
        Ok(SemaphorePermit {
            inner: Some(permit),
        })
    }

    /// Acquire one permit without waiting.
    pub fn try_acquire(&self) -> Result<SemaphorePermit<'_>, TryAcquireError> {
        let permit = self.inner.try_acquire()?;
        Ok(SemaphorePermit {
            inner: Some(permit),
        })
    }

    /// Acquire an owned permit from an `Rc` handle (shard-local analogue of
    /// tokio's `Arc<Semaphore>::acquire_owned`).
    pub async fn acquire_owned(self: &Rc<Self>) -> Result<OwnedSemaphorePermit, AcquireError> {
        let permit = Rc::clone(&self.inner).acquire_owned().await?;
        Ok(OwnedSemaphorePermit {
            inner: Some(permit),
        })
    }

    /// Try to acquire an owned permit without waiting.
    pub fn try_acquire_owned(self: &Rc<Self>) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        let permit = Rc::clone(&self.inner).try_acquire_owned()?;
        Ok(OwnedSemaphorePermit {
            inner: Some(permit),
        })
    }

    /// Close the semaphore: pending and future acquires fail.
    pub fn close(&self) {
        self.inner.close();
    }

    /// Whether the semaphore has been closed.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
}

impl Clone for Semaphore {
    fn clone(&self) -> Self {
        Self {
            inner: Rc::clone(&self.inner),
        }
    }
}

impl fmt::Debug for Semaphore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Semaphore")
            .field("available_permits", &self.available_permits())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// Permit borrowed from a [`Semaphore`]. Returns the permit on drop.
pub struct SemaphorePermit<'a> {
    inner: Option<local_sync::semaphore::SemaphorePermit<'a>>,
}

impl SemaphorePermit<'_> {
    /// Consume the permit without returning it to the semaphore.
    pub fn forget(mut self) {
        if let Some(permit) = self.inner.take() {
            permit.forget();
        }
    }
}

/// Permit that owns a handle to its semaphore. Returns the permit on drop.
pub struct OwnedSemaphorePermit {
    inner: Option<local_sync::semaphore::OwnedSemaphorePermit>,
}

impl OwnedSemaphorePermit {
    /// Consume the permit without returning it to the semaphore.
    pub fn forget(mut self) {
        if let Some(permit) = self.inner.take() {
            permit.forget();
        }
    }
}

// ─── watch ──────────────────────────────────────────────────────────────────

/// Single-producer, multi-consumer watch channel: the newest value plus change
/// notification.
///
/// Implemented here (not in `local-sync` 0.1.1) on `RefCell<T>` + a local waker
/// queue: no locks, no atomics, no allocation on the read path.
///
/// # Semantics mapping
///
/// | tokio semantics | miniss semantics | wait/blocking difference | pinning test |
/// |---|---|---|---|
/// | `watch::channel(init)` → `(Sender, Receiver)` | same | none | `watch_borrow_and_update_clears_change` |
/// | `Sender::send(v)` → `Err(SendError(v))` when no receivers remain | same | none | `watch_send_fails_without_receivers` |
/// | `Receiver::borrow()` does not mark the value seen | same (`Ref<T>`) | none while borrowed | `watch_borrow_does_not_mark_seen` |
/// | `Receiver::borrow_and_update()` marks it seen | same | none | `watch_borrow_and_update_clears_change` |
/// | `Receiver::changed().await` resolves on the next send | same; also `Err(RecvError)` once every sender is dropped | async wait, waker-only | `watch_changed_wakes_on_send`, `watch_changed_errors_when_senders_dropped` |
/// | `has_changed()` | same | none | `watch_borrow_does_not_mark_seen` |
/// | `Sender::subscribe()` creates a receiver that starts at the current value | same | none | `watch_subscribe_starts_seen` |
/// | `Sender::send_modify`, `Sender::borrow` | **not provided** | use `subscribe()` + `borrow_and_update()` | — |
/// | `send()` while a `Ref` from `borrow()` is alive | **panics** (`RefCell` borrow conflict) — tokio instead blocks/deadlocks on the same thread | fail-fast instead of hang | `watch_send_while_borrowed_panics` |
pub mod watch {
    use super::{Cell, Context, Poll, Rc, RefCell, WaitQueue, WaitSlot};
    use std::cell::Ref;
    use std::fmt;
    use std::future::poll_fn;

    /// Sending half.
    pub struct Sender<T> {
        inner: Rc<Inner<T>>,
    }

    /// Receiving half; each receiver tracks its own "seen" version.
    pub struct Receiver<T> {
        inner: Rc<Inner<T>>,
        seen: Cell<u64>,
        slot: Rc<WaitSlot>,
    }

    struct Inner<T> {
        value: RefCell<T>,
        version: Cell<u64>,
        senders: Cell<usize>,
        receivers: Cell<usize>,
        waiters: WaitQueue,
    }

    /// Error returned by [`Sender::send`] when there are no receivers left.
    pub struct SendError<T>(pub T);

    /// Error returned by [`Receiver::changed`] when every sender is dropped.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct RecvError;

    /// Create a watch channel holding `init`.
    pub fn channel<T>(init: T) -> (Sender<T>, Receiver<T>) {
        let inner = Rc::new(Inner {
            value: RefCell::new(init),
            version: Cell::new(0),
            senders: Cell::new(1),
            receivers: Cell::new(1),
            waiters: WaitQueue::default(),
        });
        let sender = Sender {
            inner: Rc::clone(&inner),
        };
        let receiver = Receiver {
            seen: Cell::new(inner.version.get()),
            inner,
            slot: WaitSlot::new(),
        };
        (sender, receiver)
    }

    impl<T> Sender<T> {
        /// Store a new value and wake every receiver waiting in `changed()`.
        ///
        /// # Panics
        ///
        /// Panics if a `Ref` obtained from [`Receiver::borrow`] /
        /// [`Receiver::borrow_and_update`] is still alive: the value has to be
        /// replaced in place. Keep borrows short (see the semantics table).
        pub fn send(&self, value: T) -> Result<(), SendError<T>> {
            if self.inner.receivers.get() == 0 {
                return Err(SendError(value));
            }
            *self.inner.value.borrow_mut() = value;
            self.inner.version.set(self.inner.version.get() + 1);
            self.inner.waiters.wake_all();
            Ok(())
        }

        /// Create a new receiver that starts at the current value.
        pub fn subscribe(&self) -> Receiver<T> {
            self.inner.receivers.set(self.inner.receivers.get() + 1);
            Receiver {
                seen: Cell::new(self.inner.version.get()),
                inner: Rc::clone(&self.inner),
                slot: WaitSlot::new(),
            }
        }

        /// Number of live receivers.
        pub fn receiver_count(&self) -> usize {
            self.inner.receivers.get()
        }

        /// Whether every receiver is gone.
        pub fn is_closed(&self) -> bool {
            self.inner.receivers.get() == 0
        }
    }

    impl<T> Clone for Sender<T> {
        fn clone(&self) -> Self {
            self.inner.senders.set(self.inner.senders.get() + 1);
            Self {
                inner: Rc::clone(&self.inner),
            }
        }
    }

    impl<T> Drop for Sender<T> {
        fn drop(&mut self) {
            let senders = self.inner.senders.get() - 1;
            self.inner.senders.set(senders);
            if senders == 0 {
                // Wake waiters so `changed()` can observe `RecvError`.
                self.inner.waiters.wake_all();
            }
        }
    }

    impl<T> Receiver<T> {
        /// Borrow the current value without marking it seen.
        pub fn borrow(&self) -> Ref<'_, T> {
            self.inner.value.borrow()
        }

        /// Borrow the current value and mark it seen.
        pub fn borrow_and_update(&self) -> Ref<'_, T> {
            let value = self.inner.value.borrow();
            self.seen.set(self.inner.version.get());
            value
        }

        /// Whether a value was sent since this receiver last marked it seen.
        pub fn has_changed(&self) -> bool {
            self.inner.version.get() != self.seen.get()
        }

        /// Wait for the next value. Returns `Err(RecvError)` once every sender
        /// is dropped and no unseen value remains.
        pub async fn changed(&mut self) -> Result<(), RecvError> {
            poll_fn(|cx| self.poll_changed(cx)).await
        }

        fn poll_changed(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), RecvError>> {
            let version = self.inner.version.get();
            if version != self.seen.get() {
                self.seen.set(version);
                return Poll::Ready(Ok(()));
            }
            if self.inner.senders.get() == 0 {
                return Poll::Ready(Err(RecvError));
            }
            self.inner.waiters.register(&self.slot, cx);
            Poll::Pending
        }
    }

    impl<T> Drop for Receiver<T> {
        fn drop(&mut self) {
            self.inner.receivers.set(self.inner.receivers.get() - 1);
        }
    }

    impl<T> fmt::Display for SendError<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("watch channel closed: no receiver is alive")
        }
    }

    impl<T> fmt::Debug for SendError<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("watch::SendError").finish_non_exhaustive()
        }
    }

    impl<T> std::error::Error for SendError<T> {}

    impl fmt::Display for RecvError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("watch channel closed: no sender is alive")
        }
    }

    impl std::error::Error for RecvError {}

    impl<T> fmt::Debug for Receiver<T>
    where
        T: fmt::Debug,
    {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("watch::Receiver")
                .field("has_changed", &self.has_changed())
                .finish_non_exhaustive()
        }
    }

    impl<T> fmt::Debug for Sender<T>
    where
        T: fmt::Debug,
    {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("watch::Sender")
                .field("receivers", &self.receiver_count())
                .finish_non_exhaustive()
        }
    }
}

// ─── Notify ─────────────────────────────────────────────────────────────────

/// One-to-one wakeup signal, layered on a local waker queue.
///
/// Implemented here (not in `local-sync` 0.1.1) on `Cell<bool>` + a local waker
/// queue.
///
/// # Semantics mapping
///
/// | tokio semantics | miniss semantics | wait/blocking difference | pinning test |
/// |---|---|---|---|
/// | `Notify::new()` | same | none | `notify_permit_is_stored_before_wait` |
/// | `notify_one()` stores at most one permit and wakes one waiter | same (permits coalesce) | none | `notify_wakes_one_waiter`, `notify_permit_is_stored_before_wait` |
/// | `notify_waiters()` wakes only currently registered waiters, stores no permit | same | none | `notify_waiters_wakes_all_registered` |
/// | `notified().await` resolves after a `notify_one`/`notify_waiters` | same | async wait, waker-only | `notify_wakes_one_waiter` |
/// | `Notified::enable()` to close the missed-notification race | **not provided**; a stored permit removes the race for the single-permit case | callers poll the future as usual | `notify_permit_is_stored_before_wait` |
/// | a wake handed to a waiter that is dropped before it polls is transferred to another waiter | same: handed off, or stored as the permit | none | `notify_dropped_waiter_hands_notification_off` |
pub struct Notify {
    permit: Cell<bool>,
    waiters: WaitQueue,
}

impl Notify {
    /// Create a notify with no stored permit.
    pub fn new() -> Self {
        Self {
            permit: Cell::new(false),
            waiters: WaitQueue::default(),
        }
    }

    /// Wake one waiter, or store a permit if nobody is waiting.
    ///
    /// Repeated calls coalesce while a permit is stored, exactly like tokio's
    /// single stored permit.
    pub fn notify_one(&self) {
        if self.permit.get() {
            return;
        }
        if self.waiters.wake_one() {
            return;
        }
        self.permit.set(true);
    }

    /// Hand a stored permit to another waiter (used when a woken `Notified` is
    /// dropped before it polls, so the notification is not lost).
    fn hand_off(&self) {
        if self.waiters.wake_one() {
            return;
        }
        self.permit.set(true);
    }

    /// Wake every waiter that is registered right now. Stores no permit.
    pub fn notify_waiters(&self) {
        self.waiters.wake_all();
    }

    /// Wait for the next notification.
    pub fn notified(&self) -> Notified<'_> {
        Notified {
            notify: self,
            slot: WaitSlot::new(),
        }
    }
}

impl Default for Notify {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Notify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Notify")
            .field("has_permit", &self.permit.get())
            .finish()
    }
}

/// Future returned by [`Notify::notified`].
pub struct Notified<'a> {
    notify: &'a Notify,
    slot: Rc<WaitSlot>,
}

impl Future for Notified<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        // A wake handed to this waiter is a real notification, not a spurious
        // one: consume it before re-checking the shared permit.
        if this.slot.notified.replace(false) {
            return Poll::Ready(());
        }
        if this.notify.permit.replace(false) {
            return Poll::Ready(());
        }
        this.notify.waiters.register(&this.slot, cx);
        Poll::Pending
    }
}

impl Drop for Notified<'_> {
    fn drop(&mut self) {
        // Dropped after being woken but before polling: hand the notification
        // to another waiter (or store it) instead of swallowing it.
        if self.slot.notified.replace(false) {
            self.notify.hand_off();
        }
    }
}

// ─── Mutex ──────────────────────────────────────────────────────────────────

/// Shard-local async mutex.
///
/// The value is moved into the guard for the duration of the lock and moved
/// back on unlock, so `Deref`/`DerefMut` need no `RefCell` borrow and the guard
/// cannot poison the mutex. Implemented here (not in `local-sync` 0.1.1) on
/// `RefCell` + a local waker queue.
///
/// # Semantics mapping
///
/// | tokio semantics | miniss semantics | wait/blocking difference | pinning test |
/// |---|---|---|---|
/// | `Mutex::new(v)` | same | none | `mutex_lock_is_exclusive` |
/// | `lock().await -> MutexGuard` | same; the guard owns the value and returns it on drop | async wait while locked | `mutex_lock_waits_for_unlock` |
/// | `try_lock()` → `Option<MutexGuard>` | same | none | `mutex_try_lock_reports_contention` |
/// | guard `Drop` unlocks and wakes one waiter (FIFO-ish) | same | none | `mutex_unlock_wakes_waiter` |
/// | fair FIFO hand-off | **no fairness guarantee**: the woken waiter re-polls and may lose the race to a fresh `lock()` | none, but a waiter can be overtaken | `mutex_unlock_wakes_waiter` |
/// | `Arc<Mutex<T>>` shared across threads; the mutex itself is `Send` | the mutex and every guard are `!Send`, so no `Arc` is needed or possible | none on one shard | `mutex_guard_is_not_send` |
pub struct Mutex<T> {
    inner: Rc<MutexInner<T>>,
}

struct MutexInner<T> {
    value: RefCell<Option<T>>,
    locked: Cell<bool>,
    waiters: WaitQueue,
}

impl<T> Mutex<T> {
    /// Create an unlocked mutex.
    pub fn new(value: T) -> Self {
        Self {
            inner: Rc::new(MutexInner {
                value: RefCell::new(Some(value)),
                locked: Cell::new(false),
                waiters: WaitQueue::default(),
            }),
        }
    }

    /// Acquire the lock, waiting while it is held.
    pub async fn lock(&self) -> MutexGuard<'_, T> {
        let mut slot: Option<Rc<WaitSlot>> = None;
        poll_fn(|cx| {
            if !self.inner.locked.get() {
                self.inner.locked.set(true);
                let value = self
                    .inner
                    .value
                    .borrow_mut()
                    .take()
                    .expect("mutex value is present exactly while unlocked");
                return Poll::Ready(MutexGuard {
                    inner: &self.inner,
                    value: Some(value),
                });
            }
            let slot = slot.get_or_insert_with(WaitSlot::new);
            self.inner.waiters.register(slot, cx);
            Poll::Pending
        })
        .await
    }

    /// Acquire the lock without waiting.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        if self.inner.locked.get() {
            return None;
        }
        self.inner.locked.set(true);
        let value = self.inner.value.borrow_mut().take();
        Some(MutexGuard {
            inner: &self.inner,
            value: Some(value.expect("mutex value is present exactly while unlocked")),
        })
    }

    /// Whether the lock is currently held.
    pub fn is_locked(&self) -> bool {
        self.inner.locked.get()
    }
}

impl<T> fmt::Debug for Mutex<T>
where
    T: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mutex")
            .field("locked", &self.is_locked())
            .finish()
    }
}

/// Guard for [`Mutex`]; releases the lock on drop.
pub struct MutexGuard<'a, T> {
    inner: &'a MutexInner<T>,
    value: Option<T>,
}

impl<T> std::ops::Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value.as_ref().expect("mutex guard owns the value")
    }
}

impl<T> std::ops::DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_mut().expect("mutex guard owns the value")
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            *self.inner.value.borrow_mut() = Some(value);
        }
        self.inner.locked.set(false);
        // Wake exactly one waiter; it re-checks `locked` and takes the value.
        self.inner.waiters.wake_one();
    }
}

// ─── RwLock ─────────────────────────────────────────────────────────────────

/// Shard-local async reader-writer lock.
///
/// Readers receive a `Rc` snapshot of the value; a writer takes the snapshot
/// out while it holds the lock and publishes it back on unlock. That keeps
/// `Deref`/`DerefMut` free of `RefCell` borrows (no poisoning, no runtime
/// borrow panics) at the cost of the value moving on write acquisition.
/// Implemented here (not in `local-sync` 0.1.1) on `RefCell` + local waker
/// queues.
///
/// # Semantics mapping
///
/// | tokio semantics | miniss semantics | wait/blocking difference | pinning test |
/// |---|---|---|---|
/// | `RwLock::new(v)` | same | none | `rwlock_readers_share_access` |
/// | `read().await -> RwLockReadGuard` | same; guard holds one of the value snapshots | async wait while a writer holds it | `rwlock_read_waits_for_writer` |
/// | `write().await -> RwLockWriteGuard` | same; guard owns the value, publishes it back on drop | async wait while any reader or the writer holds it | `rwlock_write_is_exclusive` |
/// | `try_read()` / `try_write()` | same | none | `rwlock_try_write_rejects_readers` |
/// | concurrent readers are allowed | same | none | `rwlock_readers_share_access` |
/// | write-preferring fairness (tokio is fair) | **not fair**: no writer preference, a steady reader stream can starve a writer | none, but starvation is possible | `rwlock_write_waits_for_readers` |
/// | guard is `Send` when `T: Send` | guards are `!Send` (thread-per-core) | none on one shard | `rwlock_guards_are_not_send` |
pub struct RwLock<T> {
    inner: Rc<RwInner<T>>,
}

struct RwInner<T> {
    value: RefCell<Option<Rc<T>>>,
    readers: Cell<usize>,
    writer: Cell<bool>,
    read_waiters: WaitQueue,
    write_waiters: WaitQueue,
}

impl<T> RwLock<T> {
    /// Create an unlocked reader-writer lock.
    pub fn new(value: T) -> Self {
        Self {
            inner: Rc::new(RwInner {
                value: RefCell::new(Some(Rc::new(value))),
                readers: Cell::new(0),
                writer: Cell::new(false),
                read_waiters: WaitQueue::default(),
                write_waiters: WaitQueue::default(),
            }),
        }
    }

    /// Acquire shared read access, waiting while a writer holds the lock.
    pub async fn read(&self) -> RwLockReadGuard<'_, T> {
        let mut slot: Option<Rc<WaitSlot>> = None;
        poll_fn(|cx| {
            if !self.inner.writer.get() {
                let value = Rc::clone(
                    self.inner
                        .value
                        .borrow()
                        .as_ref()
                        .expect("rwlock value is present while no writer holds it"),
                );
                self.inner.readers.set(self.inner.readers.get() + 1);
                return Poll::Ready(RwLockReadGuard {
                    inner: &self.inner,
                    value,
                });
            }
            let slot = slot.get_or_insert_with(WaitSlot::new);
            self.inner.read_waiters.register(slot, cx);
            Poll::Pending
        })
        .await
    }

    /// Acquire exclusive write access, waiting for readers and the writer.
    pub async fn write(&self) -> RwLockWriteGuard<'_, T> {
        let mut slot: Option<Rc<WaitSlot>> = None;
        poll_fn(|cx| {
            if !self.inner.writer.get() && self.inner.readers.get() == 0 {
                self.inner.writer.set(true);
                let value = self
                    .inner
                    .value
                    .borrow_mut()
                    .take()
                    .expect("rwlock value is present while no writer holds it");
                return Poll::Ready(RwLockWriteGuard {
                    inner: &self.inner,
                    value: Some(value),
                });
            }
            let slot = slot.get_or_insert_with(WaitSlot::new);
            self.inner.write_waiters.register(slot, cx);
            Poll::Pending
        })
        .await
    }

    /// Try to acquire shared read access.
    pub fn try_read(&self) -> Option<RwLockReadGuard<'_, T>> {
        if self.inner.writer.get() {
            return None;
        }
        let value = Rc::clone(
            self.inner
                .value
                .borrow()
                .as_ref()
                .expect("rwlock value is present while no writer holds it"),
        );
        self.inner.readers.set(self.inner.readers.get() + 1);
        Some(RwLockReadGuard {
            inner: &self.inner,
            value,
        })
    }

    /// Try to acquire exclusive write access.
    pub fn try_write(&self) -> Option<RwLockWriteGuard<'_, T>> {
        if self.inner.writer.get() || self.inner.readers.get() != 0 {
            return None;
        }
        self.inner.writer.set(true);
        let value = self.inner.value.borrow_mut().take();
        Some(RwLockWriteGuard {
            inner: &self.inner,
            value: Some(value.expect("rwlock value is present while no writer holds it")),
        })
    }
}

impl<T> fmt::Debug for RwLock<T>
where
    T: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RwLock")
            .field("readers", &self.inner.readers.get())
            .field("writer", &self.inner.writer.get())
            .finish()
    }
}

/// Shared guard for [`RwLock`]; releases the read side on drop.
pub struct RwLockReadGuard<'a, T> {
    inner: &'a RwInner<T>,
    value: Rc<T>,
}

impl<T> std::ops::Deref for RwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> Drop for RwLockReadGuard<'_, T> {
    fn drop(&mut self) {
        let readers = self.inner.readers.get() - 1;
        self.inner.readers.set(readers);
        if readers == 0 {
            self.inner.write_waiters.wake_one();
        }
    }
}

/// Exclusive guard for [`RwLock`]; publishes the value back on drop.
pub struct RwLockWriteGuard<'a, T> {
    inner: &'a RwInner<T>,
    value: Option<Rc<T>>,
}

impl<T> std::ops::Deref for RwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value
            .as_deref()
            .expect("rwlock write guard owns the value")
    }
}

impl<T> std::ops::DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // Exclusive access is guaranteed while this guard exists, so the
        // snapshot has exactly one owner here. If it did not, this would be a
        // bug in the reader accounting above, not a user error.
        Rc::get_mut(
            self.value
                .as_mut()
                .expect("rwlock write guard owns the value"),
        )
        .expect("rwlock write guard holds the only reference to the value")
    }
}

impl<T> Drop for RwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            *self.inner.value.borrow_mut() = Some(value);
        }
        self.inner.writer.set(false);
        // No writer preference: hand the lock to all waiting readers and let a
        // waiting writer re-check (it re-registers if readers arrived first).
        self.inner.read_waiters.wake_all();
        self.inner.write_waiters.wake_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cancelled waiter (dropped future) is reclaimed by the next wake instead
    /// of leaving a dead queue entry behind forever.
    #[test]
    fn wait_queue_reclaims_cancelled_waiter() {
        let queue = WaitQueue::default();
        let slot = WaitSlot::new();
        let waker = futures::task::noop_waker();
        let cx = Context::from_waker(&waker);
        queue.register(&slot, &cx);
        assert_eq!(queue.slots.borrow().len(), 1);
        drop(slot);
        queue.wake_all();
        assert_eq!(queue.slots.borrow().len(), 0);
    }

    /// Registering twice must not duplicate the queue entry, and a wake must
    /// hand the waker out exactly once.
    #[test]
    fn wait_queue_register_is_idempotent() {
        let queue = WaitQueue::default();
        let slot = WaitSlot::new();
        let waker = futures::task::noop_waker();
        let cx = Context::from_waker(&waker);
        queue.register(&slot, &cx);
        queue.register(&slot, &cx);
        assert_eq!(queue.slots.borrow().len(), 1);
        assert!(slot.waker.borrow().is_some());
        assert!(queue.wake_one());
        // The waker was taken, so a second wake_one finds nothing to wake.
        assert!(slot.waker.borrow().is_none());
        assert!(!queue.wake_one());
    }
}
