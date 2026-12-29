//! Thread-per-core runtime inspired by Seastar and Glommio.
//!
//! Each worker owns its task arena, timer wheel, and I/O backend. Tasks remain
//! on their owner shard after admission; new work can be explicitly dispatched
//! to a shard, but the runtime does not steal or migrate tasks. Cross-shard
//! admission, cancellation, I/O retirement, and wakeups use bounded queues or
//! explicit notifications rather than shared task state. Metrics are pushed by
//! each worker into its own single-writer slot at the event-loop boundary
//! (rate-limited to a minimum publication interval; the final publication on
//! worker exit always runs) and read directly by scrapers — no cross-shard
//! metrics traffic exists.
//!
//! ## Core Principles
//! 1. **Shard ownership**: Mutable task, timer, connection, and backend state is owner-local.
//! 2. **Bounded messaging**: Cross-shard operations have explicit capacity and backpressure.
//! 3. **CPU affinity**: Worker affinity is applied where the target supports it.
//! 4. **Per-shard I/O**: Each worker owns an io_uring or mio backend instance.

use crossbeam::utils::CachePadded;
use crossbeam_queue::ArrayQueue;
use std::cell::{Cell, RefCell};
use std::future::Future;
#[cfg(target_os = "linux")]
use std::mem::size_of;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::sync::atomic::fence;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};

#[cfg(any(target_os = "linux", loom))]
#[cfg(loom)]
use loom::sync::atomic as gate_atomic;
#[cfg(any(target_os = "linux", loom))]
#[cfg(not(loom))]
use std::sync::atomic as gate_atomic;

use crossbeam_channel::{bounded, Receiver, Sender, TryRecvError, TrySendError};
use std::sync::Arc;
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant};

use crate::cpu::{
    current_core_id, set_current_task_id, CpuIoState, OwnerCompletion, RuntimeContextGuard,
};
use crate::error::{Result, RuntimeError};
use crate::io::{CompletionKind, IoError, IoProvider, IoToken};
use crate::metrics::{MetricsError, MetricsView};
use crate::task::{DetachedTaskFuture, Task};
use crate::timer::TimerWheel;
use crate::waker::{next_runtime_generation, OverflowHint, ReadyQueue, TaskArena, TaskId};

/// Type alias for the IO backend completion type
type IoCompletion = (IoToken, std::result::Result<CompletionKind, IoError>);
// Local tasks never cross the accepting worker boundary.  Keep this queue
// explicitly `!Send` so the API cannot accidentally migrate shard-local
// state through the cross-core message path.
type LocalSpawn = (TaskId, Pin<Box<dyn Future<Output = ()>>>);
const LOCAL_SPAWN_QUEUE_CAPACITY: usize = 65_536;

/// Bounded owner-thread reaping rounds used after asking the kernel to cancel
/// an operation.
///
/// A cancel is a request: the operation leaves `pending_ops` — and so stops
/// counting in `pending_operation_count` — only when its terminal CQE is
/// drained on the owning thread.  Teardown paths that need the count to reach
/// zero in the same turn pump the ring for at most this many rounds, so a
/// kernel that never answers delays shutdown by a bounded few milliseconds
/// instead of blocking it.
const CANCEL_REAP_ROUNDS: usize = 8;

/// How long `join` and `Drop` wait for workers to acknowledge exit, and how
/// long they then wait after escalating to the owner-local forced teardown.
///
/// Worker exit is a millisecond-scale drain, so this is a diagnosis bound, not
/// a latency budget: it exists to turn a worker that cannot quiesce into a
/// reported failure instead of a process that never exits.
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(10);
const ADMISSION_CLOSED: usize = 1usize << (usize::BITS - 1);
const ADMISSION_COUNT_MASK: usize = !ADMISSION_CLOSED;

/// Coordinates the boundary between the worker deciding to park and a
/// control-plane notification.  A notification that wins before the park is
/// consumed by `begin_sleep`; one that wins after it is observed as a parked
/// worker and wakes the real eventfd path.
#[cfg(any(target_os = "linux", loom))]
struct WorkerSleepGate {
    state: gate_atomic::AtomicU8,
}

#[cfg(any(target_os = "linux", loom))]
impl WorkerSleepGate {
    const SLEEPING: u8 = 1;
    const WAKE_REQUESTED: u8 = 2;

    fn new() -> Self {
        Self {
            state: gate_atomic::AtomicU8::new(0),
        }
    }

    fn begin_sleep(&self) -> bool {
        let mut current = self.state.load(gate_atomic::Ordering::Acquire);
        loop {
            let (next, should_park) = if current & Self::WAKE_REQUESTED != 0 {
                (current & !Self::WAKE_REQUESTED, false)
            } else {
                (current | Self::SLEEPING, true)
            };
            match self.state.compare_exchange(
                current,
                next,
                gate_atomic::Ordering::AcqRel,
                gate_atomic::Ordering::Acquire,
            ) {
                Ok(_) => return should_park,
                Err(observed) => current = observed,
            }
        }
    }

    fn notify(&self) -> bool {
        let mut current = self.state.load(gate_atomic::Ordering::Acquire);
        loop {
            let next = current | Self::WAKE_REQUESTED;
            match self.state.compare_exchange(
                current,
                next,
                gate_atomic::Ordering::AcqRel,
                gate_atomic::Ordering::Acquire,
            ) {
                Ok(_) => return current & Self::SLEEPING != 0,
                Err(observed) => current = observed,
            }
        }
    }

    fn end_sleep(&self) {
        self.state
            .fetch_and(!Self::SLEEPING, gate_atomic::Ordering::AcqRel);
    }

    #[cfg(target_os = "linux")]
    fn is_sleeping(&self) -> bool {
        self.state.load(gate_atomic::Ordering::Acquire) & Self::SLEEPING != 0
    }
}

pub(crate) struct AdmissionGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Release);
    }
}

/// Publishes a worker's exit to the control plane on every exit path.
///
/// [`MultiCoreRuntime::join`] and `Drop` gate on the `core_exited` flags, so
/// every way out of a worker thread — the normal drain, an early start-up error,
/// or a panic — has to leave the worker visible as exited.  Same shape and same
/// reason as [`AdmissionGuard`]: cleanup that must run even when the happy path
/// does not.
struct CoreExitGuard {
    exited: Arc<AtomicBool>,
    waiter: Arc<ExitWaiter>,
}

impl Drop for CoreExitGuard {
    fn drop(&mut self) {
        self.exited.store(true, Ordering::Release);
        self.waiter.notify();
    }
}

/// Control-plane wake for "every worker has exited".
///
/// [`MultiCoreRuntime::wait_for_shutdown`] blocks here instead of polling the
/// `core_exited` flags, and [`CoreExitGuard`] notifies it as each worker thread
/// leaves. Control plane only: no worker's hot path touches this lock or
/// condvar, so it is not the `Arc<Mutex<T>>` shape AGENTS.md MUST NOT #1
/// forbids. The predicate (an exit flag) is published *before* the notify, and
/// the waiter re-checks it while holding the mutex, so a wakeup cannot be lost.
#[derive(Default)]
struct ExitWaiter {
    state: parking_lot::Mutex<()>,
    condvar: parking_lot::Condvar,
}

impl ExitWaiter {
    fn notify(&self) {
        let _guard = self.state.lock();
        self.condvar.notify_all();
    }
}

/// Take one admission ticket on `counter`, or fail once the gate is closed.
///
/// Used by every cross-thread spawn path so `close_admission_and_wait` covers
/// all of them: shutdown cannot return while a spawn is still enqueueing into
/// a shard that is about to pass its drain check and exit.  Metrics
/// publication needs no ticket — it is written by the owning worker inside its
/// own loop and read without ever touching a shard inbox.
pub(crate) fn begin_admission_on(counter: &Arc<AtomicUsize>) -> Result<AdmissionGuard> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current & ADMISSION_CLOSED != 0 {
            return Err(RuntimeError::TaskFailed(
                "Runtime admission is closed".to_string(),
            ));
        }
        let count = current & ADMISSION_COUNT_MASK;
        let next = count
            .checked_add(1)
            .ok_or_else(|| RuntimeError::TaskFailed("Admission counter exhausted".to_string()))?;
        match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                return Ok(AdmissionGuard {
                    counter: Arc::clone(counter),
                })
            }
            Err(observed) => current = observed,
        }
    }
}

/// Per-shard control-plane wake transport — the transport half of the one
/// registered shard-wake concept (AGENTS.md 2026-11-08 audit item, closed
/// 2026-12-26).
///
/// Waking a shard is one logical operation: publish the state (message/queue
/// push, Release), then deliver up to three signals that always travel
/// together along their paths, in this order:
/// 1. `thread::unpark()` — wakes a worker parked on the Rust thread-park path
///    (`CoreHandle::wake`, `MultiCoreRuntime::notify_core`);
/// 2. this transport's gated eventfd (Linux): `WorkerSleepGate::notify()`
///    reports whether the worker had entered sleep; only then is the eventfd
///    written, so an awake worker costs no syscall;
/// 3. the installed interrupt closure (non-Linux, no parked-worker poll).
///
/// A worker sleeps through one path at a time, and the gate closes the race
/// between deciding to park and a notification arriving (the notification
/// that wins before `begin_sleep` is consumed there; one that wins after
/// wakes the eventfd). `CoreHandle::wake` and `MultiCoreRuntime::notify_core`
/// are the two entry points of this single wake concept; the timer-cancel
/// outbox uses the transport half directly because its poster holds no
/// thread handle.
///
/// Owning the sleep gate and the eventfd together behind one `Arc` lets the
/// control plane hand a notification handle to shutdown and spawn paths
/// without duplicating the ownership rules for the eventfd.  Worker threads
/// keep borrowing a raw fd from it exactly as before; the `Arc` makes that
/// borrow strictly outlive the runtime instead of merely matching it.
///
/// On non-Linux there is no parked-worker poll to feed, so this is empty and
/// `notify` is the `unpark` half only.
pub(crate) struct CoreWakeup {
    #[cfg(target_os = "linux")]
    gate: Arc<WorkerSleepGate>,
    #[cfg(target_os = "linux")]
    fd: OwnedFd,
    #[cfg(not(target_os = "linux"))]
    interrupt: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
}

#[cfg(target_os = "linux")]
impl CoreWakeup {
    fn new() -> Result<Self> {
        Ok(Self {
            gate: Arc::new(WorkerSleepGate::new()),
            fd: create_wakeup_eventfd()?,
        })
    }

    /// Hand the gate a clone for a worker that polls this shard.
    fn gate(&self) -> Arc<WorkerSleepGate> {
        self.gate.clone()
    }

    fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Notify a shard that a control-plane message is waiting for it.
    pub(crate) fn notify(&self) {
        if self.gate.notify() {
            notify_wakeup_eventfd(self.fd.as_raw_fd());
        }
    }

    #[cfg(target_os = "linux")]
    fn is_sleeping(&self) -> bool {
        self.gate.is_sleeping()
    }

    /// Simulator-only wakeup transport: no parked-worker syscalls happen in a
    /// simulated run, so the eventfd is a placeholder token (falling back to
    /// `/dev/null` if eventfd creation fails).
    #[cfg(target_os = "linux")]
    fn new_for_sim() -> Self {
        let fd = create_wakeup_eventfd().unwrap_or_else(|_| {
            let file = std::fs::File::open("/dev/null").expect("sim core wakeup placeholder");
            OwnedFd::from(file)
        });
        Self {
            gate: Arc::new(WorkerSleepGate::new()),
            fd,
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl CoreWakeup {
    fn new() -> Result<Self> {
        Ok(Self {
            interrupt: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn set_interrupt(&self, interrupt: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.interrupt.set(interrupt);
    }

    /// Notify a shard that a control-plane message is waiting for it.
    pub(crate) fn notify(&self) {
        if let Some(interrupt) = self.interrupt.get() {
            interrupt();
        }
    }

    /// Simulator-only wakeup transport: there is no parked-worker poll to
    /// feed, so no host descriptor exists.
    #[cfg(not(target_os = "linux"))]
    fn new_for_sim() -> Self {
        Self {
            interrupt: std::sync::OnceLock::new(),
        }
    }
}

/// One shard's bounded owner mailbox, valid from any thread.
///
/// Every cross-thread owner-routed message — task recipes, timer cancels,
/// affine releases, shutdown, and I/O token retirements — travels through this
/// single bounded channel. The slot budget (`CROSS_CPU_CHANNEL_CAPACITY`) is
/// shared: a queued message, a send in progress, or an outstanding I/O
/// retirement reservation each holds one credit. `reserve_io_retirement` claims
/// a credit before the operation is submitted, so a later foreign-thread drop
/// can enqueue its token even while ordinary posts are saturated: ordinary
/// posts are admitted only while the shared budget has room.
///
/// The three counters are this mailbox's own bounded-queue accounting (the
/// same role crossbeam plays for its internal indices); the owner shard is the
/// only consumer of the channel. No lock is taken and no runtime is created.
struct OwnerMailbox {
    sender: Sender<CoreMessage>,
    /// Slot credits in use: queued messages, sends in progress, and
    /// outstanding retirement reservations.
    slots: AtomicUsize,
    /// Outstanding I/O-retirement reservations (a subset of `slots`).
    reservations: AtomicUsize,
    /// Reserved retirement tokens currently queued on the channel.
    queued_retirements: AtomicUsize,
}

impl OwnerMailbox {
    /// Create the mailbox's bounded channel, returning the shared mailbox for
    /// senders and the owner-side receiver.
    fn new() -> (Arc<Self>, Receiver<CoreMessage>) {
        let (sender, receiver) = bounded(crate::config::CROSS_CPU_CHANNEL_CAPACITY);
        (
            Arc::new(Self {
                sender,
                slots: AtomicUsize::new(0),
                reservations: AtomicUsize::new(0),
                queued_retirements: AtomicUsize::new(0),
            }),
            receiver,
        )
    }

    fn acquire_slot(&self) -> bool {
        let mut current = self.slots.load(Ordering::Acquire);
        loop {
            if current >= crate::config::CROSS_CPU_CHANNEL_CAPACITY {
                return false;
            }
            match self.slots.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    fn release_slot(&self) {
        let previous = self.slots.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "owner mailbox slot underflow");
    }

    /// Admit and enqueue one ordinary message. Returns `Full` when every slot
    /// credit is in use (queued messages, sends in progress, or reservations),
    /// `Disconnected` when the worker's receiver is gone.
    fn try_post(&self, message: CoreMessage) -> std::result::Result<(), TrySendError<CoreMessage>> {
        if !self.acquire_slot() {
            return Err(TrySendError::Full(message));
        }
        match self.sender.try_send(message) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.release_slot();
                Err(error)
            }
        }
    }

    /// Blocking retry for the startup-failure shutdown path only; never
    /// called from a worker or request path.
    fn send_blocking(&self, mut message: CoreMessage) {
        loop {
            match self.try_post(message) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(returned)) => {
                    message = returned;
                    thread::yield_now();
                }
            }
        }
    }

    fn len(&self) -> usize {
        self.sender.len()
    }

    fn io_retirement_counts(&self) -> (usize, usize) {
        (
            self.queued_retirements.load(Ordering::Acquire),
            self.reservations.load(Ordering::Acquire),
        )
    }

    /// Reserve a guaranteed slot before submitting a token that may need to be
    /// retired from another thread. Returns false rather than blocking when
    /// the shared bounded mailbox is at capacity.
    fn reserve_io_retirement(&self) -> bool {
        if !self.acquire_slot() {
            return false;
        }
        self.reservations.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// Release a reservation when its operation completes or is cancelled on
    /// its owner shard.
    fn release_io_retirement(&self) {
        let previous = self.reservations.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "retirement reservation underflow");
        self.release_slot();
    }

    /// Enqueue a token using its prior reservation. The reservation already
    /// owns the slot credit, so a live owner's bounded channel cannot be full.
    ///
    /// A disconnected receiver (the owner already exited, so a late foreign
    /// drop can no longer be processed) consumes the reservation and reports
    /// success: the retirement is moot once the shard is gone, matching the
    /// pre-unification dedicated queue, which still accepted a push after its
    /// consumer stopped. Leaving the reservation's slot credit held would
    /// leak it into any later accounting.
    fn retire_io_token(&self, token: IoToken) -> bool {
        self.queued_retirements.fetch_add(1, Ordering::AcqRel);
        match self.sender.try_send(CoreMessage::CancelIoToken {
            token,
            reserved: true,
        }) {
            Ok(()) => true,
            Err(TrySendError::Disconnected(_)) => {
                let previous = self.queued_retirements.fetch_sub(1, Ordering::AcqRel);
                debug_assert!(previous > 0, "queued retirement underflow");
                let previous = self.reservations.fetch_sub(1, Ordering::AcqRel);
                debug_assert!(previous > 0, "retirement reservation underflow");
                self.release_slot();
                true
            }
            Err(TrySendError::Full(_)) => {
                let previous = self.queued_retirements.fetch_sub(1, Ordering::AcqRel);
                debug_assert!(previous > 0, "queued retirement underflow");
                false
            }
        }
    }

    fn has_queued_retirement(&self) -> bool {
        self.queued_retirements.load(Ordering::Acquire) > 0
    }

    /// Owner-side receipt bookkeeping: release the message's slot credit, and
    /// for a reserved retirement release its reservation after the terminal
    /// reclaim.
    fn finish_message(&self, reserved: bool) {
        if reserved {
            let previous = self.queued_retirements.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(previous > 0, "queued retirement underflow");
            let previous = self.reservations.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(previous > 0, "retirement reservation underflow");
        }
        self.release_slot();
    }
}

/// A shard's owner mailbox and wake transport, valid from any thread.
///
/// A caller that pre-reserves an I/O retirement slot through this handle gets a
/// guaranteed slot on the same bounded mailbox every other owner-routed message
/// uses; the reservation is released when the operation completes on its owner
/// shard or when the owner processes the reserved token.
#[derive(Clone)]
#[doc(hidden)]
pub struct CoreHandle {
    mailbox: Arc<OwnerMailbox>,
    wakeup: Arc<CoreWakeup>,
    thread: thread::Thread,
}

// Architecture audit: one bounded channel and its slot-credit atomics per
// shard; no mutex, runtime creation, or blocking enqueue. Cross-core traffic is
// limited to owner-routed messages, not task migration.
impl CoreHandle {
    /// One shard wake (the registered single wake concept; see
    /// [`CoreWakeup`]): the message/state publication has already happened
    /// (Release), so the thread unpark and the gated io-wait transport always
    /// run as a pair and a racing sleep observes the publication.
    #[inline]
    fn wake(&self) {
        self.thread.unpark();
        self.wakeup.notify();
    }

    /// Queue an ordinary bounded message for the shard and wake it.
    #[doc(hidden)]
    pub fn post(&self, message: CoreMessage) -> bool {
        if self.mailbox.try_post(message).is_err() {
            return false;
        }
        self.wake();
        true
    }

    #[doc(hidden)]
    pub fn io_retirement_counts(&self) -> (usize, usize) {
        self.mailbox.io_retirement_counts()
    }

    /// Reserve a guaranteed slot before submitting a token that may need to be
    /// retired from another thread. Returns false rather than blocking when
    /// all bounded retirement capacity is in use.
    pub(crate) fn reserve_io_retirement(&self) -> bool {
        self.mailbox.reserve_io_retirement()
    }

    /// Release a reservation when its operation completes or is cancelled on
    /// its owner shard.
    pub(crate) fn release_io_retirement(&self) {
        self.mailbox.release_io_retirement();
    }

    /// Post a token using its prior reservation. The mailbox cannot be full
    /// for it: the reservation already holds the token's slot credit.
    pub(crate) fn retire_io_token(&self, token: IoToken) -> bool {
        if !self.mailbox.retire_io_token(token) {
            return false;
        }
        self.wake();
        true
    }
}

impl std::fmt::Debug for CoreHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreHandle").finish_non_exhaustive()
    }
}

thread_local! {
    /// The owner-side control handle for this shard, installed by its worker
    /// before the event loop starts. `None` on every other thread.
    static CORE_HANDLE: RefCell<Option<CoreHandle>> = const { RefCell::new(None) };
}

/// The inbox handle of the shard this thread is running as, if any.
#[doc(hidden)]
pub fn current_core_handle() -> Option<CoreHandle> {
    CORE_HANDLE.with(|handle| handle.borrow().clone())
}

/// Install this thread's shard inbox handle for the lifetime of the thread.
fn install_core_handle(handle: CoreHandle) {
    CORE_HANDLE.with(|slot| *slot.borrow_mut() = Some(handle));
}

/// Scoped shard-handle installation for the deterministic multi-shard
/// simulator, which runs several shards on one thread and therefore switches
/// the installed handle around each shard turn. Restores the previous handle on
/// drop (nesting safe).
pub(crate) struct CoreHandleGuard {
    previous: Option<CoreHandle>,
}

impl Drop for CoreHandleGuard {
    fn drop(&mut self) {
        CORE_HANDLE.with(|slot| *slot.borrow_mut() = self.previous.take());
    }
}

/// Installs `handle` as the current shard handle until the returned guard
/// drops (simulator-only seam; production installs once per worker thread).
pub(crate) fn sim_enter_core_handle(handle: CoreHandle) -> CoreHandleGuard {
    let previous = CORE_HANDLE.with(|slot| slot.borrow_mut().replace(handle));
    CoreHandleGuard { previous }
}

thread_local! {
    static LOCAL_SPAWN_QUEUE: RefCell<Vec<LocalSpawn>> = const { RefCell::new(Vec::new()) };
    static LOCAL_SPAWN_COUNT: Cell<usize> = const { Cell::new(0) };
}

fn push_local_spawn(task_id: TaskId, future: Pin<Box<dyn Future<Output = ()>>>) -> bool {
    let admitted = LOCAL_SPAWN_QUEUE.with(|queue| {
        let mut queue = queue.borrow_mut();
        if queue.len() >= LOCAL_SPAWN_QUEUE_CAPACITY {
            return false;
        }
        queue.push((task_id, future));
        true
    });
    if !admitted {
        return false;
    }
    LOCAL_SPAWN_COUNT.with(|count| count.set(count.get() + 1));
    true
}

/// Admit a task on the shard this thread is currently running, if any.
///
/// The `task::spawn` free function has no runtime handle: it uses this seam
/// to hand a shard-local future (which may hold `!Send` state such as a
/// `JoinHandle`) to the current worker's local admission queue. Returns
/// `false` off a worker thread or when the bounded queue is full.
pub(crate) fn spawn_on_current_shard(
    task_id: TaskId,
    future: Pin<Box<dyn Future<Output = ()>>>,
) -> bool {
    if crate::cpu::current_core_id().is_none() {
        return false;
    }
    push_local_spawn(task_id, future)
}

#[cfg(target_os = "linux")]
fn create_wakeup_eventfd() -> Result<OwnedFd> {
    // SAFETY: eventfd creates a fresh fd owned by this function; we wrap it
    // immediately in OwnedFd on success and keep it thread-local.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(RuntimeError::TaskFailed(format!(
            "Failed to create core wakeup eventfd: {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `fd` is the owned descriptor returned by eventfd above and has
    // not been wrapped elsewhere.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn notify_wakeup_eventfd(fd: RawFd) {
    let value: u64 = 1;
    let ptr = (&value as *const u64).cast::<libc::c_void>();
    let len = size_of::<u64>();
    // SAFETY: best-effort wakeup on a valid non-blocking eventfd.
    unsafe {
        let _ = libc::write(fd, ptr, len);
    }
}

#[cfg(target_os = "linux")]
fn drain_wakeup_eventfd(fd: RawFd) {
    let mut value: u64 = 0;
    let ptr = (&mut value as *mut u64).cast::<libc::c_void>();
    let len = size_of::<u64>();
    // SAFETY: best-effort drain on a valid non-blocking eventfd.
    unsafe {
        let _ = libc::read(fd, ptr, len);
    }
}

/// Message types for inter-core communication
pub enum CoreMessage {
    /// Start a task on this core by running its **construction recipe**.
    ///
    /// The factory crosses threads (Send); the future it constructs does not
    /// have to — it is built and polled on the owning shard, so it may hold
    /// non-`Send` shard-local state (`Rc<RefCell<_>>`). Delivery is the whole
    /// contract: `try_send` success means the task is the owner shard's
    /// responsibility; a defensive slot-collision reject is reported via
    /// `tracing`, never via a blocking acknowledgement.
    StartTask { id: TaskId, factory: TaskRecipe },
    /// Shutdown signal
    Shutdown,
    /// Retire an I/O token on the shard that owns it.
    ///
    /// Posted by the owner of the underlying resource when that owner is
    /// dropped from another thread: the token names backend state that only the
    /// owning shard may touch, so it cannot be retired where the drop happens.
    /// Both the best-effort route and the pre-reserved route
    /// (`RetirementReservation`) use this one message on the unified owner
    /// mailbox; `reserved` marks a token whose slot credit came from a
    /// reservation, so the owner releases that reservation after the terminal
    /// reclaim.
    CancelIoToken { token: IoToken, reserved: bool },
    /// Cancel a timer entry on the shard whose wheel holds it.
    ///
    /// Posted by a `SleepFuture` that registered on this shard's wheel but is
    /// dropped on a foreign thread: the wheel is only reachable from its
    /// owning thread, so the drop routes the cancel here instead (same
    /// owner-routing shape as `CancelIoToken`). Failure to route leaks the
    /// entry until it naturally fires (findings #50).
    CancelTimer { id: crate::timer::TimerId },
    /// Run a bounded, owner-affine release on the shard that owns it.
    ///
    /// The generic form of the two typed routes above, for shard-affine
    /// obligations that have **no token identity**: a shard-local registry slot
    /// (for example the `ShardLocal` concurrency permit of
    /// `crate::grpc::ShardConcurrencyLimit`, findings #68) whose release must
    /// execute on the owning shard because the state lives in that shard's
    /// thread-local registry. `CancelIoToken` names backend state and
    /// `CancelTimer` names a wheel entry, so neither can express it.
    ///
    /// Contract, identical to `StartTask`: the recipe is `Send`, it is built
    /// and run **only** on the owner (never shipped as a future across cores),
    /// delivery is `try_send` (bounded: a full or disconnected inbox is
    /// reported to the sender, never blocked on), and a panicking recipe is
    /// isolated on the owner instead of killing the shard. Senders must record
    /// the failure loudly (AGENTS.md MUST #9: a swallowed cleanup failure is a
    /// lifecycle defect, silence is not allowed).
    OwnerRelease { release: OwnerReleaseRecipe },
}

/// A construction recipe: called once on the owning shard, it builds the
/// task's future there. `Send` applies to the recipe only — the produced
/// future stays shard-local.
pub type TaskRecipe = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()>>> + Send>;

/// An owner-affine release recipe: run once on the owning shard's message turn.
///
/// Like [`TaskRecipe`], only the recipe crosses threads; whatever shard-local
/// state it captures stays inside the shard's registry.
pub type OwnerReleaseRecipe = Box<dyn FnOnce() + Send>;

/// Builds the cross-thread cancel route installed on a worker's TLS.
///
/// A `SleepFuture` dropped on a foreign thread posts a bounded
/// [`CoreMessage::CancelTimer`] back to the owning core (the same
/// owner-routing shape as `CancelIoToken`) and wakes it.
fn build_timer_cancel_outbox(
    mailbox: Arc<OwnerMailbox>,
    wakeup: &Arc<CoreWakeup>,
) -> crate::cpu::TimerCancelOutbox {
    let wakeup = wakeup.clone();
    Arc::new(move |id| {
        if mailbox.try_post(CoreMessage::CancelTimer { id }).is_err() {
            // Inbox full (backpressure) or worker gone: the entry stays in the
            // wheel until it fires naturally and wakes a dead waker —
            // semantically safe, only the termination snapshot may lag.
            tracing::debug!("timer cancel inbox unavailable; entry will fire naturally");
        }
        wakeup.notify();
    })
}

impl std::fmt::Debug for CoreMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StartTask { id, .. } => f.debug_struct("StartTask").field("id", id).finish(),
            Self::Shutdown => write!(f, "Shutdown"),
            Self::CancelIoToken { token, reserved } => f
                .debug_struct("CancelIoToken")
                .field("token", token)
                .field("reserved", reserved)
                .finish(),
            Self::CancelTimer { id } => f.debug_struct("CancelTimer").field("id", id).finish(),
            Self::OwnerRelease { .. } => f.debug_struct("OwnerRelease").finish(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoreMetricsSnapshot {
    pub core_id: usize,
    pub local_task_count: usize,
    pub ready_queue_len: usize,
    pub max_ready_queue_len: usize,
    pub tasks_spawned: u64,
    pub tasks_completed: u64,
    pub tasks_polled: u64,
    pub io_completions: u64,
    pub messages_processed: u64,
    pub message_batches: u64,
    pub max_message_inbox_len: usize,
    pub busy_rounds: u64,
    pub flushes: u64,
    pub flush_total_us: u64,
    pub max_flush_us: u64,
    pub park_flushes: u64,
    pub park_flush_total_us: u64,
    pub max_park_flush_us: u64,
    pub io_completion_batches: u64,
    pub io_completion_total_ns: u64,
    pub max_io_completion_batch_ns: u64,
    pub max_io_completion_batch_len: usize,
    pub inline_poll_total_ns: u64,
    pub max_inline_poll_ns: u64,
    pub wake_total_ns: u64,
    pub max_wake_ns: u64,
    pub parks: u64,
    pub park_timeouts: u64,
    pub park_completions: u64,
    pub park_total_us: u64,
    pub max_park_us: u64,
    pub timer_expirations: u64,
    pub inline_completion_hits: u64,
    pub waker_wakeups: u64,
    // QUIC service-lifecycle bridge (A2): delta-encoded per-shard counters
    // sampled from quinn's Endpoint/Connection stats. `connections_active`
    // is a high-water gauge; the rest are monotonic counters.
    pub quic_udp_tx_packets: u64,
    pub quic_udp_rx_packets: u64,
    pub quic_handshakes_accepted: u64,
    pub quic_handshakes_refused: u64,
    pub quic_connections_active: usize,
    // HTTP server facade (crate::http::stats): per-shard connection counters.
    // `accepted` / `drained` are monotonic per-shard counters; `active` is the
    // live connection-task gauge at the publication boundary.
    pub http_connections_accepted: u64,
    pub http_connections_drained: u64,
    pub http_connections_active: usize,
    /// HTTP/2 connections evicted by the handshake deadline (findings #70).
    pub http_handshake_deadline_evictions: u64,
    // io backend (crate::io::stats): `Op::KernelTimeout` expirations delivered
    // on the shard (epoll deadline queue or io_uring TIMEOUT CQE).
    pub io_kernel_timeouts_fired: u64,
}

/// How many times the scrape-side reader retries a seqlock read before falling
/// back to the partially-updated values of its last attempt.
///
/// The fallback is deliberate: every field of a slot is an aligned atomic, so
/// even a torn read yields per-series values that were each true at some
/// instant during the scrape. Exhausted retries degrade series *coherence*
/// (fields may come from different publication turns), never series *truth*.
const METRICS_SLOT_READ_RETRIES: u32 = 8;

/// Per-shard single-writer publication slot for control-plane metrics.
///
/// One slot belongs to exactly one worker thread (the shard owner). The owner
/// publishes at the same boundary as [`CpuCore::publish_ready_hint`], copying
/// its already-maintained shard-local counters into these atomics; scrapes
/// read the slot directly from the scraping thread. Loop-boundary publication
/// is rate-limited to the minimum publication interval
/// (`MINISS_METRICS_PUBLISH_MIN_MS`, default 10 s — see
/// [`CpuCore::publish_metrics_if_due`]), and the worker's final publication
/// at exit runs unconditionally (see [`CpuCore::publish_metrics`]). There is
/// no message, no reply channel, no admission ticket, and no control-plane
/// thread behind it any more — AGENTS.md MUST #6 holds by a stronger
/// construction than before: publication happens outside the request path
/// (between turns), and aggregation happens on the reader's thread.
///
/// Coherence protocol (seqlock-style versioned snapshot):
///
/// - Writer (the single owning worker): store `seq` odd (`Relaxed`), store the
///   fields (`Relaxed`), store `seq` even (`Release`).
/// - Reader (any scraping thread): load `seq` (`Acquire`, retry while odd),
///   load the fields (`Relaxed`), issue `fence(Acquire)`, re-load `seq`
///   (`Acquire`); the snapshot is accepted only when both loads agree.
///
/// Ordering justification, per access:
/// - The field stores are `Relaxed` because the writer's final `Release` store
///   of `seq` is what publishes them; a reader that acquires that store (or a
///   later even value) observes all field stores of the completed round.
/// - The odd `seq` store is `Relaxed` because it needs no visibility guarantee
///   of its own: any reader that observes it (or any odd value) retries, and a
///   reader that observes the preceding even value is already covered by that
///   value's own `Release`.
/// - The reader's first `seq` load is `Acquire` so an accepted even value
///   carries the completed round's field stores; the fence plus the second
///   `Acquire` load keep the field loads ordered before the final `seq` load,
///   which is what makes `seq1 == seq2` mean "no publication round overlapped
///   these field reads" on weakly-ordered targets, not just on x86.
///
/// The writer never blocks, never allocates, and issues no syscalls: 40 plain
/// stores to cache lines it already owns (this slot is `CachePadded` so
/// neighbouring shards' publication does not share a line, mirroring
/// `core_ready_hints`). Readers are wait-free up to
/// [`METRICS_SLOT_READ_RETRIES`] and then degrade as documented above.
///
/// Series semantics of the QUIC bridge fields (A2):
///
/// - `quic_udp_tx_packets`, `quic_udp_rx_packets`,
///   `quic_handshakes_accepted`, `quic_handshakes_refused` are monotonic
///   cumulative counters, like every other `*_total` series here.
/// - `quic_connections_active` is a gauge sampled point-in-time at each
///   publication round: the owning worker copies its shard-local gauge state
///   at the loop boundary, and between rounds the slot simply holds that
///   last sample. Under the rate limit (`MINISS_METRICS_PUBLISH_MIN_MS`,
///   default 10 s) the gauge can therefore lag the live connection count by
///   up to one publication interval. That bounded staleness is normal gauge
///   behavior for push publication, not a coherence defect: a scrape always
///   sees exactly the value the owning worker last published.
#[doc(hidden)]
pub struct CoreMetricsSlot {
    seq: AtomicU64,
    local_task_count: AtomicUsize,
    ready_queue_len: AtomicUsize,
    max_ready_queue_len: AtomicUsize,
    tasks_spawned: AtomicU64,
    tasks_completed: AtomicU64,
    tasks_polled: AtomicU64,
    io_completions: AtomicU64,
    messages_processed: AtomicU64,
    message_batches: AtomicU64,
    max_message_inbox_len: AtomicUsize,
    busy_rounds: AtomicU64,
    flushes: AtomicU64,
    flush_total_us: AtomicU64,
    max_flush_us: AtomicU64,
    park_flushes: AtomicU64,
    park_flush_total_us: AtomicU64,
    max_park_flush_us: AtomicU64,
    io_completion_batches: AtomicU64,
    io_completion_total_ns: AtomicU64,
    max_io_completion_batch_ns: AtomicU64,
    max_io_completion_batch_len: AtomicUsize,
    inline_poll_total_ns: AtomicU64,
    max_inline_poll_ns: AtomicU64,
    wake_total_ns: AtomicU64,
    max_wake_ns: AtomicU64,
    parks: AtomicU64,
    park_timeouts: AtomicU64,
    park_completions: AtomicU64,
    park_total_us: AtomicU64,
    max_park_us: AtomicU64,
    timer_expirations: AtomicU64,
    inline_completion_hits: AtomicU64,
    waker_wakeups: AtomicU64,
    // QUIC service-lifecycle bridge (A2): same single-writer seqlock protocol
    // as every field above. The owner copies these out of its shard-local
    // thread-local (`crate::quic::stats`) at the same publication boundary.
    quic_udp_tx_packets: AtomicU64,
    quic_udp_rx_packets: AtomicU64,
    quic_handshakes_accepted: AtomicU64,
    quic_handshakes_refused: AtomicU64,
    quic_connections_active: AtomicUsize,
    // HTTP server + io backend counters: same single-writer seqlock protocol,
    // folded from their shard-local thread-locals (`crate::http::stats`,
    // `crate::io::stats`) at the same publication boundary.
    http_connections_accepted: AtomicU64,
    http_connections_drained: AtomicU64,
    http_connections_active: AtomicUsize,
    http_handshake_deadline_evictions: AtomicU64,
    io_kernel_timeouts_fired: AtomicU64,
}

impl Default for CoreMetricsSlot {
    fn default() -> Self {
        Self {
            seq: AtomicU64::new(0),
            local_task_count: AtomicUsize::new(0),
            ready_queue_len: AtomicUsize::new(0),
            max_ready_queue_len: AtomicUsize::new(0),
            tasks_spawned: AtomicU64::new(0),
            tasks_completed: AtomicU64::new(0),
            tasks_polled: AtomicU64::new(0),
            io_completions: AtomicU64::new(0),
            messages_processed: AtomicU64::new(0),
            message_batches: AtomicU64::new(0),
            max_message_inbox_len: AtomicUsize::new(0),
            busy_rounds: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            flush_total_us: AtomicU64::new(0),
            max_flush_us: AtomicU64::new(0),
            park_flushes: AtomicU64::new(0),
            park_flush_total_us: AtomicU64::new(0),
            max_park_flush_us: AtomicU64::new(0),
            io_completion_batches: AtomicU64::new(0),
            io_completion_total_ns: AtomicU64::new(0),
            max_io_completion_batch_ns: AtomicU64::new(0),
            max_io_completion_batch_len: AtomicUsize::new(0),
            inline_poll_total_ns: AtomicU64::new(0),
            max_inline_poll_ns: AtomicU64::new(0),
            wake_total_ns: AtomicU64::new(0),
            max_wake_ns: AtomicU64::new(0),
            parks: AtomicU64::new(0),
            park_timeouts: AtomicU64::new(0),
            park_completions: AtomicU64::new(0),
            park_total_us: AtomicU64::new(0),
            max_park_us: AtomicU64::new(0),
            timer_expirations: AtomicU64::new(0),
            inline_completion_hits: AtomicU64::new(0),
            waker_wakeups: AtomicU64::new(0),
            quic_udp_tx_packets: AtomicU64::new(0),
            quic_udp_rx_packets: AtomicU64::new(0),
            quic_handshakes_accepted: AtomicU64::new(0),
            quic_handshakes_refused: AtomicU64::new(0),
            quic_connections_active: AtomicUsize::new(0),
            http_connections_accepted: AtomicU64::new(0),
            http_connections_drained: AtomicU64::new(0),
            http_connections_active: AtomicUsize::new(0),
            http_handshake_deadline_evictions: AtomicU64::new(0),
            io_kernel_timeouts_fired: AtomicU64::new(0),
        }
    }
}

impl CoreMetricsSlot {
    /// Publish one worker-side snapshot into this slot.
    ///
    /// Called only by the shard's owning worker at the event-loop boundary, so
    /// the odd/even seq dance below has exactly one concurrent writer by
    /// construction. `snapshot` is a plain copy of counters this thread already
    /// maintains; publication adds no atomics to the request path itself.
    #[doc(hidden)]
    pub fn publish(&self, snapshot: &CoreMetricsSnapshot) {
        let seq = self.seq.load(Ordering::Relaxed);
        // SeqCst: on weakly-ordered architectures (such as ARM64), SeqCst
        // establishes a bidirectional barrier ensuring subsequent relaxed
        // payload stores cannot execute or become visible before the sequence
        // transition to odd is published.
        self.seq.store(seq.wrapping_add(1), Ordering::SeqCst);
        self.local_task_count
            .store(snapshot.local_task_count, Ordering::Relaxed);
        self.ready_queue_len
            .store(snapshot.ready_queue_len, Ordering::Relaxed);
        self.max_ready_queue_len
            .store(snapshot.max_ready_queue_len, Ordering::Relaxed);
        self.tasks_spawned
            .store(snapshot.tasks_spawned, Ordering::Relaxed);
        self.tasks_completed
            .store(snapshot.tasks_completed, Ordering::Relaxed);
        self.tasks_polled
            .store(snapshot.tasks_polled, Ordering::Relaxed);
        self.io_completions
            .store(snapshot.io_completions, Ordering::Relaxed);
        self.messages_processed
            .store(snapshot.messages_processed, Ordering::Relaxed);
        self.message_batches
            .store(snapshot.message_batches, Ordering::Relaxed);
        self.max_message_inbox_len
            .store(snapshot.max_message_inbox_len, Ordering::Relaxed);
        self.busy_rounds
            .store(snapshot.busy_rounds, Ordering::Relaxed);
        self.flushes.store(snapshot.flushes, Ordering::Relaxed);
        self.flush_total_us
            .store(snapshot.flush_total_us, Ordering::Relaxed);
        self.max_flush_us
            .store(snapshot.max_flush_us, Ordering::Relaxed);
        self.park_flushes
            .store(snapshot.park_flushes, Ordering::Relaxed);
        self.park_flush_total_us
            .store(snapshot.park_flush_total_us, Ordering::Relaxed);
        self.max_park_flush_us
            .store(snapshot.max_park_flush_us, Ordering::Relaxed);
        self.io_completion_batches
            .store(snapshot.io_completion_batches, Ordering::Relaxed);
        self.io_completion_total_ns
            .store(snapshot.io_completion_total_ns, Ordering::Relaxed);
        self.max_io_completion_batch_ns
            .store(snapshot.max_io_completion_batch_ns, Ordering::Relaxed);
        self.max_io_completion_batch_len
            .store(snapshot.max_io_completion_batch_len, Ordering::Relaxed);
        self.inline_poll_total_ns
            .store(snapshot.inline_poll_total_ns, Ordering::Relaxed);
        self.max_inline_poll_ns
            .store(snapshot.max_inline_poll_ns, Ordering::Relaxed);
        self.wake_total_ns
            .store(snapshot.wake_total_ns, Ordering::Relaxed);
        self.max_wake_ns
            .store(snapshot.max_wake_ns, Ordering::Relaxed);
        self.parks.store(snapshot.parks, Ordering::Relaxed);
        self.park_timeouts
            .store(snapshot.park_timeouts, Ordering::Relaxed);
        self.park_completions
            .store(snapshot.park_completions, Ordering::Relaxed);
        self.park_total_us
            .store(snapshot.park_total_us, Ordering::Relaxed);
        self.max_park_us
            .store(snapshot.max_park_us, Ordering::Relaxed);
        self.timer_expirations
            .store(snapshot.timer_expirations, Ordering::Relaxed);
        self.inline_completion_hits
            .store(snapshot.inline_completion_hits, Ordering::Relaxed);
        self.waker_wakeups
            .store(snapshot.waker_wakeups, Ordering::Relaxed);
        self.quic_udp_tx_packets
            .store(snapshot.quic_udp_tx_packets, Ordering::Relaxed);
        self.quic_udp_rx_packets
            .store(snapshot.quic_udp_rx_packets, Ordering::Relaxed);
        self.quic_handshakes_accepted
            .store(snapshot.quic_handshakes_accepted, Ordering::Relaxed);
        self.quic_handshakes_refused
            .store(snapshot.quic_handshakes_refused, Ordering::Relaxed);
        self.quic_connections_active
            .store(snapshot.quic_connections_active, Ordering::Relaxed);
        self.http_connections_accepted
            .store(snapshot.http_connections_accepted, Ordering::Relaxed);
        self.http_connections_drained
            .store(snapshot.http_connections_drained, Ordering::Relaxed);
        self.http_connections_active
            .store(snapshot.http_connections_active, Ordering::Relaxed);
        self.http_handshake_deadline_evictions.store(
            snapshot.http_handshake_deadline_evictions,
            Ordering::Relaxed,
        );
        self.io_kernel_timeouts_fired
            .store(snapshot.io_kernel_timeouts_fired, Ordering::Relaxed);
        // Release: publishes every field store above to any reader that
        // acquires this even value.
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Read one coherent snapshot of this slot from a scraping thread.
    ///
    /// Retries while a publication round overlaps the read; after
    /// [`METRICS_SLOT_READ_RETRIES`] failed attempts it returns the last
    /// attempt's values, which are each individually true but may straddle two
    /// publication turns (monitoring semantics; see the type's notes).
    #[doc(hidden)]
    pub fn load(&self, core_id: usize) -> CoreMetricsSnapshot {
        let mut attempt = 0;
        loop {
            let seq1 = self.seq.load(Ordering::Acquire);
            if seq1 & 1 == 0 {
                let local_task_count = self.local_task_count.load(Ordering::Relaxed);
                let ready_queue_len = self.ready_queue_len.load(Ordering::Relaxed);
                let max_ready_queue_len = self.max_ready_queue_len.load(Ordering::Relaxed);
                let tasks_spawned = self.tasks_spawned.load(Ordering::Relaxed);
                let tasks_completed = self.tasks_completed.load(Ordering::Relaxed);
                let tasks_polled = self.tasks_polled.load(Ordering::Relaxed);
                let io_completions = self.io_completions.load(Ordering::Relaxed);
                let messages_processed = self.messages_processed.load(Ordering::Relaxed);
                let message_batches = self.message_batches.load(Ordering::Relaxed);
                let max_message_inbox_len = self.max_message_inbox_len.load(Ordering::Relaxed);
                let busy_rounds = self.busy_rounds.load(Ordering::Relaxed);
                let flushes = self.flushes.load(Ordering::Relaxed);
                let flush_total_us = self.flush_total_us.load(Ordering::Relaxed);
                let max_flush_us = self.max_flush_us.load(Ordering::Relaxed);
                let park_flushes = self.park_flushes.load(Ordering::Relaxed);
                let park_flush_total_us = self.park_flush_total_us.load(Ordering::Relaxed);
                let max_park_flush_us = self.max_park_flush_us.load(Ordering::Relaxed);
                let io_completion_batches = self.io_completion_batches.load(Ordering::Relaxed);
                let io_completion_total_ns = self.io_completion_total_ns.load(Ordering::Relaxed);
                let max_io_completion_batch_ns =
                    self.max_io_completion_batch_ns.load(Ordering::Relaxed);
                let max_io_completion_batch_len =
                    self.max_io_completion_batch_len.load(Ordering::Relaxed);
                let inline_poll_total_ns = self.inline_poll_total_ns.load(Ordering::Relaxed);
                let max_inline_poll_ns = self.max_inline_poll_ns.load(Ordering::Relaxed);
                let wake_total_ns = self.wake_total_ns.load(Ordering::Relaxed);
                let max_wake_ns = self.max_wake_ns.load(Ordering::Relaxed);
                let parks = self.parks.load(Ordering::Relaxed);
                let park_timeouts = self.park_timeouts.load(Ordering::Relaxed);
                let park_completions = self.park_completions.load(Ordering::Relaxed);
                let park_total_us = self.park_total_us.load(Ordering::Relaxed);
                let max_park_us = self.max_park_us.load(Ordering::Relaxed);
                let timer_expirations = self.timer_expirations.load(Ordering::Relaxed);
                let inline_completion_hits = self.inline_completion_hits.load(Ordering::Relaxed);
                let waker_wakeups = self.waker_wakeups.load(Ordering::Relaxed);
                let quic_udp_tx_packets = self.quic_udp_tx_packets.load(Ordering::Relaxed);
                let quic_udp_rx_packets = self.quic_udp_rx_packets.load(Ordering::Relaxed);
                let quic_handshakes_accepted =
                    self.quic_handshakes_accepted.load(Ordering::Relaxed);
                let quic_handshakes_refused = self.quic_handshakes_refused.load(Ordering::Relaxed);
                let quic_connections_active = self.quic_connections_active.load(Ordering::Relaxed);
                let http_connections_accepted =
                    self.http_connections_accepted.load(Ordering::Relaxed);
                let http_connections_drained =
                    self.http_connections_drained.load(Ordering::Relaxed);
                let http_connections_active = self.http_connections_active.load(Ordering::Relaxed);
                let http_handshake_deadline_evictions = self
                    .http_handshake_deadline_evictions
                    .load(Ordering::Relaxed);
                let io_kernel_timeouts_fired =
                    self.io_kernel_timeouts_fired.load(Ordering::Relaxed);
                // Acquire fence: keeps the field loads above ordered before the
                // `seq` re-load below, so agreement on the even value proves no
                // publication round overlapped them on any target architecture.
                fence(Ordering::Acquire);
                let seq2 = self.seq.load(Ordering::Acquire);
                if seq1 == seq2 {
                    return CoreMetricsSnapshot {
                        core_id,
                        local_task_count,
                        ready_queue_len,
                        max_ready_queue_len,
                        tasks_spawned,
                        tasks_completed,
                        tasks_polled,
                        io_completions,
                        messages_processed,
                        message_batches,
                        max_message_inbox_len,
                        busy_rounds,
                        flushes,
                        flush_total_us,
                        max_flush_us,
                        park_flushes,
                        park_flush_total_us,
                        max_park_flush_us,
                        io_completion_batches,
                        io_completion_total_ns,
                        max_io_completion_batch_ns,
                        max_io_completion_batch_len,
                        inline_poll_total_ns,
                        max_inline_poll_ns,
                        wake_total_ns,
                        max_wake_ns,
                        parks,
                        park_timeouts,
                        park_completions,
                        park_total_us,
                        max_park_us,
                        timer_expirations,
                        inline_completion_hits,
                        waker_wakeups,
                        quic_udp_tx_packets,
                        quic_udp_rx_packets,
                        quic_handshakes_accepted,
                        quic_handshakes_refused,
                        quic_connections_active,
                        http_connections_accepted,
                        http_connections_drained,
                        http_connections_active,
                        http_handshake_deadline_evictions,
                        io_kernel_timeouts_fired,
                    };
                }
            }
            attempt += 1;
            if attempt > METRICS_SLOT_READ_RETRIES {
                // Torn-tolerant fallback: return the fields of the last attempt.
                // Every value is still a real observation of this shard.
                return CoreMetricsSnapshot {
                    core_id,
                    local_task_count: self.local_task_count.load(Ordering::Relaxed),
                    ready_queue_len: self.ready_queue_len.load(Ordering::Relaxed),
                    max_ready_queue_len: self.max_ready_queue_len.load(Ordering::Relaxed),
                    tasks_spawned: self.tasks_spawned.load(Ordering::Relaxed),
                    tasks_completed: self.tasks_completed.load(Ordering::Relaxed),
                    tasks_polled: self.tasks_polled.load(Ordering::Relaxed),
                    io_completions: self.io_completions.load(Ordering::Relaxed),
                    messages_processed: self.messages_processed.load(Ordering::Relaxed),
                    message_batches: self.message_batches.load(Ordering::Relaxed),
                    max_message_inbox_len: self.max_message_inbox_len.load(Ordering::Relaxed),
                    busy_rounds: self.busy_rounds.load(Ordering::Relaxed),
                    flushes: self.flushes.load(Ordering::Relaxed),
                    flush_total_us: self.flush_total_us.load(Ordering::Relaxed),
                    max_flush_us: self.max_flush_us.load(Ordering::Relaxed),
                    park_flushes: self.park_flushes.load(Ordering::Relaxed),
                    park_flush_total_us: self.park_flush_total_us.load(Ordering::Relaxed),
                    max_park_flush_us: self.max_park_flush_us.load(Ordering::Relaxed),
                    io_completion_batches: self.io_completion_batches.load(Ordering::Relaxed),
                    io_completion_total_ns: self.io_completion_total_ns.load(Ordering::Relaxed),
                    max_io_completion_batch_ns: self
                        .max_io_completion_batch_ns
                        .load(Ordering::Relaxed),
                    max_io_completion_batch_len: self
                        .max_io_completion_batch_len
                        .load(Ordering::Relaxed),
                    inline_poll_total_ns: self.inline_poll_total_ns.load(Ordering::Relaxed),
                    max_inline_poll_ns: self.max_inline_poll_ns.load(Ordering::Relaxed),
                    wake_total_ns: self.wake_total_ns.load(Ordering::Relaxed),
                    max_wake_ns: self.max_wake_ns.load(Ordering::Relaxed),
                    parks: self.parks.load(Ordering::Relaxed),
                    park_timeouts: self.park_timeouts.load(Ordering::Relaxed),
                    park_completions: self.park_completions.load(Ordering::Relaxed),
                    park_total_us: self.park_total_us.load(Ordering::Relaxed),
                    max_park_us: self.max_park_us.load(Ordering::Relaxed),
                    timer_expirations: self.timer_expirations.load(Ordering::Relaxed),
                    inline_completion_hits: self.inline_completion_hits.load(Ordering::Relaxed),
                    waker_wakeups: self.waker_wakeups.load(Ordering::Relaxed),
                    quic_udp_tx_packets: self.quic_udp_tx_packets.load(Ordering::Relaxed),
                    quic_udp_rx_packets: self.quic_udp_rx_packets.load(Ordering::Relaxed),
                    quic_handshakes_accepted: self.quic_handshakes_accepted.load(Ordering::Relaxed),
                    quic_handshakes_refused: self.quic_handshakes_refused.load(Ordering::Relaxed),
                    quic_connections_active: self.quic_connections_active.load(Ordering::Relaxed),
                    http_connections_accepted: self
                        .http_connections_accepted
                        .load(Ordering::Relaxed),
                    http_connections_drained: self.http_connections_drained.load(Ordering::Relaxed),
                    http_connections_active: self.http_connections_active.load(Ordering::Relaxed),
                    http_handshake_deadline_evictions: self
                        .http_handshake_deadline_evictions
                        .load(Ordering::Relaxed),
                    io_kernel_timeouts_fired: self.io_kernel_timeouts_fired.load(Ordering::Relaxed),
                };
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeMetrics {
    pub cores: Vec<CoreMetricsSnapshot>,
}

/// Owner-thread resource counts published exactly once when a worker exits.
/// The report is control-plane evidence for shutdown, not hot-path metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoreTerminationSnapshot {
    pub core_id: usize,
    pub task_arena_len: usize,
    pub local_task_count: usize,
    pub ready_queue_len: usize,
    pub timer_count: usize,
    pub message_inbox_len: usize,
    pub owner_ready_len: usize,
    pub owner_completion_len: usize,
    pub queued_submissions: usize,
    pub pending_operations: usize,
    pub retained_descriptors: usize,
    /// Acquire/release balance for descriptor leases and pending operations
    /// (see [`crate::io::ResourceLedger`] for the equations). Quiescence
    /// requires [`ResourceBalanceSnapshot::is_balanced_and_empty`].
    pub resources: crate::io::ResourceBalanceSnapshot,
}

impl CoreTerminationSnapshot {
    pub fn is_zero(&self) -> bool {
        self.task_arena_len == 0
            && self.local_task_count == 0
            && self.ready_queue_len == 0
            && self.timer_count == 0
            && self.message_inbox_len == 0
            && self.owner_ready_len == 0
            && self.owner_completion_len == 0
            && self.queued_submissions == 0
            && self.pending_operations == 0
            && self.retained_descriptors == 0
            && self.resources.is_balanced_and_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeTerminationSnapshot {
    pub cores: Vec<CoreTerminationSnapshot>,
}

impl RuntimeTerminationSnapshot {
    pub fn all_zero(&self) -> bool {
        !self.cores.is_empty() && self.cores.iter().all(CoreTerminationSnapshot::is_zero)
    }
}

#[derive(Debug, Default)]
struct CoreMetrics {
    tasks_spawned: u64,
    tasks_completed: u64,
    tasks_polled: u64,
    io_completions: u64,
    messages_processed: u64,
    message_batches: u64,
    max_ready_queue_len: usize,
    max_message_inbox_len: usize,
    busy_rounds: u64,
    flushes: u64,
    flush_total_us: u64,
    max_flush_us: u64,
    park_flushes: u64,
    park_flush_total_us: u64,
    max_park_flush_us: u64,
    io_completion_batches: u64,
    io_completion_total_ns: u64,
    max_io_completion_batch_ns: u64,
    max_io_completion_batch_len: usize,
    inline_poll_total_ns: u64,
    max_inline_poll_ns: u64,
    wake_total_ns: u64,
    max_wake_ns: u64,
    parks: u64,
    park_timeouts: u64,
    park_completions: u64,
    park_total_us: u64,
    max_park_us: u64,
    timer_expirations: u64,
    inline_completion_hits: u64,
    waker_wakeups: u64,
}

/// Individual CPU core executor - completely independent
pub struct CpuCore {
    /// Stable shard identity used in TaskId/TaskKey.
    id: usize,
    /// Host CPU selected during startup. This is deliberately separate from
    /// the dense shard id because Linux cpusets may contain non-contiguous IDs.
    #[cfg(target_os = "linux")]
    affinity_cpu: usize,
    /// Fixed-capacity shard-local task arena. Readiness is tracked separately
    /// in `ready_queue`; full TaskKey validation rejects stale wakes.
    task_queue: TaskArena<Task>,
    /// Local ready queue populated by task wakers.
    /// Bounded Arc-backed queue receives wakes from escaped wakers.
    ready_queue: ReadyQueue,
    overflow_hint: OverflowHint,
    owner_ready_queue: Vec<OwnerCompletion>,
    /// Message inbox from other cores
    message_inbox: Receiver<CoreMessage>,
    /// The owner-side view of the same bounded mailbox channel: its slot-credit
    /// accounting is released as each message is received.
    mailbox: Arc<OwnerMailbox>,
    /// Startup acknowledgement held until owner-thread TLS/driver context is
    /// installed by `run`.
    ready_sender: Option<std::sync::mpsc::Sender<std::result::Result<(), String>>>,
    /// Local timer wheel
    timer_wheel: TimerWheel,
    /// Cross-thread cancel route for timers registered on `timer_wheel`,
    /// installed into the worker TLS by the context guard.
    timer_cancel_outbox: crate::cpu::TimerCancelOutbox,
    /// Idle park timeout, configured at runtime startup.
    park_timeout: Duration,
    /// Per-core park wakeup flag, shared with the runtime control plane.
    #[cfg(target_os = "linux")]
    sleep_gate: Arc<WorkerSleepGate>,
    #[cfg(target_os = "linux")]
    /// Eventfd used to wake the worker when a cross-core message arrives.
    wakeup_eventfd: RawFd,
    #[cfg(target_os = "linux")]
    /// Wake poll armed while the worker is parked.
    wakeup_poll_armed: bool,
    #[cfg(target_os = "linux")]
    /// Token for the armed wake poll, so the completion can be ignored.
    wakeup_poll_token: Option<IoToken>,
    /// Per-core I/O state — also holds the io_backend via `io_state.io_backend`.
    /// Owned directly by worker; never shared across shards.
    io_state: CpuIoState,
    /// Shutdown flag
    shutdown: Arc<AtomicBool>,
    /// Escalation flag set by the control plane after the graceful deadline.
    /// The worker owns and drops all remaining task/I/O state before returning.
    force_shutdown: Arc<AtomicBool>,
    /// Graceful drain mode: reject new control-plane spawns at the runtime
    /// level, but let already queued and running shard-local tasks finish.
    draining: bool,
    /// Task counter for this core
    local_task_count: usize,
    /// Countdown for polling cross-core messages while the shard is busy.
    message_poll_ticks: usize,
    /// Maximum local tasks polled in one turn before returning to the event loop.
    task_poll_budget: usize,
    /// Shard-local metrics. Plain fields maintained inline by the owner;
    /// published into the worker's single-writer slot at the event-loop
    /// boundary, rate-limited by `metrics_publish_min_interval` (see
    /// `publish_metrics_if_due`), never touched by another thread.
    metrics: CoreMetrics,
    /// Ready-queue depth published for cross-core spawn selection.
    ///
    /// Single writer (this owner thread), lock-free readers on any thread, so
    /// the data plane still owns its work: nothing here is written by another
    /// shard. The value is a *balance hint*. Readers may observe a stale depth
    /// because publication happens once per event-loop turn; that costs
    /// balance, never correctness. Admission, shutdown and task ownership
    /// never read it.
    ///
    /// Cache-padded so one shard's publication cannot invalidate another
    /// shard's copy of the signal.
    ready_hint: Arc<CachePadded<AtomicUsize>>,
    /// Single-writer metrics slot this worker publishes into at the
    /// event-loop boundary, rate-limited by `metrics_publish_min_interval`
    /// (the final publication at exit bypasses that limit). Same ownership
    /// shape as `ready_hint`: the owning worker is the only writer, scrapes
    /// read lock-free, and the slot is cache-padded against neighbouring
    /// shards.
    metrics_slot: Arc<CachePadded<CoreMetricsSlot>>,
    /// Minimum interval between loop-boundary publications into
    /// `metrics_slot`, resolved once at worker startup from
    /// `MINISS_METRICS_PUBLISH_MIN_MS`. `Duration::ZERO` publishes on every
    /// turn.
    metrics_publish_min_interval: Duration,
    /// When this owner last published `metrics_slot` at the loop boundary.
    /// Owner-local plain field: no other thread reads or writes it, so the
    /// freshness check adds no synchronization anywhere.
    last_metrics_publish: Option<Instant>,
    /// Control-plane report written once after the owner has drained its state.
    // Write-once publication: the owning worker sets it during exit, the
    // coordinator reads it after joining. `OnceLock` gives lock-free reads
    // instead of a mutex that only ever holds one value.
    termination_report: Arc<std::sync::OnceLock<CoreTerminationSnapshot>>,
}

/// Type alias for the per-core worker executor.
pub type Worker = CpuCore;

impl CpuCore {
    /// Create new CPU core. The platform-gated constructor keeps the driver,
    /// wakeup fd, and ownership flags explicit; the argument count is kept
    /// local rather than introducing a shared configuration object.
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: usize,
        #[cfg(target_os = "linux")] affinity_cpu: usize,
        runtime_generation: u16,
        io_backend: Box<dyn IoProvider<Completion = IoCompletion>>,
        shutdown: Arc<AtomicBool>,
        force_shutdown: Arc<AtomicBool>,
        ready_hint: Arc<CachePadded<AtomicUsize>>,
        metrics_slot: Arc<CachePadded<CoreMetricsSlot>>,
        #[cfg(target_os = "linux")] sleep_gate: Arc<WorkerSleepGate>,
        message_inbox: Receiver<CoreMessage>,
        mailbox: Arc<OwnerMailbox>,
        ready_sender: std::sync::mpsc::Sender<std::result::Result<(), String>>,
        timer_cancel_outbox: crate::cpu::TimerCancelOutbox,
        park_timeout: Duration,
        // Write-once publication: the owning worker sets it during exit, the
        // coordinator reads it after joining. `OnceLock` gives lock-free reads
        // instead of a mutex that only ever holds one value.
        termination_report: Arc<std::sync::OnceLock<CoreTerminationSnapshot>>,
        #[cfg(target_os = "linux")] wakeup_eventfd: RawFd,
    ) -> Self {
        let mut io_state = CpuIoState::default();
        io_state.io_backend = io_backend;

        Self {
            id,
            #[cfg(target_os = "linux")]
            affinity_cpu,
            task_queue: TaskArena::with_capacity(runtime_generation, id as u16, 65_536),
            ready_queue: Arc::new(ArrayQueue::new(65_536)),
            overflow_hint: Arc::new(AtomicBool::new(false)),
            owner_ready_queue: Vec::with_capacity(256),
            message_inbox,
            mailbox,
            ready_sender: Some(ready_sender),
            timer_wheel: TimerWheel::new(1024, 1),
            timer_cancel_outbox,
            park_timeout,
            #[cfg(target_os = "linux")]
            sleep_gate,
            #[cfg(target_os = "linux")]
            wakeup_eventfd,
            #[cfg(target_os = "linux")]
            wakeup_poll_armed: false,
            #[cfg(target_os = "linux")]
            wakeup_poll_token: None,
            io_state,
            shutdown,
            force_shutdown,
            ready_hint,
            metrics_slot,
            draining: false,
            local_task_count: 0,
            message_poll_ticks: 0,
            task_poll_budget: crate::config::task_poll_budget(),
            metrics: CoreMetrics::default(),
            metrics_publish_min_interval: crate::config::metrics_publish_min_interval(),
            last_metrics_publish: None,
            termination_report,
        }
    }

    fn metrics_snapshot(&self) -> CoreMetricsSnapshot {
        // A2: the shard's QUIC bridge counters live in a shard-local
        // thread-local (crate::quic::stats) and are folded here on the
        // worker thread, outside the hot path — one coherent sample per
        // publication, copied verbatim into the snapshot (and from there into
        // the single-writer slot).
        let quic = crate::quic::stats::snapshot();
        // The HTTP server and io-backend shard-local counters are folded on the
        // same publication boundary, from the same kind of thread-local.
        let http = crate::http::stats::snapshot();
        let io_stats = crate::io::stats::snapshot();
        CoreMetricsSnapshot {
            core_id: self.id,
            local_task_count: self.local_task_count,
            ready_queue_len: self.ready_queue.len(),
            max_ready_queue_len: self.metrics.max_ready_queue_len,
            tasks_spawned: self.metrics.tasks_spawned,
            tasks_completed: self.metrics.tasks_completed,
            tasks_polled: self.metrics.tasks_polled,
            io_completions: self.metrics.io_completions,
            messages_processed: self.metrics.messages_processed,
            message_batches: self.metrics.message_batches,
            max_message_inbox_len: self.metrics.max_message_inbox_len,
            busy_rounds: self.metrics.busy_rounds,
            flushes: self.metrics.flushes,
            flush_total_us: self.metrics.flush_total_us,
            max_flush_us: self.metrics.max_flush_us,
            park_flushes: self.metrics.park_flushes,
            park_flush_total_us: self.metrics.park_flush_total_us,
            max_park_flush_us: self.metrics.max_park_flush_us,
            io_completion_batches: self.metrics.io_completion_batches,
            io_completion_total_ns: self.metrics.io_completion_total_ns,
            max_io_completion_batch_ns: self.metrics.max_io_completion_batch_ns,
            max_io_completion_batch_len: self.metrics.max_io_completion_batch_len,
            inline_poll_total_ns: self.metrics.inline_poll_total_ns,
            max_inline_poll_ns: self.metrics.max_inline_poll_ns,
            wake_total_ns: self.metrics.wake_total_ns,
            max_wake_ns: self.metrics.max_wake_ns,
            parks: self.metrics.parks,
            park_timeouts: self.metrics.park_timeouts,
            park_completions: self.metrics.park_completions,
            park_total_us: self.metrics.park_total_us,
            max_park_us: self.metrics.max_park_us,
            timer_expirations: self.metrics.timer_expirations,
            inline_completion_hits: self.metrics.inline_completion_hits,
            waker_wakeups: self.metrics.waker_wakeups,
            quic_udp_tx_packets: quic.udp_tx_packets,
            quic_udp_rx_packets: quic.udp_rx_packets,
            quic_handshakes_accepted: quic.handshakes_accepted,
            quic_handshakes_refused: quic.handshakes_refused,
            quic_connections_active: quic.connections_active,
            http_connections_accepted: http.connections_accepted,
            http_connections_drained: http.connections_drained,
            http_connections_active: http.connections_active,
            http_handshake_deadline_evictions: http.handshake_deadline_evictions,
            io_kernel_timeouts_fired: io_stats.kernel_timeouts_fired,
        }
    }

    fn termination_snapshot(&self) -> CoreTerminationSnapshot {
        // SAFETY: this method runs on the owner thread after the event loop
        // has stopped touching these shard-local containers.
        let owner_completion_len = unsafe { &*self.io_state.owner_completions.get() }.len();
        CoreTerminationSnapshot {
            core_id: self.id,
            task_arena_len: self.task_queue.len(),
            local_task_count: self.local_task_count,
            ready_queue_len: self.ready_queue.len(),
            timer_count: self.timer_wheel.pending_count(),
            message_inbox_len: self.message_inbox.len(),
            owner_ready_len: self.owner_ready_queue.len(),
            owner_completion_len,
            queued_submissions: self.io_state.io_backend.pending_submission_count(),
            pending_operations: self.io_state.io_backend.pending_operation_count(),
            retained_descriptors: self.io_state.io_backend.retained_descriptor_count(),
            resources: self.io_state.io_backend.resource_balance(),
        }
    }

    /// Publish this shard's ready-queue depth for cross-core spawn selection.
    ///
    /// Called once per event-loop turn, after messages, completions, timers and
    /// task polls have all settled, so the stored value is the runnable work a
    /// spawning thread should route around. `Relaxed` is sufficient and is the
    /// whole point of the signal: it publishes a single self-consistent
    /// integer, and no reader uses it to order anything else.
    #[inline]
    fn publish_ready_hint(&self) {
        self.ready_hint
            .store(self.ready_queue.len(), Ordering::Relaxed);
    }

    /// Publish this shard's metrics into its single-writer slot,
    /// unconditionally.
    ///
    /// Only the worker's exit path calls this: park accounting and the last
    /// drain rounds mutate counters after the final rate-limited boundary
    /// publication, and the slot freezes when this thread goes away, so the
    /// final publication must always fire — the minimum publication interval
    /// never suppresses it. The event-loop boundary uses the rate-limited
    /// [`Self::publish_metrics_if_due`] instead.
    ///
    /// The cost is one plain copy of counters this thread already maintains —
    /// no syscalls, no messages, no branch, and no atomics on the request path
    /// itself (the request-path counters stay plain fields; see AGENTS.md
    /// MUST #6: aggregation happens outside the hot path, on the reader's
    /// thread).
    #[inline]
    fn publish_metrics(&self) {
        let snapshot = self.metrics_snapshot();
        self.metrics_slot.publish(&snapshot);
    }

    /// Publish this shard's metrics at the event-loop boundary if the minimum
    /// publication interval has elapsed.
    ///
    /// Runs at the same boundary as [`Self::publish_ready_hint`]: after
    /// messages, completions, timers and task polls have all settled, so a
    /// scrape reads a turn-boundary view rather than a mid-turn one. The
    /// publication is rate-limited to [`Self::metrics_publish_min_interval`]
    /// (`MINISS_METRICS_PUBLISH_MIN_MS`, default 10 s, `0` = every turn): a
    /// slot snapshot carries cumulative counters since process start
    /// (monotonic, never deltas), so a scrape that observes a rate-limited
    /// slot reads complete data that is at most one interval old — staleness
    /// costs freshness, never correctness. The final publication on worker
    /// exit bypasses this gate (see [`Self::publish_metrics`]).
    #[inline]
    fn publish_metrics_if_due(&mut self) {
        let due = match self.last_metrics_publish {
            None => true,
            Some(last) => last.elapsed() >= self.metrics_publish_min_interval,
        };
        if due {
            self.publish_metrics();
            self.last_metrics_publish = Some(Instant::now());
        }
    }

    fn publish_termination_snapshot(&self) {
        // A second publish means the worker ran its exit path twice; that is
        // a runtime bug, not a condition to absorb silently.
        let _ = self.termination_report.set(self.termination_snapshot());
    }

    /// Arm this shard's own parking poll.
    ///
    /// # Why this is not a [`crate::io::ReadinessArm`]
    ///
    /// The readiness-arm guard owns a registration whose completion is consumed
    /// by the guard's own `Future` and whose retirement is the guard's `Drop`.
    /// This registration is different in both halves, by design:
    ///
    /// - Its completion is consumed by the event loop's drain, not by a future.
    ///   `process_io_completions` recognises the token as the parking poll and
    ///   retires the slot itself (`recycle_unprepared_slot`); the poll never
    ///   prepares a cpu-side slot, so it has no waker or pending task to store.
    /// - Its retirement is deliberately *not* eager. Findings #40 fixed a
    ///   shutdown stall whose root cause was cancelling this poll and then
    ///   counting it as still pending: `cancel` only asks the kernel, and the
    ///   slot leaves `pending_ops` at the terminal CQE. `retire_wakeup_poll`
    ///   therefore leaves the token installed through the bounded reap so the
    ///   drain recognises that CQE and retires the bookkeeping in the same turn.
    ///   A guard's `Drop` would retire eagerly through `cancel_and_discard`,
    ///   which is exactly the accounting moment findings #40 moved away from.
    ///
    /// The abandonment class the guard exists for (D24 / findings #43) is a
    /// *future owner* going away while its registration is still armed. This
    /// poll's owner is the shard's event loop, which is also the drain that
    /// retires it; there is no separate owner to abandon it. The pairing is
    /// therefore kept here, with the drain's special treatment documented at
    /// both ends (`process_io_completions` and `retire_wakeup_poll`).
    #[cfg(target_os = "linux")]
    fn arm_wakeup_poll(&mut self) {
        if self.wakeup_poll_armed {
            return;
        }

        let Ok(token) = self.io_state.io_backend.submit(crate::io::Op::PollAdd {
            fd: self.wakeup_eventfd,
            events: libc::POLLIN as u32,
            multishot: false,
        }) else {
            return;
        };
        self.wakeup_poll_token = Some(token);
        self.wakeup_poll_armed = true;
        self.io_state.io_backend.flush();
    }

    #[cfg(target_os = "linux")]
    fn clear_wakeup_poll(&mut self) {
        self.wakeup_poll_armed = false;
        self.wakeup_poll_token = None;
        drain_wakeup_eventfd(self.wakeup_eventfd);
    }

    /// Bounded owner-thread drain window: give terminal CQEs a chance to land
    /// so an operation the kernel was asked to cancel can leave `pending_ops`.
    ///
    /// Run by the two teardown paths that must observe
    /// [`IoBackend::pending_operation_count`] reach zero on this thread.  The
    /// bound is what keeps a kernel that never answers from turning into an
    /// unbounded wait.
    fn reap_pending_operations(&mut self, rounds: usize) {
        for _ in 0..rounds {
            if self.io_state.io_backend.pending_operation_count() == 0 {
                return;
            }
            let _ = self.io_state.io_backend.park(Duration::from_millis(1));
            let _ = self.process_io_completions(true);
        }
    }

    /// Retire this shard's parking poll so a draining shard can quiesce.
    ///
    /// While running the poll is what wakes a parked worker.  While draining it
    /// is the one pending operation that can keep the drain-exit predicate false
    /// forever: `arm_wakeup_poll` submits it for the park, `cancel` only *asks*
    /// the kernel to retire it, and its slot leaves `pending_ops` — and with it
    /// [`IoBackend::pending_operation_count`] — only when its terminal CQE is
    /// drained here.  The token is deliberately left installed through the reap:
    /// the drain recognises that completion as the parking poll and retires the
    /// bookkeeping itself, the same way it does when the poll fires a wakeup.
    #[cfg(target_os = "linux")]
    fn retire_wakeup_poll(&mut self) {
        if !self.wakeup_poll_armed {
            return;
        }
        if let Some(token) = self.wakeup_poll_token {
            let _ = self.io_state.io_backend.cancel(token);
            self.io_state.io_backend.flush();
        }
        self.reap_pending_operations(CANCEL_REAP_ROUNDS);
        // `reap_pending_operations` clears the armed bookkeeping when it drains
        // the completion; do it here too for the case where the poll was already
        // terminal before the cancel reached the kernel and no CQE remained.
        self.clear_wakeup_poll();
    }

    /// Execute local ready tasks.
    ///
    /// Alias: [`Self::execute_tasks`].
    #[inline]
    pub fn tick_tasks(&mut self) -> bool {
        self.execute_tasks()
    }

    /// Process messages from other cores in inbox.
    ///
    /// Alias: [`Self::process_messages`].
    #[inline]
    pub fn drain_inbox(&mut self) -> bool {
        self.process_messages()
    }

    /// Outer event-loop park: calls `driver.park(self.park_timeout)`, updates metrics,
    /// and executes any tasks woken by arriving completions.
    pub fn park_or_poll<D: crate::io::EventLoopDriver>(&mut self, driver: &mut D) -> usize {
        self.metrics.parks += 1;
        let park_started = Instant::now();
        let n_completions = driver.park(self.park_timeout);
        let park_elapsed_us = park_started.elapsed().as_micros() as u64;
        let (park_flushes, park_flush_total_us, max_park_flush_us) = driver.take_park_flush_stats();
        #[cfg(target_os = "linux")]
        self.sleep_gate.end_sleep();
        self.metrics.park_total_us += park_elapsed_us;
        self.metrics.max_park_us = self.metrics.max_park_us.max(park_elapsed_us);
        self.metrics.park_flushes += park_flushes;
        self.metrics.park_flush_total_us += park_flush_total_us;
        self.metrics.max_park_flush_us = self.metrics.max_park_flush_us.max(max_park_flush_us);
        if n_completions == 0 {
            self.metrics.park_timeouts += 1;
        } else {
            self.metrics.park_completions += n_completions as u64;
        }

        if n_completions > 0 {
            let _ = self.process_io_completions(true);
        }
        // Execute tasks that were just woken by the park+drain
        if self.tick_tasks() {
            self.metrics.flushes += 1;
            let flush_started = Instant::now();
            driver.flush();
            let flush_elapsed_us = flush_started.elapsed().as_micros() as u64;
            self.metrics.flush_total_us += flush_elapsed_us;
            self.metrics.max_flush_us = self.metrics.max_flush_us.max(flush_elapsed_us);
        }
        n_completions
    }

    /// Inner work loop: process inter-core messages, completions, tasks, and timers
    /// until queues are drained or productive budget is reached.
    pub fn tick_work<D: crate::io::EventLoopDriver>(&mut self, driver: &mut D) -> bool {
        /// Maximum productive inner-loop iterations (a round that polled a
        /// task, drained a CQE, processed a message, or expired a timer)
        /// before forcing a park — the anti-starvation backstop for
        /// continuously self-waking tasks.  Empty check rounds never count:
        /// they exit to the event-driven park at step 6 (finding #46).
        const MAX_BUSY_ROUNDS: u32 = 96;
        const MESSAGE_POLL_TICKS_LIGHT: usize = 3;
        const MESSAGE_POLL_TICKS_BUSY: usize = 15;
        let mut ready_timers = Vec::with_capacity(crate::config::EXPECTED_WAKEUP_COUNT);
        let mut busy_rounds: u32 = 0;
        let mut any_work_done = false;

        loop {
            let mut work_done = false;
            // 1. Process inter-core messages.
            //    Check immediately when messages are waiting, when the
            //    ready queue is empty, or every Nth tick under load.
            //    Reserved I/O retirements bypass that cadence below.
            if self.draining
                || self.ready_queue.is_empty()
                || self.message_poll_ticks == 0
                || self.mailbox.has_queued_retirement()
            {
                work_done |= self.drain_inbox();
                self.message_poll_ticks = if self.ready_queue.len() < 8 {
                    MESSAGE_POLL_TICKS_LIGHT
                } else {
                    MESSAGE_POLL_TICKS_BUSY
                };
            } else {
                self.message_poll_ticks -= 1;
            }

            // 2. Process I/O completions — may wake tasks into ready_queue.
            work_done |= self.process_io_completions(false);

            // 2b. Reclaim leases quarantined by abandoned (dropped-while-
            //     submitted) operations whose terminal completion was just
            //     confirmed at the slot release above. No-op while the
            //     quarantine is empty; unconfirmed entries stay quarantined
            //     until their token is confirmed or shutdown drains them.
            //     Architecture audit: thread-local, owner-thread-only, zero
            //     shared state, locks, atomics, or cross-core traffic.
            crate::lease::reclaim_buffer_quarantine();
            crate::lease::reclaim_descriptor_quarantine();

            // 3. Execute ready tasks — may submit new SQEs.
            work_done |= self.tick_tasks();

            // 4. Submit pending SQEs to kernel (no wait).
            //    During busy periods this lets the kernel start working on
            //    I/O immediately instead of deferring it to park().
            if work_done {
                self.metrics.flushes += 1;
                let flush_started = Instant::now();
                driver.flush();
                let flush_elapsed_us = flush_started.elapsed().as_micros() as u64;
                self.metrics.flush_total_us += flush_elapsed_us;
                self.metrics.max_flush_us = self.metrics.max_flush_us.max(flush_elapsed_us);
            }

            // 5. Process expired timers — they also put tasks into ready_queue.
            if self.timer_wheel.has_pending() {
                let now = driver.now();
                work_done |= self.process_timers(now, &mut ready_timers);
            }

            // 5b. Republish the runnable-work depth for spawn selection and
            // the shard's metrics for control-plane scrapes. Placed after
            // every producer of ready work and before the exit check, so
            // the stored values reflect this turn's settled state rather
            // than a mid-turn snapshot.  The metrics publication is
            // rate-limited to the minimum publication interval (cumulative
            // counters make staleness safe); the ready-depth hint is not,
            // because spawn selection always wants fresh balance data.
            self.publish_ready_hint();
            self.publish_metrics_if_due();

            any_work_done |= work_done;

            // 6. Nothing left to do — exit inner loop, go park (wait for
            //    I/O).  This is the event-driven block.  Reaching this
            //    point with `work_done == false` means the CQ peek found
            //    nothing, the ready and owner queues are empty, no message
            //    arrived, and no timer expired: the correct move is to
            //    block in `park(timeout)`, which also hands deferred SQEs
            //    below the flush batch threshold to the kernel via its
            //    submit_and_wait ("submit once via park").  Counting that
            //    deferral as work here — the removed flush-as-work path —
            //    made the loop re-scan empty queues once per microsecond
            //    between events: at 7 workers x 32 keep-alive connections
            //    the event interval (~20-30µs) dwarfs the per-round cost
            //    (~1µs), so the loop burned ~1 core per worker re-checking
            //    nothing (finding #46: busy_rounds/polled ≈ 17:1, ~8k
            //    parks/s, CPU 4.5x monoio).  Under saturation this branch
            //    is not reached (the ready queue holds work every round),
            //    so the syscall-rate rationale of the two-level loop is
            //    untouched.
            if !work_done {
                break;
            }

            // 7. Bounding: prevent I/O starvation.  `busy_rounds` counts
            //    only productive rounds — at least one task polled, one
            //    CQE drained, one message processed, or one timer expired.
            //    Empty check rounds exited at step 6 and never increment
            //    it, so MAX_BUSY_ROUNDS is purely the anti-starvation
            //    backstop for continuously self-waking tasks: after 96
            //    consecutive productive rounds, force a park to let the
            //    kernel push completions and timers fire.
            busy_rounds += 1;
            self.metrics.busy_rounds += 1;
            if busy_rounds >= MAX_BUSY_ROUNDS {
                break;
            }
        }

        any_work_done
    }

    /// Execute one turn of the event loop with runtime context entered.
    ///
    /// Returns `(work_done, completions)`.
    pub fn run_one_turn<D: crate::io::EventLoopDriver>(&mut self, driver: &mut D) -> (bool, usize) {
        // SAFETY: CpuCore owns io_state and timer_wheel for the duration of the turn.
        let _guard = unsafe {
            RuntimeContextGuard::enter(
                &self.io_state,
                &mut self.timer_wheel,
                Some(self.id),
                Some(self.timer_cancel_outbox.clone()),
            )
        };
        struct LocalSpawnContextGuard;
        impl Drop for LocalSpawnContextGuard {
            fn drop(&mut self) {
                LOCAL_SPAWN_QUEUE.with(|queue| queue.borrow_mut().clear());
                LOCAL_SPAWN_COUNT.with(|count| count.set(0));
            }
        }
        let _local_spawn_context = LocalSpawnContextGuard;

        let work_done = self.tick_work(driver);
        let completions = self.park_or_poll(driver);
        (work_done, completions)
    }

    /// Run event loop with an explicit [`EventLoopDriver`].
    pub fn run_with_driver<D: crate::io::EventLoopDriver>(&mut self, driver: &mut D) -> Result<()> {
        // SAFETY: CpuCore owns both fields for the whole run invocation; the
        // context guard drops before CpuCore can be moved or destroyed.
        let _runtime_context = unsafe {
            RuntimeContextGuard::enter(
                &self.io_state,
                &mut self.timer_wheel,
                Some(self.id),
                Some(self.timer_cancel_outbox.clone()),
            )
        };
        struct LocalSpawnContextGuard;
        impl Drop for LocalSpawnContextGuard {
            fn drop(&mut self) {
                LOCAL_SPAWN_QUEUE.with(|queue| queue.borrow_mut().clear());
                LOCAL_SPAWN_COUNT.with(|count| count.set(0));
            }
        }
        let _local_spawn_context = LocalSpawnContextGuard;

        loop {
            if self.force_shutdown.load(Ordering::Acquire) {
                self.io_state.io_backend.cancel_all();
                driver.flush();
                self.reap_pending_operations(CANCEL_REAP_ROUNDS);
                self.task_queue.clear();
                while self.ready_queue.pop().is_some() {}
                self.timer_wheel.clear();
                self.owner_ready_queue.clear();
                // SAFETY: the worker owns this completion storage during
                // forced teardown; no other thread can access it.
                unsafe { (&mut *self.io_state.owner_completions.get()).clear() };
                self.local_task_count = 0;
                self.draining = true;
                break;
            }
            if self.shutdown.load(Ordering::Acquire) {
                self.draining = true;
            }

            self.tick_work(driver);

            if self.draining
                && self.local_task_count == 0
                && self.ready_queue.is_empty()
                && self.message_inbox.is_empty()
                && driver.pending_operation_count() == 0
            {
                break;
            }

            let _n_completions = self.park_or_poll(driver);

            if self.draining
                && self.local_task_count == 0
                && self.ready_queue.is_empty()
                && self.message_inbox.is_empty()
                && driver.pending_operation_count() == 0
            {
                break;
            }
        }
        Ok(())
    }

    /// Main event loop - shared-nothing execution
    pub fn run(&mut self) -> Result<()> {
        // Bind to CPU core for optimal cache locality
        if let Err(err) = self.bind_to_cpu() {
            if let Some(sender) = self.ready_sender.take() {
                let _ = sender.send(Err(format!("{err:?}")));
            }
            return Err(err);
        }
        // SAFETY: CpuCore owns both fields for the whole run invocation; the
        // context guard drops before CpuCore can be moved or destroyed.
        let _runtime_context = unsafe {
            RuntimeContextGuard::enter(
                &self.io_state,
                &mut self.timer_wheel,
                Some(self.id),
                Some(self.timer_cancel_outbox.clone()),
            )
        };
        struct LocalSpawnContextGuard;
        impl Drop for LocalSpawnContextGuard {
            fn drop(&mut self) {
                LOCAL_SPAWN_QUEUE.with(|queue| queue.borrow_mut().clear());
                LOCAL_SPAWN_COUNT.with(|count| count.set(0));
            }
        }
        let _local_spawn_context = LocalSpawnContextGuard;
        if let Some(sender) = self.ready_sender.take() {
            let _ = sender.send(Ok(()));
        }

        tracing::info!("CPU core {} started", self.id);

        const MAX_BUSY_ROUNDS: u32 = 96;
        const MESSAGE_POLL_TICKS_LIGHT: usize = 3;
        const MESSAGE_POLL_TICKS_BUSY: usize = 15;
        let mut ready_timers = Vec::with_capacity(crate::config::EXPECTED_WAKEUP_COUNT);

        loop {
            if self.force_shutdown.load(Ordering::Acquire) {
                self.io_state.io_backend.cancel_all();
                self.io_state.io_backend.flush();
                self.reap_pending_operations(CANCEL_REAP_ROUNDS);
                self.task_queue.clear();
                while self.ready_queue.pop().is_some() {}
                self.timer_wheel.clear();
                self.owner_ready_queue.clear();
                // SAFETY: the worker owns this completion storage during
                // forced teardown; no other thread can access it.
                unsafe { (&mut *self.io_state.owner_completions.get()).clear() };
                self.local_task_count = 0;
                self.draining = true;
                break;
            }
            if self.shutdown.load(Ordering::Acquire) {
                self.draining = true;
            }

            let mut busy_rounds: u32 = 0;
            loop {
                let mut work_done = false;
                if self.draining
                    || self.ready_queue.is_empty()
                    || self.message_poll_ticks == 0
                    || self.mailbox.has_queued_retirement()
                {
                    work_done |= self.drain_inbox();
                    self.message_poll_ticks = if self.ready_queue.len() < 8 {
                        MESSAGE_POLL_TICKS_LIGHT
                    } else {
                        MESSAGE_POLL_TICKS_BUSY
                    };
                } else {
                    self.message_poll_ticks -= 1;
                }

                work_done |= self.process_io_completions(false);
                work_done |= self.tick_tasks();

                if work_done {
                    self.metrics.flushes += 1;
                    let flush_started = Instant::now();
                    self.io_state.io_backend.flush();
                    let flush_elapsed_us = flush_started.elapsed().as_micros() as u64;
                    self.metrics.flush_total_us += flush_elapsed_us;
                    self.metrics.max_flush_us = self.metrics.max_flush_us.max(flush_elapsed_us);
                }

                if self.timer_wheel.has_pending() {
                    let now = Instant::now();
                    work_done |= self.process_timers(now, &mut ready_timers);
                }

                self.publish_ready_hint();
                self.publish_metrics_if_due();

                if !work_done {
                    break;
                }

                busy_rounds += 1;
                self.metrics.busy_rounds += 1;
                if busy_rounds >= MAX_BUSY_ROUNDS {
                    break;
                }
            }

            if self.draining
                && self.local_task_count == 0
                && self.ready_queue.is_empty()
                && self.message_inbox.is_empty()
                && self.io_state.io_backend.pending_operation_count() == 0
            {
                break;
            }

            // --- OUTER: park (submit_and_wait, blocks for I/O) ---
            #[cfg(target_os = "linux")]
            let should_park = self.sleep_gate.begin_sleep();
            #[cfg(target_os = "linux")]
            if !should_park {
                self.sleep_gate.end_sleep();
                continue;
            }
            #[cfg(target_os = "linux")]
            if self.drain_inbox() {
                self.sleep_gate.end_sleep();
                continue;
            }
            #[cfg(target_os = "linux")]
            if !self.draining {
                self.arm_wakeup_poll();
            }

            self.metrics.parks += 1;
            let park_started = Instant::now();
            let n_completions = self.io_state.io_backend.park(self.park_timeout);
            let park_elapsed_us = park_started.elapsed().as_micros() as u64;
            let (park_flushes, park_flush_total_us, max_park_flush_us) =
                self.io_state.io_backend.take_park_flush_stats();
            #[cfg(target_os = "linux")]
            self.sleep_gate.end_sleep();
            self.metrics.park_total_us += park_elapsed_us;
            self.metrics.max_park_us = self.metrics.max_park_us.max(park_elapsed_us);
            self.metrics.park_flushes += park_flushes;
            self.metrics.park_flush_total_us += park_flush_total_us;
            self.metrics.max_park_flush_us = self.metrics.max_park_flush_us.max(max_park_flush_us);
            if n_completions == 0 {
                self.metrics.park_timeouts += 1;
            } else {
                self.metrics.park_completions += n_completions as u64;
            }

            if n_completions > 0 {
                let _ = self.process_io_completions(true);
            }
            if self.tick_tasks() {
                self.metrics.flushes += 1;
                let flush_started = Instant::now();
                self.io_state.io_backend.flush();
                let flush_elapsed_us = flush_started.elapsed().as_micros() as u64;
                self.metrics.flush_total_us += flush_elapsed_us;
                self.metrics.max_flush_us = self.metrics.max_flush_us.max(flush_elapsed_us);
            }

            #[cfg(target_os = "linux")]
            if self.draining {
                self.retire_wakeup_poll();
            }

            if self.draining
                && self.local_task_count == 0
                && self.ready_queue.is_empty()
                && self.message_inbox.is_empty()
                && self.io_state.io_backend.pending_operation_count() == 0
            {
                break;
            }
        }
        tracing::info!("CPU core {} shutting down", self.id);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn new_test(id: usize) -> Self {
        Self::new_test_with_backend(id, Box::new(crate::io::NoopIoProvider))
    }

    #[cfg(test)]
    pub(crate) fn new_test_with_backend(
        id: usize,
        io_backend: Box<dyn IoProvider<Completion = IoCompletion>>,
    ) -> Self {
        Self::new_with_backend(id, io_backend, Duration::from_millis(10))
    }

    /// Deterministic-simulator constructor (`crate::sim`).
    ///
    /// Assembles the same single-shard control state as the unit-test
    /// constructor, with an explicit park timeout, a live bounded owner
    /// mailbox (so cross-shard `CoreMessage`s and owner-affine timer cancels
    /// reach the shard's message turn), and a [`CoreHandle`] for posting to
    /// that mailbox. The simulator drives turns through
    /// [`Self::run_one_turn`] on its own thread; several simulated shards can
    /// coexist there, one `CpuCore` value each. This is not a production
    /// startup path (MUST #2: it creates no runtime, only the shard harness the
    /// simulator owns).
    pub(crate) fn new_for_sim_cluster(
        id: usize,
        io_backend: Box<dyn IoProvider<Completion = IoCompletion>>,
        park_timeout: Duration,
    ) -> (Self, CoreHandle) {
        let (ready_sender, _ready_receiver) = std::sync::mpsc::channel();
        let (mailbox, message_inbox) = OwnerMailbox::new();
        let shutdown = Arc::new(AtomicBool::new(false));
        let force_shutdown = Arc::new(AtomicBool::new(false));
        let ready_hint = Arc::new(CachePadded::new(AtomicUsize::new(0)));
        let metrics_slot = Arc::new(CachePadded::new(CoreMetricsSlot::default()));
        let termination_report = Arc::new(std::sync::OnceLock::new());
        let wakeup = Arc::new(CoreWakeup::new_for_sim());
        let timer_cancel_outbox = build_timer_cancel_outbox(mailbox.clone(), &wakeup);
        let handle = CoreHandle {
            mailbox: mailbox.clone(),
            wakeup: wakeup.clone(),
            thread: thread::current(),
        };

        #[cfg(target_os = "linux")]
        let core = Self::new(
            id,
            0,
            1,
            io_backend,
            shutdown,
            force_shutdown,
            ready_hint,
            metrics_slot,
            wakeup.gate(),
            message_inbox,
            mailbox,
            ready_sender,
            timer_cancel_outbox,
            park_timeout,
            termination_report,
            wakeup.raw_fd(),
        );

        #[cfg(not(target_os = "linux"))]
        let core = Self::new(
            id,
            1,
            io_backend,
            shutdown,
            force_shutdown,
            ready_hint,
            metrics_slot,
            message_inbox,
            mailbox,
            ready_sender,
            timer_cancel_outbox,
            park_timeout,
            termination_report,
        );
        (core, handle)
    }

    /// Earliest instant at which this shard's timer wheel has due work
    /// (deterministic multi-shard scheduler seam).
    pub(crate) fn sim_next_timer_deadline(&self) -> Option<Instant> {
        self.timer_wheel.next_deadline()
    }

    /// Test-core constructor helper: assembles a core with no live mailbox
    /// sender (unit-test semantics, unchanged from the pre-cluster harness).
    #[cfg(test)]
    fn new_with_backend(
        id: usize,
        io_backend: Box<dyn IoProvider<Completion = IoCompletion>>,
        park_timeout: Duration,
    ) -> Self {
        let (ready_sender, _ready_receiver) = std::sync::mpsc::channel();
        let (mailbox, message_inbox) = OwnerMailbox::new();
        let shutdown = Arc::new(AtomicBool::new(false));
        let force_shutdown = Arc::new(AtomicBool::new(false));
        let ready_hint = Arc::new(CachePadded::new(AtomicUsize::new(0)));
        let metrics_slot = Arc::new(CachePadded::new(CoreMetricsSlot::default()));
        let termination_report = Arc::new(std::sync::OnceLock::new());
        let timer_cancel_outbox: crate::cpu::TimerCancelOutbox = Arc::new(|_id| {});

        #[cfg(target_os = "linux")]
        return Self::new(
            id,
            0,
            1,
            io_backend,
            shutdown,
            force_shutdown,
            ready_hint,
            metrics_slot,
            Arc::new(WorkerSleepGate::new()),
            message_inbox,
            mailbox,
            ready_sender,
            timer_cancel_outbox,
            park_timeout,
            termination_report,
            -1,
        );

        #[cfg(not(target_os = "linux"))]
        return Self::new(
            id,
            1,
            io_backend,
            shutdown,
            force_shutdown,
            ready_hint,
            metrics_slot,
            message_inbox,
            mailbox,
            ready_sender,
            timer_cancel_outbox,
            park_timeout,
            termination_report,
        );
    }

    /// Insert a shard-local task directly into this core's task arena and
    /// ready queue (deterministic simulator only).
    ///
    /// The simulator mints the task id and owns the future, then drives the
    /// core turn by turn through [`Self::run_one_turn`]. Production spawn
    /// paths still reach tasks through `CoreMessage::StartTask` /
    /// `spawn_local`; this seam exists so the simulator can start `!Send`
    /// futures without a runtime or an inbox.
    pub(crate) fn sim_spawn_local(
        &mut self,
        task_id: crate::waker::TaskId,
        future: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>,
    ) {
        let mut task = crate::task::Task::from_pinned(task_id, future);
        task.ensure_waker_with_overflow_hint(self.ready_queue.clone(), self.overflow_hint.clone());
        task.schedule();
        assert!(
            self.task_queue.insert_external(task_id.key(), task),
            "sim task id slot collision"
        );
        self.local_task_count += 1;
        self.metrics.tasks_spawned += 1;
    }

    /// Between-turn quiescence snapshot for the deterministic simulator.
    ///
    /// The production snapshot is written once after the worker loop stops;
    /// the simulator calls the same builder between turns on the same
    /// (single) owner thread, so the owner-thread safety argument holds.
    pub(crate) fn sim_termination_snapshot(&self) -> CoreTerminationSnapshot {
        self.termination_snapshot()
    }

    /// Bind thread to CPU core (Linux-specific)
    #[cfg(target_os = "linux")]
    fn bind_to_cpu(&self) -> Result<()> {
        use libc::{cpu_set_t, sched_setaffinity, CPU_SET, CPU_ZERO};
        use std::mem;

        // SAFETY: The cpu_set_t is zero-initialized before CPU_SET, and
        // sched_setaffinity receives a pointer valid for the call duration.
        unsafe {
            let mut cpuset: cpu_set_t = mem::zeroed();
            CPU_ZERO(&mut cpuset);
            CPU_SET(self.affinity_cpu, &mut cpuset);

            let result = sched_setaffinity(0, mem::size_of::<cpu_set_t>(), &cpuset);
            if result != 0 {
                return Err(RuntimeError::TaskFailed(format!(
                    "Failed to bind CPU {} for shard {}: {}",
                    self.affinity_cpu, self.id, result
                )));
            } else {
                tracing::debug!(
                    "Shard {} bound to physical CPU {}",
                    self.id,
                    self.affinity_cpu
                );
            }
        }

        Ok(())
    }

    /// Fallback for non-Linux systems
    #[cfg(not(target_os = "linux"))]
    fn bind_to_cpu(&self) -> Result<()> {
        tracing::debug!("CPU binding not supported on this platform");
        Ok(())
    }

    /// Process messages from other cores
    fn process_messages(&mut self) -> bool {
        let mut processed = 0;
        self.metrics.max_message_inbox_len = self
            .metrics
            .max_message_inbox_len
            .max(self.message_inbox.len());
        let ready_len = self.ready_queue.len();
        let max_messages = if self.draining || ready_len == 0 {
            256
        } else if ready_len < 8 {
            32
        } else {
            16
        };

        // Process more messages when the shard is idle; back off when it is busy.
        while processed < max_messages {
            let message = match self.message_inbox.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            };
            let reserved_retirement =
                matches!(&message, CoreMessage::CancelIoToken { reserved: true, .. });
            match message {
                CoreMessage::StartTask { id, factory } => self.handle_start_task(id, factory),
                CoreMessage::Shutdown => {
                    self.shutdown.store(true, Ordering::Release);
                    self.draining = true;
                }
                CoreMessage::CancelIoToken { token, .. } => {
                    // SAFETY: the poster recorded this shard as `token`'s owner
                    // before sending, so the token names this core's own
                    // backend state and no other shard's.
                    unsafe { self.io_state.cancel_and_discard(token) };
                }
                CoreMessage::CancelTimer { id } => {
                    // The poster recorded this shard as the timer's origin
                    // before sending, so the id names this core's own wheel
                    // and no other shard's.
                    crate::cpu::cancel_timer_waker(id);
                }
                CoreMessage::OwnerRelease { release } => {
                    // We are the owner the poster recorded before sending, so
                    // the recipe's captured shard-local handles resolve here.
                    // Panic isolation matches the `StartTask` recipe path: a
                    // broken release must not take the shard down.
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(release))
                    {
                        crate::system::task_panic::note_task_panic();
                        tracing::error!(
                            core = self.id,
                            "owner-affine release panicked on the owning shard"
                        );
                        drop(payload);
                    }
                }
            }
            self.mailbox.finish_message(reserved_retirement);
            processed += 1;
        }

        self.metrics.messages_processed += processed as u64;
        if processed > 0 {
            self.metrics.message_batches += 1;
        }
        processed > 0
    }

    /// Start one task recipe delivered through the owner mailbox.
    fn handle_start_task(&mut self, id: TaskId, factory: TaskRecipe) {
        tracing::debug!(
            "Core {} got start recipe {:?}, {} ready",
            self.id,
            id,
            self.ready_queue.len()
        );
        // Construct ON this shard: the future may hold non-Send
        // shard-local state; it never crosses threads again. The
        // DetachedTaskFuture wrap gives this path the same
        // per-poll panic isolation as spawn_local/spawn_detached.
        let future = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(factory)) {
            Ok(future) => Box::pin(DetachedTaskFuture::new(future)),
            Err(payload) => {
                crate::system::task_panic::note_task_panic();
                tracing::error!(?id, core = self.id, "task recipe construction panicked");
                drop(payload);
                return;
            }
        };
        let Some(admitted) = self.task_queue.admit_external_key(id.key()) else {
            tracing::error!(
                "Core {} rejected task {:?}: no vacant task slot (admission is \
                 asynchronous since delivery became the start contract)",
                self.id,
                id
            );
            return;
        };
        let admitted_id = crate::waker::TaskId::from_key(admitted);
        let task = Task::from_pinned(admitted_id, future);
        if !self.task_queue.insert_admitted(admitted, task) {
            tracing::error!(
                "Core {} rejected task {:?}: slot not admissible",
                self.id,
                id
            );
            return;
        }
        if let Some(task) = self.task_queue.get_mut(admitted) {
            task.ensure_waker_with_overflow_hint(
                self.ready_queue.clone(),
                self.overflow_hint.clone(),
            );
            task.schedule();
        }
        self.metrics.max_ready_queue_len =
            self.metrics.max_ready_queue_len.max(self.ready_queue.len());
        self.local_task_count += 1;
        self.metrics.tasks_spawned += 1;
    }

    /// Execute local tasks — in-place poll, no remove/insert.
    fn execute_tasks(&mut self) -> bool {
        let mut executed = 0;
        let mut polled = 0;

        while polled < self.task_poll_budget {
            let owner_completion = self.owner_ready_queue.pop();
            let owner_ready = owner_completion.is_some();
            let task_id = owner_completion
                .as_ref()
                .map(|completion| completion.task_id)
                .or_else(|| self.ready_queue.pop());
            let Some(task_id) = task_id else {
                break;
            };
            if let Some(completion) = owner_completion {
                // SAFETY: `execute_tasks` runs on this core's own loop, so `io_state` has
                // no other accessor while the owner completion is installed.
                unsafe {
                    self.io_state
                        .set_owner_completion(completion.token, completion.result);
                }
            }
            // Count every scheduled record, including stale wakes, against
            // the turn budget. Otherwise a wake storm for cancelled tasks
            // could drain the queue without returning to I/O/messages/timers.
            polled += 1;
            let removed = {
                // In-place poll: borrow task mutably from task_queue.
                // Scope ensures the mutable borrow is released before remove().
                let Some(task) = self.task_queue.get_mut(task_id.key()) else {
                    if owner_ready {
                        // A completion can race cancellation/slot retirement;
                        // never retain its result for a later task poll.
                        // SAFETY: same exclusive shard access; the result must be dropped
                        // here rather than left behind for a task that no longer exists.
                        unsafe { self.io_state.clear_owner_completion() };
                    }
                    continue; // stale wake after cancellation
                };
                if task.id() != task_id {
                    if owner_ready {
                        // SAFETY: same exclusive shard access; the slot was reused by a
                        // different task, so this completion does not belong to it.
                        unsafe { self.io_state.clear_owner_completion() };
                    }
                    continue; // stale wake after slot reuse
                }

                set_current_task_id(Some(task_id));
                let poll_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if owner_ready {
                        task.poll_with_owner_waker()
                    } else {
                        task.poll_with_cached_waker()
                    }
                }));
                set_current_task_id(None);
                executed += 1;
                self.metrics.tasks_polled += 1;
                match poll_result {
                    Ok(Poll::Ready(())) => {
                        self.local_task_count = self.local_task_count.saturating_sub(1);
                        self.metrics.tasks_completed += 1;
                        true // remove from task_queue
                    }
                    Ok(Poll::Pending) => {
                        false // stays in task_queue
                    }
                    Err(payload) => {
                        crate::system::task_panic::note_task_panic();
                        self.local_task_count = self.local_task_count.saturating_sub(1);
                        self.metrics.tasks_completed += 1;
                        tracing::error!("Task {:?} panicked on core {}", task_id, self.id);
                        drop(payload);
                        true
                    }
                }
            };

            if removed {
                self.task_queue.remove(task_id.key());
            }
            if owner_ready {
                if removed {
                    // The task is gone; its future (and any IoFuture holding the
                    // token) was dropped with it, so the result has no owner.
                    // SAFETY: the completion was delivered to its task above, and this
                    // core's loop is the only accessor of `io_state`.
                    unsafe { self.io_state.clear_owner_completion() };
                } else if let Some(waker) = unsafe { self.io_state.park_owner_completion() } {
                    // The task's poll did not reach the future awaiting this token.
                    // The result now waits in the token's cpu slot; wake the waker
                    // that future registered (a wrapper such as FuturesUnordered
                    // must re-poll its inner future) and reschedule the task so
                    // the next poll picks the result up instead of losing it.
                    if let Some(waker) = waker {
                        waker.wake();
                    }
                    if let Some(task) = self.task_queue.get_mut(task_id.key()) {
                        task.schedule();
                    }
                }
            }
        }

        // Re-enqueue wakes that observed a full bounded ready queue. This
        // owner-side retry preserves one-shot wake delivery without an
        // unbounded overflow queue or cross-core mutable state.
        if self.overflow_hint.swap(false, Ordering::AcqRel) {
            for task in self.task_queue.iter().flatten() {
                executed += usize::from(task.retry_overflowed_wake());
            }
        }

        let spawned_local = self.drain_local_spawns();
        executed > 0 || spawned_local
    }

    fn drain_local_spawns(&mut self) -> bool {
        if LOCAL_SPAWN_COUNT.with(Cell::get) == 0 {
            return false;
        }

        LOCAL_SPAWN_QUEUE.with(|queue| {
            let mut queue = queue.borrow_mut();
            if queue.is_empty() {
                LOCAL_SPAWN_COUNT.with(|count| count.set(0));
                return false;
            }

            let mut deferred = Vec::new();
            let mut inserted = false;
            for (id, future) in queue.drain(..) {
                let Some(admitted) = self.task_queue.admit_external_key(id.key()) else {
                    deferred.push((id, future));
                    continue;
                };
                let admitted_id = crate::waker::TaskId::from_key(admitted);
                let wrapped: Pin<Box<dyn Future<Output = ()>>> = future;
                let mut task = Task::from_pinned(admitted_id, wrapped);
                task.ensure_waker_with_overflow_hint(
                    self.ready_queue.clone(),
                    self.overflow_hint.clone(),
                );
                task.schedule();
                assert!(self.task_queue.insert_admitted(admitted, task));
                self.local_task_count += 1;
                self.metrics.tasks_spawned += 1;
                inserted = true;
            }
            queue.extend(deferred);
            LOCAL_SPAWN_COUNT.with(|count| count.set(queue.len()));

            inserted
        })
    }

    /// Process I/O completions — tries inline poll when the waiting task is known.
    /// Completion-based: io_uring returns completed operations, this processes them.
    /// Returns `true` if any progress was made.
    fn process_io_completions(&mut self, after_park: bool) -> bool {
        // Fused path: CQE → slot + wake, no intermediate Vec.
        // SAFETY: UringBackend is thread-affine and we are on the owning thread.
        #[cfg(target_os = "linux")]
        let wakeup_token = self.wakeup_poll_token;
        // The mio backend has no parking poll of its own, so there is never a
        // wakeup completion to recognise.
        #[cfg(not(target_os = "linux"))]
        let wakeup_token: Option<IoToken> = None;

        // Empty or nearly-empty ready queues can afford a larger CQE drain batch.
        let drain_limit = crate::config::io_drain_limit().unwrap_or_else(|| {
            if after_park {
                256
            } else if self.ready_queue.len() < 8 {
                128
            } else {
                61
            }
        });
        let drain_started = Instant::now();
        // Only io_uring has a fused CQE path. The mio backend (epoll on Linux,
        // kqueue elsewhere) publishes completions through its own portable queue,
        // so those are routed through the same owner-task protocol below before
        // the ready queue is polled; otherwise readiness completions stay
        // invisible to shard-local futures. Selecting on the backend rather than
        // the OS matters on Linux, where the mio backend is a supported choice.
        #[cfg(io_backend = "io_uring")]
        // SAFETY: this is the owning runtime thread for `io_state`, and nothing else
        // drains CQEs concurrently — the contract `drain_completions_fused` states.
        let (count, saw_wakeup_poll, wakeups) = unsafe {
            self.io_state
                .io_backend
                .drain_completions_fused(wakeup_token, drain_limit)
        };
        #[cfg(not(io_backend = "io_uring"))]
        let (count, saw_wakeup_poll, wakeups) = {
            let mut completions = Vec::with_capacity(drain_limit);
            let drained = self
                .io_state
                .io_backend
                .drain_completions_into(&mut completions);
            if drained.is_pending() {
                (0, false, 0)
            } else {
                let count = completions.len();
                let mut wakeups = 0usize;
                let mut saw_wakeup_poll = false;
                for (token, result) in completions {
                    if Some(token) == wakeup_token {
                        // The shard's own parking poll. Its completion is what woke
                        // this event loop; the armed bookkeeping is retired by
                        // `clear_wakeup_poll` once the drain returns. It belongs to
                        // no caller, so it is reported and not delivered.
                        saw_wakeup_poll = true;
                        continue;
                    }
                    // SAFETY: this CQE is terminal for `token`, and the drain above ran on
                    // this shard — `take_discarded`'s two preconditions.
                    if unsafe { self.io_state.take_discarded(token) } {
                        continue;
                    }
                    // SAFETY: `token` came from this shard's own drain, so it names one of
                    // its live slots, and we are on the owning core.
                    if let Some(task_id) = unsafe { self.io_state.take_pending_task(token) } {
                        // SAFETY: the task is waiting on this token on this shard, which is
                        // the exclusive access `push_owner_completion` requires.
                        unsafe { self.io_state.push_owner_completion(task_id, token, result) };
                        // The token's waker stays in its slot: if the owner poll
                        // does not consume this completion, the parked result
                        // needs that waker to re-arm the awaiting future.
                    } else if let Some(waker) =
                        // SAFETY: `token` is live on this shard and has no pending task, so
                        // the result is stored in its slot for a later poll.
                        unsafe {
                            self.io_state.insert_completed_and_take_waker(token, result)
                        }
                    {
                        wakeups += 1;
                        waker.wake();
                    }
                }
                (count, saw_wakeup_poll, wakeups)
            }
        };

        #[cfg(target_os = "linux")]
        if self.wakeup_poll_armed && saw_wakeup_poll {
            self.clear_wakeup_poll();
        }

        let drain_elapsed_ns = drain_started.elapsed().as_nanos() as u64;
        self.metrics.io_completion_total_ns += drain_elapsed_ns;
        // SAFETY: this core's loop is the only accessor of `io_state`, and
        // `owner_ready_queue` is already borrowed mutably through `&mut self`.
        unsafe {
            self.io_state
                .swap_owner_completions(&mut self.owner_ready_queue)
        };
        self.metrics.max_io_completion_batch_ns = self
            .metrics
            .max_io_completion_batch_ns
            .max(drain_elapsed_ns);
        self.metrics.max_io_completion_batch_len =
            self.metrics.max_io_completion_batch_len.max(count);

        if count > 0 || saw_wakeup_poll {
            self.metrics.io_completion_batches += 1;
            self.metrics.io_completions += count as u64;
            self.metrics.waker_wakeups += wakeups as u64;
            true
        } else {
            false
        }
    }

    /// Process timer events
    fn process_timers(&mut self, now: Instant, ready: &mut Vec<std::task::Waker>) -> bool {
        if !self.timer_wheel.has_pending() {
            return false;
        }

        ready.clear();
        self.timer_wheel.expire(now, ready);
        if ready.is_empty() {
            return false;
        }

        self.metrics.timer_expirations += ready.len() as u64;

        for waker in ready.drain(..) {
            waker.wake();
        }
        true
    }
}

/// Runtime state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum RuntimeState {
    Initializing = 0,
    Running = 1,
    ShuttingDown = 2,
    Terminated = 3,
}

/// What a shutdown that was given a graceful window actually achieved.
///
/// Returned by [`MultiCoreRuntime::begin_shutdown_with_timeout`]. It exists
/// because the plain `Result<()>` of
/// [`MultiCoreRuntime::shutdown_with_timeout`] cannot distinguish "the workers
/// exited" from "the window expired and I stopped waiting" — the ambiguity that
/// made a clean restart look like a leaked worker (findings UX-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOutcome {
    /// Every worker had already exited when the graceful window was evaluated.
    ///
    /// The workers' own thread teardown still needs
    /// [`MultiCoreRuntime::join`] to be collected, exactly as before.
    AllWorkersExited,
    /// The graceful window expired with workers still running: the force flag was
    /// set, every worker was woken, and this call returned **without** waiting for
    /// them to exit. `join`/`join_with_timeout` is where the caller learns whether
    /// they did.
    Escalated,
}

/// Control-plane shutdown lifecycle. Workers never mutate this value; the
/// coordinator publishes each phase before handing ownership to the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ShutdownPhase {
    Running = 0,
    Quiescing = 1,
    Cancelling = 2,
    DrainingIo = 3,
    Joined = 4,
    Failed = 5,
}

/// Multi-core runtime coordinator - minimal shared state
pub struct MultiCoreRuntime {
    /// Number of CPU cores
    num_cores: usize,
    runtime_generation: u16,
    /// Bounded owner mailboxes for each core
    core_mailboxes: Vec<Arc<OwnerMailbox>>,
    /// Per-core shutdown flags, written directly by the control plane so
    /// shutdown is not delayed behind ordinary data-plane messages.
    core_shutdowns: Vec<Arc<AtomicBool>>,
    /// Worker-owned completion acknowledgement; unlike `core_shutdowns`, this
    /// is written only after the event loop has drained or escalated.
    core_exited: Vec<Arc<AtomicBool>>,
    /// Per-core escalation flags; only workers mutate local task/driver state.
    force_shutdowns: Vec<Arc<AtomicBool>>,
    /// Per-shard control-plane wake transport, shared with shutdown and spawn
    /// paths. See [`CoreWakeup`].
    core_wakeups: Vec<Arc<CoreWakeup>>,
    /// Thread join handles. This lock is control-plane only: worker hot paths
    /// never access it, while it lets the global OnceLock owner join safely.
    join_handles: parking_lot::Mutex<Vec<thread::JoinHandle<Result<()>>>>,
    /// Control-plane handles used to wake parked workers after task admission.
    core_threads: Vec<thread::Thread>,
    /// Per-core task sequence counters.
    task_counters: Vec<AtomicU64>,
    /// Per-core ready-queue depth, written only by the owning worker and read
    /// lock-free by the submission side. Read strictly as a balance hint.
    core_ready_hints: Vec<Arc<CachePadded<AtomicUsize>>>,
    /// One single-writer metrics publication slot per worker. The owning
    /// worker publishes at its event-loop boundary, rate-limited to the
    /// minimum publication interval; scrapes read these directly on the
    /// scraping thread. See [`CoreMetricsSlot`].
    core_metrics_slots: Vec<Arc<CachePadded<CoreMetricsSlot>>>,
    /// One owner-published termination report per worker.
    termination_reports: Vec<Arc<std::sync::OnceLock<CoreTerminationSnapshot>>>,
    /// Control-plane wake for "every worker exited"; see [`ExitWaiter`].
    exit_waiter: Arc<ExitWaiter>,
    /// Runtime state
    state: AtomicU8,
    shutdown_phase: AtomicU8,
    /// Admission counter/close bit. Spawn owns one count until its bounded
    /// owner-shard send completes, so shutdown cannot cut across an in-flight
    /// admission.
    admission: Arc<AtomicUsize>,
    /// Startup-resolved metrics interval.  The runtime itself runs no timer on
    /// it any more — publication is worker-side push at the loop boundary and
    /// scrapes read the slots directly; embedders use it as the default
    /// cadence for their own scrape or log loops.  Worker-side slot
    /// publication has its own, independent rate limit
    /// (`MINISS_METRICS_PUBLISH_MIN_MS`, see
    /// [`crate::config::metrics_publish_min_interval`]).
    metrics_interval: Duration,
    /// Next core for round-robin task distribution
    next_core: AtomicUsize,
}

impl std::fmt::Debug for MultiCoreRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.load(Ordering::Acquire);
        f.debug_struct("MultiCoreRuntime")
            .field("num_cores", &self.num_cores)
            .field("state", &state)
            .finish()
    }
}

/// Generation component of a task key derived from a core's monotonic spawn
/// sequence (the high 16 bits above the slot index).
///
/// A slot's generation must strictly increase on every reuse:
/// `TaskArena::can_insert_external` (src/waker.rs) admits an external key only
/// when its generation is greater than the stored one, and a slot whose
/// generation reaches `u16::MAX` is permanently retired instead of wrapping.
/// The legacy formula cycled modulo `u16::MAX`, so once a core passed
/// 65,535 cycles (`sequence >= 65,535 * 65,536`, about 4.3e9 spawns) it
/// reproduced generations the arena must reject: every such key would be
/// declined forever, turning cross-shard spawns into errors and local spawns
/// into silent deferral. Fail closed at exactly that boundary instead,
/// mirroring the arena's own retire-on-exhaustion behaviour.
#[inline]
fn task_id_generation(sequence: u64) -> Option<u16> {
    let cycle = sequence >> 16;
    if cycle >= u16::MAX as u64 {
        return None;
    }
    // The modulo is an identity on this guarded domain; it is kept to mirror
    // the legacy formula.
    Some(((cycle % u16::MAX as u64) + 1) as u16)
}

impl MultiCoreRuntime {
    #[cfg(target_os = "linux")]
    fn startup_cpu_plan(requested: Option<usize>) -> Result<Vec<usize>> {
        use libc::{cpu_set_t, sched_getaffinity, CPU_ISSET, CPU_SETSIZE, CPU_ZERO};
        use std::collections::HashSet;
        use std::mem;

        // SAFETY: the set is zeroed and libc writes only within its fixed ABI
        // size. This runs once on the control thread before workers start.
        let allowed = unsafe {
            let mut set: cpu_set_t = mem::zeroed();
            CPU_ZERO(&mut set);
            if sched_getaffinity(0, mem::size_of::<cpu_set_t>(), &mut set) != 0 {
                return Err(RuntimeError::TaskFailed(format!(
                    "failed to enumerate allowed CPUs: {}",
                    std::io::Error::last_os_error()
                )));
            }
            (0..CPU_SETSIZE as usize)
                .filter(|&cpu| CPU_ISSET(cpu, &set))
                .collect::<Vec<_>>()
        };

        let mut physical = Vec::with_capacity(allowed.len());
        let mut seen = HashSet::new();
        for cpu in allowed {
            let base = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
            let package = std::fs::read_to_string(format!("{base}/physical_package_id"));
            let core = std::fs::read_to_string(format!("{base}/core_id"));
            let key = match (package, core) {
                (Ok(package), Ok(core)) => format!("{}:{}", package.trim(), core.trim()),
                _ => format!("cpu:{cpu}"),
            };
            if seen.insert(key) {
                physical.push(cpu);
            }
        }
        let requested = requested.unwrap_or(physical.len());
        if requested == 0 || requested > physical.len() {
            return Err(RuntimeError::TaskFailed(format!(
                "requested {requested} physical CPUs, but only {} are available in the cpuset",
                physical.len()
            )));
        }
        physical.truncate(requested);
        Ok(physical)
    }

    #[cfg(not(target_os = "linux"))]
    fn startup_cpu_plan(requested: Option<usize>) -> Result<Vec<usize>> {
        let available = num_cpus::get_physical();
        let requested = requested.unwrap_or(available);
        if requested == 0 || requested > available {
            return Err(RuntimeError::TaskFailed(format!(
                "requested {requested} physical CPUs, but only {available} are available"
            )));
        }
        Ok((0..requested).collect())
    }

    fn begin_admission(&self) -> Result<AdmissionGuard> {
        begin_admission_on(&self.admission)
    }

    fn close_admission_and_wait(&self) {
        self.admission.fetch_or(ADMISSION_CLOSED, Ordering::AcqRel);
        while self.admission.load(Ordering::Acquire) & ADMISSION_COUNT_MASK != 0 {
            thread::yield_now();
        }
    }

    /// Create new multi-core runtime with specified number of CPU cores
    pub fn with_cpus(num_cores: usize) -> Result<Arc<Self>> {
        Self::new(Some(num_cores))
    }

    /// Create new multi-core runtime with optimal number of CPU cores
    pub fn new_optimal() -> Result<Arc<Self>> {
        Self::new(None)
    }

    /// Create new multi-core runtime
    pub fn new(num_cores: Option<usize>) -> Result<Arc<Self>> {
        let cpu_plan = Self::startup_cpu_plan(num_cores)?;
        let num_cores = cpu_plan.len();
        let runtime_generation = next_runtime_generation();

        if num_cores == 0 {
            return Err(RuntimeError::TaskFailed(
                "Cannot create runtime with 0 CPUs".to_string(),
            ));
        }

        tracing::info!("Creating thread-per-core runtime with {} cores", num_cores);

        let mut core_mailboxes = Vec::with_capacity(num_cores);
        let mut core_shutdowns = Vec::with_capacity(num_cores);
        let mut core_exited = Vec::with_capacity(num_cores);
        let mut force_shutdowns = Vec::with_capacity(num_cores);
        let mut core_wakeups = Vec::with_capacity(num_cores);
        let mut join_handles = Vec::with_capacity(num_cores);
        let mut core_threads = Vec::with_capacity(num_cores);
        let mut ready_receivers = Vec::with_capacity(num_cores);
        let mut task_counters = Vec::with_capacity(num_cores);
        let mut core_ready_hints = Vec::with_capacity(num_cores);
        let mut termination_reports = Vec::with_capacity(num_cores);
        let mut core_metrics_slots = Vec::with_capacity(num_cores);
        // Closes over the spawn paths only; metrics publication is worker-owned
        // and needs no admission ticket.
        let admission = Arc::new(AtomicUsize::new(0));
        // Wakes `wait_for_shutdown` when the last worker exits.
        let exit_waiter = Arc::new(ExitWaiter::default());
        let exit_waiter_for_core = exit_waiter.clone();

        // Create cores and start threads
        for (core_id, affinity_cpu) in cpu_plan.iter().copied().enumerate() {
            #[cfg(not(target_os = "linux"))]
            let _ = affinity_cpu;
            let core_shutdown = Arc::new(AtomicBool::new(false));
            let core_exited_flag = Arc::new(AtomicBool::new(false));
            let force_shutdown = Arc::new(AtomicBool::new(false));
            let ready_hint = Arc::new(CachePadded::new(AtomicUsize::new(0)));
            let metrics_slot = Arc::new(CachePadded::new(CoreMetricsSlot::default()));
            let termination_report = Arc::new(std::sync::OnceLock::new());
            let wakeup = Arc::new(CoreWakeup::new()?);
            let (mailbox, receiver) = OwnerMailbox::new();
            let (ready_sender, ready_receiver) = std::sync::mpsc::channel();
            core_mailboxes.push(mailbox.clone());
            core_shutdowns.push(core_shutdown.clone());
            core_exited.push(core_exited_flag.clone());
            force_shutdowns.push(force_shutdown.clone());
            core_ready_hints.push(ready_hint.clone());
            termination_reports.push(termination_report.clone());
            core_metrics_slots.push(metrics_slot.clone());
            core_wakeups.push(wakeup.clone());
            ready_receivers.push((core_id, ready_receiver));
            task_counters.push(AtomicU64::new(1));

            let exit_waiter_for_core = exit_waiter_for_core.clone();
            // Spawn thread for this core
            let handle = thread::Builder::new()
                .name(format!("miniss-core-{core_id}"))
                .spawn(move || {
                    // Publish this worker's exit however it leaves, so the
                    // bounded waits in `join`/`Drop` observe it and
                    // `wait_for_shutdown` wakes.
                    let _exit = CoreExitGuard {
                        exited: core_exited_flag.clone(),
                        waiter: exit_waiter_for_core.clone(),
                    };
                    install_core_handle(CoreHandle {
                        mailbox: mailbox.clone(),
                        wakeup: wakeup.clone(),
                        thread: thread::current(),
                    });
                    // io_uring instances are thread-affine; create the backend inside
                    // the worker thread that will submit and poll its operations.
                    let io_backend = match MultiCoreRuntime::create_io_backend(core_id) {
                        Ok(io_backend) => io_backend,
                        Err(err) => {
                            let _ = ready_sender.send(Err(format!("{err:?}")));
                            return Err(err);
                        }
                    };
                    #[cfg(not(target_os = "linux"))]
                    if let Some(interrupt) = io_backend.interrupt_waker() {
                        wakeup.set_interrupt(interrupt);
                    }
                    #[cfg(target_os = "linux")]
                    let mut core = {
                        let sleep_gate = wakeup.gate();
                        let timer_cancel_outbox =
                            build_timer_cancel_outbox(mailbox.clone(), &wakeup);
                        CpuCore::new(
                            core_id,
                            affinity_cpu,
                            runtime_generation,
                            io_backend,
                            core_shutdown.clone(),
                            force_shutdown.clone(),
                            ready_hint.clone(),
                            metrics_slot.clone(),
                            sleep_gate,
                            receiver,
                            mailbox,
                            ready_sender,
                            timer_cancel_outbox,
                            crate::config::park_timeout(),
                            termination_report.clone(),
                            wakeup.raw_fd(),
                        )
                    };
                    #[cfg(not(target_os = "linux"))]
                    let mut core = CpuCore::new(
                        core_id,
                        runtime_generation,
                        io_backend,
                        core_shutdown.clone(),
                        force_shutdown.clone(),
                        ready_hint.clone(),
                        metrics_slot.clone(),
                        receiver,
                        mailbox.clone(),
                        ready_sender,
                        build_timer_cancel_outbox(mailbox, &wakeup),
                        crate::config::park_timeout(),
                        termination_report.clone(),
                    );
                    let result = core.run();
                    // Final metrics publication — always executed, never
                    // rate-limited (`publish_metrics`, not
                    // `publish_metrics_if_due`): park accounting and the last
                    // drain rounds mutate counters after the final
                    // loop-boundary publish, so quiesced slots must be
                    // refreshed once more before the worker goes away and
                    // they freeze.
                    core.publish_metrics();
                    core.publish_termination_snapshot();
                    // Set shutdown flag when core exits
                    // Publish worker teardown before the coordinator observes
                    // the shutdown flag and returns from its deadline wait.
                    core_shutdown.store(true, Ordering::Release);
                    // `_exit` publishes `core_exited` as this closure returns,
                    // which is after the snapshot above.
                    result
                })
                .map_err(|e| {
                    RuntimeError::TaskFailed(format!("Failed to spawn core thread: {e}"))
                })?;

            core_threads.push(handle.thread().clone());
            join_handles.push(handle);
        }

        for (core_id, ready_receiver) in ready_receivers {
            match ready_receiver.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    for mailbox in &core_mailboxes {
                        mailbox.send_blocking(CoreMessage::Shutdown);
                    }
                    for handle in join_handles {
                        let _ = handle.join();
                    }
                    return Err(RuntimeError::TaskFailed(format!(
                        "Core {core_id} worker failed to start: {err}"
                    )));
                }
                Err(err) => {
                    for mailbox in &core_mailboxes {
                        mailbox.send_blocking(CoreMessage::Shutdown);
                    }
                    for handle in join_handles {
                        let _ = handle.join();
                    }
                    return Err(RuntimeError::TaskFailed(format!(
                        "Core {core_id} worker did not report startup: {err}"
                    )));
                }
            }
        }

        // Control-plane metrics.  Workers push their shard-local counters into
        // single-writer slots at the event-loop boundary (see
        // `CoreMetricsSlot`); scrapes read those slots directly on the
        // calling thread.  No aggregator thread, no `CollectMetrics` message,
        // no reply channel, and no control-plane work on any clock: at steady
        // state this runtime spawns exactly one thread per shard and nothing
        // else.  The interval is still resolved at startup for embedders that
        // run their own scrape/log cadence (the startup path resolves it once,
        // so nothing is read from the environment after AGENTS.md MUST #2's
        // startup pass).
        let metrics_interval = crate::config::metrics_interval();

        let runtime = Arc::new(Self {
            num_cores,
            runtime_generation,
            core_mailboxes,
            core_shutdowns,
            core_exited,
            force_shutdowns,
            core_wakeups,
            join_handles: parking_lot::Mutex::new(join_handles),
            core_threads,
            task_counters,
            core_ready_hints,
            termination_reports,
            core_metrics_slots,
            exit_waiter,
            state: AtomicU8::new(RuntimeState::Initializing as u8),
            shutdown_phase: AtomicU8::new(ShutdownPhase::Running as u8),
            admission,
            metrics_interval,
            next_core: AtomicUsize::new(0),
        });

        // Set state to running after successful initialization
        runtime
            .state
            .store(RuntimeState::Running as u8, Ordering::Release);

        Ok(runtime)
    }

    /// The runtime-handle entry of the same single shard-wake concept as
    /// [`CoreHandle::wake`]: thread unpark + gated io-wait transport.
    #[inline]
    fn notify_core(&self, core_id: usize) {
        self.core_threads[core_id].unpark();
        self.core_wakeups[core_id].notify();
    }

    /// Create IO backend for a specific core
    fn create_io_backend(core_id: usize) -> Result<Box<dyn IoProvider<Completion = IoCompletion>>> {
        #[cfg(all(target_os = "linux", io_backend = "io_uring"))]
        {
            match crate::io::uring::UringBackend::new(crate::config::uring_entries()) {
                Ok(uring) => {
                    tracing::debug!("Core {} using io_uring backend", core_id);
                    return Ok(Box::new(uring));
                }
                Err(e) => {
                    tracing::warn!(
                        "Core {} failed to create io_uring: {}, falling back",
                        core_id,
                        e
                    );
                }
            }
        }

        #[cfg(target_os = "macos")]
        {
            // macOS reuses the mio readiness backend; mio maps to kqueue there.
            match crate::io::mio_poll::MioBackend::new() {
                Ok(mio) => {
                    tracing::debug!("Core {} using mio (kqueue) backend", core_id);
                    return Ok(Box::new(mio));
                }
                Err(e) => {
                    tracing::warn!("Core {} failed to create mio (kqueue): {}", core_id, e);
                }
            }
        }

        #[cfg(all(target_os = "linux", io_backend = "epoll"))]
        {
            match crate::io::mio_poll::MioBackend::new() {
                Ok(mio) => {
                    tracing::debug!("Core {} using mio (epoll) backend", core_id);
                    return Ok(Box::new(mio));
                }
                Err(e) => {
                    tracing::warn!("Core {} failed to create mio (epoll): {}", core_id, e);
                }
            }
        }

        // All IO backends failed - this is a critical error
        tracing::error!("Core {}: All IO backends failed to initialize", core_id);
        Err(RuntimeError::IoFailed(std::io::Error::other(
            "No suitable IO backend available",
        )))
    }

    /// Enqueue a cross-thread task **recipe** without synchronously waiting
    /// for the owner shard to acknowledge admission.
    ///
    /// This is the adapter seam for foreign runtimes whose spawn contract
    /// hands us an already-built future (Quinn, hyper): the future is wrapped
    /// in a construction recipe and delivered to the owner shard, where it is
    /// built-and-polled. New startup code should prefer
    /// [`MultiCoreRuntime::start_on`] (ship a factory, not a future).
    pub fn spawn_detached<F>(&self, future: F) -> Result<TaskId>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let _admission = self.begin_admission()?;
        let start_core = self.select_spawn_core();
        // Send-future -> recipe: the closure captures the future and boxes it
        // into the shard-local shape (auto-trait erasure is a valid coercion).
        let mut recipe: TaskRecipe = Box::new(move || {
            Box::pin(DetachedTaskFuture::new(future)) as Pin<Box<dyn Future<Output = ()>>>
        });
        let mut disconnected = 0usize;
        for offset in 0..self.num_cores {
            let core_id = (start_core + offset) % self.num_cores;
            // If we are currently running on this worker core, dispatch locally to avoid cross-thread channel & wait
            if current_core_id() == Some(core_id) {
                let task_id = self.next_task_id_for_core(core_id)?;
                let future = (recipe)();
                if push_local_spawn(task_id, future) {
                    return Ok(task_id);
                } else {
                    return Err(RuntimeError::TaskFailed(format!(
                        "Core {core_id} local task admission queue capacity exhausted"
                    )));
                }
            }
            let task_id = self.next_task_id_for_core(core_id)?;
            let message = CoreMessage::StartTask {
                id: task_id,
                factory: recipe,
            };
            match self.core_mailboxes[core_id].try_post(message) {
                Ok(()) => {
                    self.notify_core(core_id);
                    return Ok(task_id);
                }
                Err(TrySendError::Full(CoreMessage::StartTask {
                    factory: returned_recipe,
                    ..
                })) => recipe = returned_recipe,
                Err(TrySendError::Disconnected(CoreMessage::StartTask {
                    factory: returned_recipe,
                    ..
                })) => {
                    recipe = returned_recipe;
                    disconnected += 1;
                }
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => unreachable!(),
            }
        }
        if disconnected == self.num_cores {
            Err(RuntimeError::TaskFailed(
                "all worker cores are disconnected".into(),
            ))
        } else {
            Err(RuntimeError::TaskFailed(
                "all worker inboxes are full".into(),
            ))
        }
    }

    /// Start a task on a specific core by shipping its **construction recipe**.
    ///
    /// The factory crosses threads (`Send`); the future it builds does not —
    /// it is constructed and polled on the owning shard, so it may hold
    /// non-`Send` shard-local state. This is the startup-topology API: gRPC
    /// per-core accept loops, example servers, and one-shot control-plane
    /// tasks all start here. On-core callers get local dispatch (the recipe
    /// runs immediately into the local spawn queue).
    ///
    /// Delivery is the whole contract: a successful `try_send` returns the
    /// task id; `Full`/`Disconnected` are definitive errors. Admission happens
    /// asynchronously on the owner.
    pub fn start_on<F, Fut>(&self, core_id: usize, factory: F) -> Result<TaskId>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let _admission = self.begin_admission()?;
        let state = self.state.load(Ordering::Acquire);
        if state != RuntimeState::Running as u8 {
            return Err(RuntimeError::TaskFailed(
                "Runtime is not running".to_string(),
            ));
        }
        if core_id >= self.num_cores {
            return Err(RuntimeError::TaskFailed(format!(
                "Invalid core ID: {core_id}"
            )));
        }

        // On the owning core: build now, push to the local spawn queue.
        if current_core_id() == Some(core_id) {
            let task_id = self.next_task_id_for_core(core_id)?;
            let future = factory();
            if !push_local_spawn(task_id, Box::pin(DetachedTaskFuture::new(future))) {
                return Err(RuntimeError::TaskFailed(format!(
                    "Core {core_id} local task admission queue capacity exhausted"
                )));
            }
            return Ok(task_id);
        }

        let task_id = self.next_task_id_for_core(core_id)?;
        let message = CoreMessage::StartTask {
            id: task_id,
            factory: Box::new(move || Box::pin(factory())),
        };
        match self.core_mailboxes[core_id].try_post(message) {
            Ok(()) => {
                self.notify_core(core_id);
                Ok(task_id)
            }
            Err(TrySendError::Full(_)) => Err(RuntimeError::TaskFailed(format!(
                "Core {core_id} message queue is full"
            ))),
            Err(TrySendError::Disconnected(_)) => Err(RuntimeError::TaskFailed(format!(
                "Core {core_id} worker is not running"
            ))),
        }
    }

    /// Spawn a task on the worker core currently executing this code.
    ///
    /// This is the preferred API for connection handlers and child tasks that
    /// should keep shard affinity. It requires being called from a miniss
    /// worker thread; outside the runtime use [`MultiCoreRuntime::start_on`]
    /// (startup topology) or [`MultiCoreRuntime::spawn_detached`] (adapter
    /// seam for an already-built `Send` future).
    pub fn spawn_local<F>(&self, future: F) -> Result<TaskId>
    where
        F: Future<Output = ()> + 'static,
    {
        let _admission = self.begin_admission()?;
        let state = self.state.load(Ordering::Acquire);
        if state != RuntimeState::Running as u8 {
            return Err(RuntimeError::TaskFailed(
                "Runtime is not running".to_string(),
            ));
        }

        let core_id = current_core_id().ok_or_else(|| {
            RuntimeError::TaskFailed("spawn_local called outside a worker core".to_string())
        })?;
        let task_id = self.next_task_id_for_core(core_id)?;
        if !push_local_spawn(task_id, Box::pin(DetachedTaskFuture::new(future))) {
            return Err(RuntimeError::TaskFailed(
                "local task admission queue capacity exhausted".to_string(),
            ));
        }
        Ok(task_id)
    }

    #[inline]
    fn next_task_id_for_core(&self, core_id: usize) -> Result<TaskId> {
        // The sequence is consumed unconditionally before the check, exactly
        // as before: the fetched value is the checked value, so there is no
        // check/consume race, and consumption stays monotonic. A failed spawn
        // burns one sequence, which is harmless below the exhaustion boundary
        // (no key is minted) and irrelevant at it (every later spawn fails
        // too).
        let sequence = self.task_counters[core_id].fetch_add(1, Ordering::Relaxed);
        let generation = task_id_generation(sequence).ok_or_else(|| {
            RuntimeError::TaskFailed(format!(
                "task id generation space exhausted for core {core_id}"
            ))
        })?;
        let slot = sequence as u16;
        // Zero is reserved as invalid; the helper above yields 1..=u16::MAX.
        Ok(TaskId::from_key(crate::waker::TaskKey::new(
            self.runtime_generation,
            core_id as u16,
            slot,
            generation,
        )))
    }

    /// Scan shards from `start` and return the one with the lowest `score`.
    ///
    /// Pure so the selection rule is testable without a runtime. `start` is the
    /// round-robin cursor and doubles as the tie-breaker, so equal scores
    /// rotate instead of collapsing onto one shard. A score of zero is the best
    /// possible value, so the scan stops as soon as one is found. The cursor is
    /// normalised first, which makes a single-shard runtime return shard 0 for
    /// any cursor rather than trusting the caller to have reduced it.
    #[inline]
    fn least_loaded_core(start: usize, num_cores: usize, score: impl Fn(usize) -> usize) -> usize {
        let start = if num_cores == 0 { 0 } else { start % num_cores };
        let mut best_core = start;
        let mut best_score = score(start);

        for offset in 1..num_cores {
            let core_id = (start + offset) % num_cores;
            let candidate = score(core_id);
            if candidate < best_score {
                best_core = core_id;
                best_score = candidate;
                if candidate == 0 {
                    break;
                }
            }
        }

        best_core
    }

    /// Pick the least-loaded core as the starting point for cross-core spawn.
    ///
    /// This is a control-plane decision on the submission side and is only a
    /// hint: the sole consumer (`spawn_detached`, the adapter seam) keeps
    /// scanning the remaining shards if the chosen one rejects the message,
    /// while [`MultiCoreRuntime::start_on`] pins an explicit core and never
    /// consults this hint. Inbox depth
    #[inline]
    fn select_spawn_core(&self) -> usize {
        if self.num_cores == 1 {
            return 0;
        }
        let start = self.next_core.fetch_add(1, Ordering::Relaxed) % self.num_cores;
        Self::least_loaded_core(start, self.num_cores, |core_id| {
            self.core_load_score(core_id)
        })
    }

    /// Combined pending-work estimate for one shard: runnable tasks the owner
    /// has already published, plus the cross-core inbox depth read live here.
    #[inline]
    fn core_load_score(&self, core_id: usize) -> usize {
        self.core_ready_hints[core_id]
            .load(Ordering::Relaxed)
            .saturating_add(self.core_mailboxes[core_id].len())
    }

    /// Install a process-wide SIGINT/SIGTERM/SIGHUP handler that **drains first,
    /// then stops the workers**.
    ///
    /// This is the production `main` shape of a service: the `drain` hook runs on
    /// a dedicated control-plane thread while every worker is still polling —
    /// that is where a `MinissServerHandle::shutdown_with_timeout` (gRPC or HTTP)
    /// lets in-flight requests finish — and only after it returns (or its window
    /// expires) are the workers told to stop. A second signal exits the process
    /// immediately, including while the drain hook is running.
    ///
    /// The hook is bounded by `drain_timeout`: a wedged drain is logged and the
    /// shutdown proceeds, so a bad deploy hook can never turn `SIGTERM` into a
    /// process that ignores it until `SIGKILL`. Each hook is responsible for the
    /// bounds of the work it starts (the server handle has its own drain window).
    ///
    /// Returns after the signal dispositions are installed, so a caller may send
    /// a signal immediately after it returns. The handler is process-wide and
    /// single-runtime; installing again replaces it. After the sequence completes,
    /// the previous dispositions are restored.
    ///
    /// Pair it with [`Self::wait_for_shutdown`] (block until the workers exited)
    /// and [`Self::join_with_timeout`] (collect their results); there is nothing
    /// else a service `main` needs to do to stay up.
    ///
    /// # Semantics mapping (AGENTS.md MUST #10)
    ///
    /// | promise | miniss semantics | blocking / wait difference | pinning test |
    /// |---|---|---|---|
    /// | a real signal reaches the runtime | process-wide `sigaction` writes the number into a wake pipe; the kernel picks the thread, unlike the retired `sigwait` form that only blocked the signal in its own thread | the waiter thread blocks in `read(2)`; signal context does one async-signal-safe `write` | `signal_shutdown::sigterm_drains_before_workers_stop_and_bounds_the_drain` |
    /// | the drain hook runs before any worker stops | hook on its own thread, worker flags and `Shutdown` messages only after it returns or the window expires | the waiter blocks up to `drain_timeout`, then proceeds | `signal_shutdown::sigterm_drains_before_workers_stop_and_bounds_the_drain` |
    /// | a drain hook cannot wedge termination | overrun logs a warning and the workers are stopped anyway | returns after the window, never waits on the hook itself | `signal_shutdown::sigterm_drains_before_workers_stop_and_bounds_the_drain` (phase 2) |
    /// | a shard task that never finishes cannot swallow `SIGTERM` | the stop step is this runtime's own `begin_shutdown_with_timeout`: graceful window, then the owner-local forced teardown | bounded by two `SHUTDOWN_JOIN_TIMEOUT` windows after the drain, never unbounded | same escape hatch as `join`; `chaos_harness_tcp` pins the escalation itself |
    /// | a second signal forces exit | `process::exit(1)` from the waiter, also while draining | immediate during the drain; once the bounded stop has begun, that stop's escalation governs | source-level (one signal per test process; see `docs/review/ux-findings.md` UX-5) |
    pub fn install_graceful_signal_handler<F>(
        self: &Arc<Self>,
        drain_timeout: Duration,
        drain: F,
    ) -> std::io::Result<()>
    where
        F: Fn() + Send + Sync + 'static,
    {
        use crate::signal::SignalHandler;
        let shutdown = Arc::new(AtomicBool::new(false));
        let runtime = Arc::clone(self);
        let stop = move || match runtime.begin_shutdown_with_timeout(SHUTDOWN_JOIN_TIMEOUT) {
            Ok(outcome) => tracing::info!(?outcome, "signal shutdown: runtime stopped"),
            Err(error) => tracing::error!(
                ?error,
                "signal shutdown: workers did not stop even after the bounded escalation"
            ),
        };
        SignalHandler::new(shutdown)
            .with_stop(stop)
            .with_drain(drain_timeout, drain)
            .start()
    }

    /// Initiate graceful shutdown
    pub fn shutdown(&self) -> Result<()> {
        tracing::info!("Initiating runtime shutdown");

        // Try to transition to shutting down state
        let current_state = self.state.load(Ordering::Acquire);
        if current_state == RuntimeState::ShuttingDown as u8
            || current_state == RuntimeState::Terminated as u8
        {
            // Already shutting down or terminated
            return Ok(());
        }

        // Close the admission gate before publishing shutdown. Any spawn
        // already past the gate is awaited, so no task can be enqueued after
        // this shutdown cutoff.
        self.close_admission_and_wait();
        self.shutdown_phase
            .store(ShutdownPhase::Quiescing as u8, Ordering::Release);

        // Try to transition to shutting down state
        if self
            .state
            .compare_exchange(
                RuntimeState::Running as u8,
                RuntimeState::ShuttingDown as u8,
                Ordering::Release,
                Ordering::Acquire, // Changed from Relaxed to Acquire for failure ordering
            )
            .is_err()
        {
            // State changed by another thread, check again
            let current_state = self.state.load(Ordering::Acquire);
            if current_state == RuntimeState::ShuttingDown as u8
                || current_state == RuntimeState::Terminated as u8
            {
                return Ok(());
            }
            return Err(RuntimeError::TaskFailed(
                "Failed to initiate shutdown".to_string(),
            ));
        }

        // Set per-core shutdown flags directly so shutdown is not starved by
        // ordinary queued task messages.
        for shutdown in &self.core_shutdowns {
            shutdown.store(true, Ordering::Release);
        }

        // The direct shutdown flag is the lifecycle protocol. Do not enqueue a
        // duplicate Shutdown message: a worker can observe the flag and exit
        // before a concurrently queued message becomes visible, leaving a
        // control message in the post-join termination snapshot.
        for core_id in 0..self.num_cores {
            self.notify_core(core_id);
        }

        self.shutdown_phase
            .store(ShutdownPhase::Cancelling as u8, Ordering::Release);

        tracing::info!("Shutdown signal sent to all cores");
        Ok(())
    }

    /// Initiate graceful shutdown and escalate after `timeout`, reporting which
    /// of the two happened.
    ///
    /// This is the truthful form of [`MultiCoreRuntime::shutdown_with_timeout`]
    /// (findings UX-1): the window bounds the **graceful phase**, so an
    /// `Ok(ShutdownOutcome::Escalated)` answer means "the window elapsed, the
    /// force flag was set and every worker was woken — and this call is returning
    /// with those workers still running".
    ///
    /// Both outcomes leave the workers' thread teardown to their own thread;
    /// [`MultiCoreRuntime::join`] /
    /// [`join_with_timeout`](MultiCoreRuntime::join_with_timeout) is still how a
    /// caller collects worker results.
    ///
    /// # Semantics mapping (AGENTS.md MUST #10)
    ///
    /// | promise | miniss semantics | blocking / wait difference | pinning test |
    /// |---|---|---|---|
    /// | the graceful window is bounded by the caller's budget | the loop samples the per-core exit flags at most until `deadline`, then escalates | never waits longer than the window (plus one sampling tick) | `chaos_harness_tcp::tcp_runtime_shutdown_during_pending_read_is_bounded_and_quiescent` |
    /// | a drain that finishes inside the window reports it | `AllWorkersExited` is returned only when every per-core exit flag was already set | no extra wait: the last sampling tick returns immediately | `chaos_harness_tcp::shutdown_with_timeout_reports_escalation_instead_of_ok` |
    /// | an expired window reports escalation, never a silent success | `Escalated` after the force flag is set and every worker woken | returns immediately after escalating (it does not wait for the exits it just forced) | `chaos_harness_tcp::shutdown_with_timeout_reports_escalation_instead_of_ok` |
    pub fn begin_shutdown_with_timeout(&self, timeout: Duration) -> Result<ShutdownOutcome> {
        self.shutdown()?;
        self.shutdown_phase
            .store(ShutdownPhase::DrainingIo as u8, Ordering::Release);
        let deadline = Instant::now() + timeout;
        loop {
            if self
                .core_exited
                .iter()
                .all(|flag| flag.load(Ordering::Acquire))
            {
                return Ok(ShutdownOutcome::AllWorkersExited);
            }
            let now = Instant::now();
            if now >= deadline {
                tracing::warn!("graceful shutdown deadline exceeded; escalating");
                for force in &self.force_shutdowns {
                    force.store(true, Ordering::Release);
                }
                for core_id in 0..self.num_cores {
                    self.notify_core(core_id);
                }
                return Ok(ShutdownOutcome::Escalated);
            }
            thread::sleep((deadline - now).min(Duration::from_millis(1)));
        }
    }

    /// Initiate graceful shutdown and escalate after `timeout`.
    ///
    /// # What `Ok` means here (findings UX-1)
    ///
    /// `Ok` means the shutdown was **signalled**: the graceful phase was given
    /// `timeout` and, if it expired, escalation was performed. It does **not**
    /// mean "every worker exited within this window" — the enum-returning
    /// [`begin_shutdown_with_timeout`](Self::begin_shutdown_with_timeout) reports
    /// that distinction, and
    /// [`join`](MultiCoreRuntime::join) /
    /// [`join_with_timeout`](MultiCoreRuntime::join_with_timeout) are how a caller
    /// collects the exits.
    ///
    /// The signature is kept (rather than returning the outcome here) because 100+
    /// call sites depend on it, several of them deliberately on the
    /// graceful-window contract; a caller that needs to act on escalation uses
    /// `begin_shutdown_with_timeout`.
    pub fn shutdown_with_timeout(&self, timeout: Duration) -> Result<()> {
        self.begin_shutdown_with_timeout(timeout).map(|_| ())
    }

    /// Assemble a metrics view from the per-shard publication slots, inline on
    /// the calling thread.
    ///
    /// This is the whole aggregation path: the merged runtime is the fold of
    /// the per-shard slot values, and the fold happens here on the scraping
    /// thread from snapshots each worker published at its own event-loop
    /// boundary.  No message, no wakeup, no waiting on any worker.
    fn metrics_view_inline(&self) -> MetricsView {
        let started = Instant::now();
        let runtime = self.read_metrics_slots();
        MetricsView {
            runtime,
            sampled_at: Instant::now(),
            sample_duration: started.elapsed(),
            consecutive_failures: 0,
        }
    }

    /// Return a metrics view assembled from the per-shard publication slots.
    ///
    /// The view is computed inline on the calling thread by reading every
    /// shard's single-writer slot (see [`CoreMetricsSlot`]); the unlabelled
    /// total of every series is the fold of the per-shard values in the same
    /// view.  A shard whose worker has not run a loop turn yet reads as
    /// all-zero, which is that shard's true counter state.
    ///
    /// This never wakes a worker and never sends a message, so it is safe to
    /// call from a scrape handler as often as the embedder likes.  See
    /// [`MultiCoreRuntime::metrics_refresh`] for the historically forcing
    /// variant.
    pub fn metrics_view(&self) -> std::result::Result<MetricsView, MetricsError> {
        Ok(self.metrics_view_inline())
    }

    /// Return a freshly assembled metrics view.
    ///
    /// Historically this forced one bounded aggregation pass and `timeout`
    /// bounded the shard round trip.  Publication is now worker-side push at
    /// the loop boundary and the slots are read directly, so no round trip
    /// remains to bound: the call never waits on a worker.  The `timeout`
    /// parameter is retained so existing callers keep compiling; it has no
    /// effect.  A shard whose worker has exited keeps answering from its
    /// frozen final publication.
    pub fn metrics_refresh(
        &self,
        timeout: Duration,
    ) -> std::result::Result<MetricsView, MetricsError> {
        let _ = timeout;
        Ok(self.metrics_view_inline())
    }

    /// The startup-resolved metrics interval
    /// (see [`crate::config::metrics_interval`]).
    ///
    /// The runtime itself runs no sampler thread on this interval any more:
    /// publication happens at the workers' event-loop boundary and scrapes
    /// read the slots directly.  Embedders use this as the default cadence for
    /// their own scrape or log loops (see `examples/http_echo.rs`).  How often
    /// the workers refresh those slots is bounded separately by
    /// `MINISS_METRICS_PUBLISH_MIN_MS`
    /// (see [`crate::config::metrics_publish_min_interval`]); a scrape may
    /// therefore re-read the same cumulative snapshot across calls.
    pub fn metrics_interval(&self) -> Duration {
        self.metrics_interval
    }

    /// Collect per-core runtime metrics by reading the per-shard slots.
    ///
    /// Metrics counters are shard-local; this method folds the published
    /// snapshots on demand, on the calling thread, and is not intended for
    /// per-request hot-path use (AGENTS.md MUST #6).  `timeout` is retained
    /// for signature compatibility and has no effect: reading a publication
    /// slot never waits on a worker.
    pub fn metrics_snapshot(&self, timeout: Duration) -> Result<RuntimeMetrics> {
        let _ = timeout;
        let state = self.state.load(Ordering::Acquire);
        if state != RuntimeState::Running as u8 && state != RuntimeState::ShuttingDown as u8 {
            return Err(RuntimeError::TaskFailed(
                "Runtime is not running".to_string(),
            ));
        }
        Ok(self.read_metrics_slots())
    }

    /// Fold of every shard's published metrics slot, on the calling thread.
    fn read_metrics_slots(&self) -> RuntimeMetrics {
        RuntimeMetrics {
            cores: self
                .core_metrics_slots
                .iter()
                .enumerate()
                .map(|(core_id, slot)| slot.load(core_id))
                .collect(),
        }
    }

    /// Wait, bounded, for every worker to acknowledge exit.
    ///
    /// `join` and `Drop` are the two paths that block on worker exit, and a
    /// worker that cannot quiesce must surface as a diagnosis on the caller's
    /// thread rather than as a process that never exits.  So this waits one
    /// window for the graceful drain, escalates to the owner-local forced
    /// teardown (the escape hatch that makes workers leave their loop
    /// unconditionally), waits one more, and then reports which cores are still
    /// running.
    fn wait_for_core_exit(&self, timeout: Duration) -> Result<()> {
        let all_exited = || {
            self.core_exited
                .iter()
                .all(|flag| flag.load(Ordering::Acquire))
        };
        for _ in 0..2 {
            let deadline = Instant::now() + timeout;
            loop {
                if all_exited() {
                    return Ok(());
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                thread::sleep((deadline - now).min(Duration::from_millis(1)));
            }
            for force in &self.force_shutdowns {
                force.store(true, Ordering::Release);
            }
            for core_id in 0..self.num_cores {
                self.notify_core(core_id);
            }
        }
        let stuck: Vec<usize> = self
            .core_exited
            .iter()
            .enumerate()
            .filter(|(_, flag)| !flag.load(Ordering::Acquire))
            .map(|(core_id, _)| core_id)
            .collect();
        Err(RuntimeError::TaskFailed(format!(
            "cores {stuck:?} did not exit within {timeout:?}, twice: the graceful drain \
             and the escalated forced teardown both expired (see runtime-safety finding #40)"
        )))
    }

    /// Block the control-plane thread until every worker has exited.
    ///
    /// This is the "stay up until shutdown" primitive a service `main` needs:
    /// it returns after an explicit [`Self::shutdown`]/[`Self::shutdown_with_timeout`]
    /// *or* after the signal handler's drain-then-stop sequence, and it invents
    /// no deadline — waiting for the trigger is the caller's lifecycle, so an
    /// un-signalled server simply keeps serving. Collect worker results with
    /// [`Self::join_with_timeout`] afterwards.
    ///
    /// Waker-free and poll-free: each worker notifies a control-plane condvar as
    /// it leaves (no shared state is touched by the data plane).
    ///
    /// # Semantics mapping (AGENTS.md MUST #10)
    ///
    /// | promise | miniss semantics | blocking / wait difference | pinning test |
    /// |---|---|---|---|
    /// | returns once every worker exited | every `core_exited` flag set by the owner's exit guard | blocks the control-plane thread; no deadline | `signal_shutdown::sigterm_drains_before_workers_stop_and_bounds_the_drain` |
    /// | no trigger, no return | the call waits for the shutdown the caller's lifecycle supplies | unbounded by design; use [`Self::wait_for_shutdown_with_timeout`] when a bound is required | source-level (a timeout on the process lifetime would be the bug) |
    pub fn wait_for_shutdown(&self) {
        self.assert_control_plane("MultiCoreRuntime::wait_for_shutdown");
        let mut guard = self.exit_waiter.state.lock();
        while !self.all_cores_exited() {
            self.exit_waiter.condvar.wait(&mut guard);
        }
    }

    /// Bounded form of [`Self::wait_for_shutdown`]: `true` only when every
    /// worker had exited before the window elapsed.
    pub fn wait_for_shutdown_with_timeout(&self, timeout: Duration) -> bool {
        self.assert_control_plane("MultiCoreRuntime::wait_for_shutdown_with_timeout");
        let deadline = Instant::now() + timeout;
        let mut guard = self.exit_waiter.state.lock();
        loop {
            if self.all_cores_exited() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            self.exit_waiter.condvar.wait_for(&mut guard, remaining);
        }
    }

    /// True when every worker has published its exit.
    fn all_cores_exited(&self) -> bool {
        self.core_exited
            .iter()
            .all(|flag| flag.load(Ordering::Acquire))
    }

    /// A blocked shard cannot observe its own exit, so control-plane waits are
    /// rejected there explicitly instead of deadlocking.
    fn assert_control_plane(&self, what: &str) {
        if crate::cpu::current_core_id().is_some() {
            panic!(
                "{what} called from a worker shard thread; a blocked shard cannot observe its own \
                 exit. Call it from the control plane instead."
            );
        }
    }

    /// Wait for all cores to complete
    ///
    /// Bounded by the fixed [`SHUTDOWN_JOIN_TIMEOUT`] constant; for a
    /// caller-controlled bound use [`Self::join_with_timeout`].
    pub fn join(&self) -> Result<()> {
        tracing::info!("Waiting for all cores to complete");

        // Bounded, and escalating: a worker that cannot quiesce returns the
        // diagnosis above instead of blocking this call forever.  `Drop` gates
        // on the same helper, so a runtime that is only dropped cannot hang the
        // process either.
        self.wait_for_core_exit(SHUTDOWN_JOIN_TIMEOUT)?;
        self.drain_join_handles()
    }

    /// Bounded variant of [`Self::join`] (finding #53): the exit wait uses
    /// the caller's `timeout` instead of the fixed constant, and if cores are
    /// still alive after escalation the call returns `Err` immediately —
    /// their handles stay retained for a later `join`/`join_with_timeout`, so
    /// a frozen shard can never stretch the wait past the caller's budget
    /// (the escalation loop may spend up to two windows; see
    /// `wait_for_core_exit`).
    pub fn join_with_timeout(&self, timeout: Duration) -> Result<()> {
        self.wait_for_core_exit(timeout)?;
        self.drain_join_handles()
    }

    /// Join every retained worker thread handle, collect failures, and mark
    /// the runtime terminated. Only called once all cores have published
    /// exit, so each `handle.join()` completes promptly.
    fn drain_join_handles(&self) -> Result<()> {
        let mut failures = Vec::new();
        for (core_id, handle) in self.join_handles.lock().drain(..).enumerate() {
            match handle.join() {
                Ok(Ok(())) => {
                    tracing::debug!("Core {} completed successfully", core_id);
                }
                Ok(Err(e)) => {
                    tracing::error!("Core {} failed: {:?}", core_id, e);
                    failures.push(format!("core {core_id}: {e:?}"));
                }
                Err(e) => {
                    tracing::error!("Failed to join core {} thread: {:?}", core_id, e);
                    failures.push(format!("core {core_id} thread join failed: {e:?}"));
                }
            }
        }

        // Set state to terminated
        self.state
            .store(RuntimeState::Terminated as u8, Ordering::Release);
        self.shutdown_phase
            .store(ShutdownPhase::Joined as u8, Ordering::Release);

        if !failures.is_empty() {
            self.shutdown_phase
                .store(ShutdownPhase::Failed as u8, Ordering::Release);
            return Err(RuntimeError::TaskFailed(format!(
                "{} worker failures: {}",
                failures.len(),
                failures.join("; ")
            )));
        }
        tracing::info!("All cores completed successfully");
        Ok(())
    }

    /// Return the owner-published resource counts from the last worker exit.
    ///
    /// This is intentionally available only after `join`: before then a
    /// worker may still be draining its shard-local state.
    pub fn termination_snapshot(&self) -> Result<RuntimeTerminationSnapshot> {
        if self.state.load(Ordering::Acquire) != RuntimeState::Terminated as u8 {
            return Err(RuntimeError::TaskFailed(
                "Runtime must be joined before collecting termination snapshot".to_string(),
            ));
        }
        let mut cores = Vec::with_capacity(self.num_cores);
        for (core_id, report) in self.termination_reports.iter().enumerate() {
            let snapshot = report.get().copied().ok_or_else(|| {
                RuntimeError::TaskFailed(format!(
                    "Core {core_id} did not publish a termination snapshot"
                ))
            })?;
            cores.push(snapshot);
        }
        Ok(RuntimeTerminationSnapshot { cores })
    }

    /// Block on a future using the runtime
    ///
    /// Control-plane helper only: the future is driven on the calling thread
    /// with **no reactor and no timer**, so any shard I/O it attempts panics
    /// ("I/O operation attempted outside of a miniss runtime thread"). Panics
    /// when called from a worker shard thread: blocking the shard event loop
    /// would stall every task on that shard, and any I/O-dependent future
    /// polled by `block_on` could then never complete (permanent deadlock).
    /// Ship shard work with [`MultiCoreRuntime::start_on`] / `spawn_local`
    /// instead and await its result from the control plane.
    pub fn block_on<F>(&self, future: F) -> F::Output
    where
        F: Future,
    {
        if current_core_id().is_some() {
            panic!(
                "MultiCoreRuntime::block_on called from a worker shard thread; \
                 blocking the shard event loop deadlocks I/O-dependent futures. \
                 Use spawn_local for shard tasks instead."
            );
        }
        // This compatibility helper must not construct a second runtime.
        // Callers needing shard I/O should use start_on/spawn_local instead.
        futures::executor::block_on(future) // arch-audit: allow control-plane compatibility wrapper
    }

    /// Get runtime statistics
    pub fn stats(&self) -> RuntimeStats {
        RuntimeStats::new(
            self.num_cores,
            self.state.load(Ordering::Acquire) == RuntimeState::ShuttingDown as u8
                || self.state.load(Ordering::Acquire) == RuntimeState::Terminated as u8,
            match self.shutdown_phase.load(Ordering::Acquire) {
                value if value == ShutdownPhase::Quiescing as u8 => ShutdownPhase::Quiescing,
                value if value == ShutdownPhase::Cancelling as u8 => ShutdownPhase::Cancelling,
                value if value == ShutdownPhase::DrainingIo as u8 => ShutdownPhase::DrainingIo,
                value if value == ShutdownPhase::Joined as u8 => ShutdownPhase::Joined,
                value if value == ShutdownPhase::Failed as u8 => ShutdownPhase::Failed,
                _ => ShutdownPhase::Running,
            },
        )
    }

    /// Get the number of CPU cores
    pub fn cpu_count(&self) -> usize {
        self.num_cores
    }

    /// Test-visible thread registry: the names of every thread this runtime
    /// spawned, in shard order.
    ///
    /// The steady-state thread inventory test uses this as the deterministic,
    /// /proc-free half of its evidence: a runtime must own exactly its worker
    /// threads and nothing else (no aggregator, no helper). On Linux the test
    /// additionally cross-checks the OS thread table by name.
    #[doc(hidden)]
    pub fn owned_thread_names(&self) -> Vec<String> {
        self.core_threads
            .iter()
            .map(|thread| {
                thread
                    .name()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "<unnamed>".to_owned())
            })
            .collect()
    }

    #[doc(hidden)]
    pub fn core_metrics_slot_count(&self) -> usize {
        self.core_metrics_slots.len()
    }

    #[doc(hidden)]
    pub fn core_is_sleeping(&self, core_id: usize) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.core_wakeups
                .get(core_id)
                .map(|w| w.is_sleeping())
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = core_id;
            false
        }
    }

    #[doc(hidden)]
    pub fn core_metrics_slot_seq(&self, core_id: usize) -> Option<u64> {
        self.core_metrics_slots
            .get(core_id)
            .map(|s| s.seq.load(Ordering::Acquire))
    }
}

/// Runtime statistics
#[derive(Debug, Clone)]
pub struct RuntimeStats {
    pub num_cores: usize,
    pub is_shutdown: bool,
    pub shutdown_phase: ShutdownPhase,
}

impl RuntimeStats {
    /// Create new runtime statistics
    fn new(num_cores: usize, is_shutdown: bool, shutdown_phase: ShutdownPhase) -> Self {
        Self {
            num_cores,
            is_shutdown,
            shutdown_phase,
        }
    }
}

impl Drop for MultiCoreRuntime {
    fn drop(&mut self) {
        let state = self.state.load(Ordering::Acquire);
        if state == RuntimeState::Terminated as u8 || self.join_handles.lock().is_empty() {
            return;
        }
        if state == RuntimeState::Running as u8 {
            tracing::warn!("Runtime dropped without explicit shutdown");
            let _ = self.shutdown();
        }
        // Bounded, for the same reason as `join`: a worker that cannot quiesce
        // must not make `Drop` block forever.  Panicking while already
        // unwinding would abort the process, so report instead in that case.
        if let Err(err) = self.wait_for_core_exit(SHUTDOWN_JOIN_TIMEOUT) {
            if thread::panicking() {
                tracing::error!("runtime drop: workers did not exit: {err}");
            } else {
                panic!("runtime drop: {err}");
            }
        }
        // Worker owns raw eventfd numbers borrowed from `core_wakeups`;
        // always join before those OwnedFd values are dropped.  Drop is a
        // control-plane blocking path, never a data-plane operation.  The
        // workers are the only holders of `Arc<CoreWakeup>` clones besides
        // this struct, so joining them first is what guarantees no
        // notification can reach a descriptor this runtime is about to close.
        for handle in self.join_handles.lock().drain(..) {
            let _ = handle.join();
        }
        self.state
            .store(RuntimeState::Terminated as u8, Ordering::Release);
        self.shutdown_phase
            .store(ShutdownPhase::Joined as u8, Ordering::Release);
    }
}

/// Global runtime instance for convenience functions
static GLOBAL_RUNTIME: std::sync::OnceLock<Arc<MultiCoreRuntime>> = std::sync::OnceLock::new();

/// Initialize global runtime
pub fn init_runtime(num_cores: Option<usize>) -> Result<()> {
    let runtime = MultiCoreRuntime::new(num_cores)?;
    GLOBAL_RUNTIME
        .set(runtime)
        .map_err(|_| RuntimeError::TaskFailed("Global runtime already initialized".to_string()))?;
    Ok(())
}

/// Get global runtime reference
pub fn global_runtime() -> Result<&'static Arc<MultiCoreRuntime>> {
    GLOBAL_RUNTIME.get().ok_or(RuntimeError::NotInitialized)
}

/// Shutdown global runtime
pub fn shutdown() -> Result<()> {
    global_runtime()?.shutdown()
}

/// Join the process-global runtime's workers after a shutdown request.
/// Unlike the old signal-only helper, this consumes no `Arc`; the owner keeps
/// its join handles behind a control-plane-only lock until this call.
pub fn join_global() -> Result<()> {
    global_runtime()?.join()
}

/// Request and join the process-global runtime within a bounded deadline.
pub fn shutdown_global_with_timeout(timeout: Duration) -> Result<()> {
    global_runtime()?.shutdown_with_timeout(timeout)?;
    global_runtime()?.join()
}

#[cfg(test)]
mod tests {
    use super::*;

    static_assertions::assert_not_impl_any!(CpuCore: Send, Sync);
    static_assertions::assert_not_impl_any!(Task: Send, Sync);
    static_assertions::assert_impl_all!(MultiCoreRuntime: Send, Sync);
    use std::sync::atomic::Ordering;

    #[test]
    fn io_retirement_reservations_provide_bounded_backpressure() {
        let (mailbox, _receiver) = OwnerMailbox::new();
        for _ in 0..crate::config::CROSS_CPU_CHANNEL_CAPACITY {
            assert!(mailbox.reserve_io_retirement());
        }
        assert!(
            !mailbox.reserve_io_retirement(),
            "retirement capacity must stay bounded"
        );
        for _ in 0..crate::config::CROSS_CPU_CHANNEL_CAPACITY {
            mailbox.release_io_retirement();
        }
        assert!(
            mailbox.reserve_io_retirement(),
            "released capacity should be reusable"
        );
        mailbox.release_io_retirement();
    }

    #[test]
    fn unified_owner_mailbox_reserves_a_retirement_slot_against_ordinary_pressure() {
        let (mailbox, receiver) = OwnerMailbox::new();
        let capacity = crate::config::CROSS_CPU_CHANNEL_CAPACITY;
        assert!(mailbox.reserve_io_retirement());
        for _ in 0..capacity - 1 {
            assert!(mailbox.try_post(CoreMessage::Shutdown).is_ok());
        }
        assert!(
            matches!(
                mailbox.try_post(CoreMessage::Shutdown),
                Err(TrySendError::Full(CoreMessage::Shutdown))
            ),
            "ordinary admission must stop at the reserved slot"
        );
        assert!(mailbox.retire_io_token(IoToken::from_id(1)));
        assert_eq!(mailbox.io_retirement_counts(), (1, 1));
        assert!(mailbox.has_queued_retirement());

        let mut seen = 0;
        while let Ok(message) = receiver.try_recv() {
            let reserved = matches!(&message, CoreMessage::CancelIoToken { reserved: true, .. });
            mailbox.finish_message(reserved);
            seen += 1;
        }
        assert_eq!(seen, capacity);
        assert_eq!(mailbox.io_retirement_counts(), (0, 0));
        assert!(!mailbox.has_queued_retirement());
        // Every slot credit came back: the mailbox admits capacity ordinary
        // messages again and no more.
        for _ in 0..capacity {
            assert!(mailbox.try_post(CoreMessage::Shutdown).is_ok());
        }
        assert!(matches!(
            mailbox.try_post(CoreMessage::Shutdown),
            Err(TrySendError::Full(CoreMessage::Shutdown))
        ));
    }

    #[test]
    fn least_loaded_core_prefers_the_lowest_published_depth() {
        // Fixed depth table: shard 2 holds the most runnable work.
        let depths = [5_usize, 3, 9, 1, 7];
        let pick = |start: usize| {
            MultiCoreRuntime::least_loaded_core(start, depths.len(), |core_id| depths[core_id])
        };

        // Exact expected core for every rotation position: the scan starts at
        // `start` and only moves on a strictly smaller score, so ties keep the
        // rotation cursor.
        assert_eq!(
            (0..depths.len()).map(pick).collect::<Vec<_>>(),
            vec![3, 3, 3, 3, 3]
        );

        // A zero score short-circuits the scan and wins from any start.
        let idle = [4_usize, 0, 6, 2];
        let pick_idle = |start: usize| {
            MultiCoreRuntime::least_loaded_core(start, idle.len(), |core_id| idle[core_id])
        };
        assert_eq!(
            (0..idle.len()).map(pick_idle).collect::<Vec<_>>(),
            vec![1, 1, 1, 1]
        );
    }

    #[test]
    fn least_loaded_core_rotates_ties_so_a_burst_spreads() {
        // All shards report equal depth, which is exactly the case the
        // round-robin tie-break has to resolve. 12 decisions over 4 shards must
        // land exactly 3 on each.
        let depths = [2_usize; 4];
        let picks = (0..12)
            .map(|spawn_index| {
                MultiCoreRuntime::least_loaded_core(
                    spawn_index % depths.len(),
                    depths.len(),
                    |core_id| depths[core_id],
                )
            })
            .collect::<Vec<_>>();
        let mut counts = [0_usize; 4];
        for core_id in &picks {
            counts[*core_id] += 1;
        }
        assert_eq!(counts, [3, 3, 3, 3]);
    }

    #[test]
    fn least_loaded_core_is_identity_for_a_single_shard() {
        // Nothing to choose between; the rule must not invent a preference, and
        // it must not depend on the caller having reduced the cursor.
        for start in 0..4 {
            assert_eq!(
                MultiCoreRuntime::least_loaded_core(start, 1, |_| 0),
                0,
                "single-shard selection must stay on shard 0"
            );
        }
    }

    #[test]
    fn task_id_generation_fails_closed_where_task_arena_retires() {
        // Sequence 0 never occurs at runtime (the counters start at 1), but the
        // pure helper must still map it to the first live generation.
        assert_eq!(task_id_generation(0), Some(1));
        assert_eq!(task_id_generation(65_536), Some(2));
        // First and last sequences that produce the saturating generation: the
        // arena still accepts u16::MAX, so these stay Some.
        assert_eq!(task_id_generation(65_534 * 65_536), Some(u16::MAX));
        assert_eq!(task_id_generation(65_535 * 65_536 - 1), Some(u16::MAX));
        // First sequence of the wrapped cycle: fail closed instead of wrapping
        // back to a generation the arena must reject.
        assert_eq!(task_id_generation(65_535 * 65_536), None);
        assert_eq!(task_id_generation(u64::MAX), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn startup_cpu_plan_uses_allowed_physical_cpu_ids() {
        let plan = MultiCoreRuntime::startup_cpu_plan(Some(1)).unwrap();
        assert_eq!(plan.len(), 1);
        assert!(plan[0] < libc::CPU_SETSIZE as usize);
        let second = MultiCoreRuntime::startup_cpu_plan(Some(1)).unwrap();
        assert_eq!(plan, second);
    }

    /// Steady-state thread inventory: a runtime owns exactly its worker
    /// A published snapshot must read back fully coherent, and a reader that
    /// keeps losing the seqlock race (odd `seq`, writer never finishes its
    /// round) must fall back to individually-true values instead of hanging or
    /// panicking.
    #[test]
    fn metrics_slot_reads_are_coherent_or_individually_true() {
        let slot = CoreMetricsSlot::default();
        let snapshot = CoreMetricsSnapshot {
            core_id: 3,
            tasks_spawned: 7,
            tasks_completed: 7,
            parks: 7,
            max_ready_queue_len: 9,
            ..CoreMetricsSnapshot::default()
        };
        slot.publish(&snapshot);

        let read = slot.load(3);
        assert_eq!(read, snapshot, "a stable slot must read back exactly");

        // Freeze the version mid-publication: every retry attempt fails, so
        // the reader must take the documented torn-tolerant fallback and still
        // report each field's true value.
        slot.seq.store(1, Ordering::Relaxed);
        let torn = slot.load(3);
        assert_eq!(torn.core_id, 3);
        assert_eq!(torn.tasks_spawned, 7);
        assert_eq!(torn.tasks_completed, 7);
        assert_eq!(torn.parks, 7);
        assert_eq!(torn.max_ready_queue_len, 9);
    }

    /// The QUIC bridge series ride the same single-writer seqlock as every
    /// other series. `quic_connections_active` is a gauge *sampled at
    /// publication*: a later turn with fewer live connections must replace
    /// the previous value rather than clamp to it, while the four QUIC
    /// counters keep their cumulative semantics. Written through the slot
    /// directly — hermetic, no quinn endpoint involved.
    #[test]
    fn quic_bridge_series_publish_through_the_slot() {
        let slot = CoreMetricsSlot::default();

        // Turn 1: three live connections, some traffic.
        slot.publish(&CoreMetricsSnapshot {
            core_id: 2,
            quic_udp_tx_packets: 100,
            quic_udp_rx_packets: 90,
            quic_handshakes_accepted: 5,
            quic_handshakes_refused: 1,
            quic_connections_active: 3,
            ..CoreMetricsSnapshot::default()
        });
        let first = slot.load(2);
        assert_eq!(first.quic_udp_tx_packets, 100);
        assert_eq!(first.quic_udp_rx_packets, 90);
        assert_eq!(first.quic_handshakes_accepted, 5);
        assert_eq!(first.quic_handshakes_refused, 1);
        assert_eq!(first.quic_connections_active, 3);

        // Turn 2: two connections closed between publications, traffic
        // counters still growing. The gauge must follow the sample down.
        slot.publish(&CoreMetricsSnapshot {
            core_id: 2,
            quic_udp_tx_packets: 160,
            quic_udp_rx_packets: 150,
            quic_handshakes_accepted: 9,
            quic_handshakes_refused: 1,
            quic_connections_active: 1,
            ..CoreMetricsSnapshot::default()
        });
        let second = slot.load(2);
        assert_eq!(
            second.quic_connections_active, 1,
            "the gauge is a point-in-time sample at publication, not a high-water mark"
        );
        assert!(second.quic_udp_tx_packets >= first.quic_udp_tx_packets);
        assert!(second.quic_udp_rx_packets >= first.quic_udp_rx_packets);
        assert!(second.quic_handshakes_accepted >= first.quic_handshakes_accepted);
        assert!(second.quic_handshakes_refused >= first.quic_handshakes_refused);

        // And the torn-tolerant fallback reports the QUIC fields too.
        slot.seq.store(1, Ordering::Relaxed);
        let torn = slot.load(2);
        assert_eq!(torn.quic_udp_tx_packets, 160);
        assert_eq!(torn.quic_udp_rx_packets, 150);
        assert_eq!(torn.quic_handshakes_accepted, 9);
        assert_eq!(torn.quic_handshakes_refused, 1);
        assert_eq!(torn.quic_connections_active, 1);
    }

    #[test]
    fn simulated_zero_events_triggers_park_idle_without_spinning() {
        let mut worker = Worker::new_test(0);
        let mut driver = crate::io::SimulatedLoopDriver::new();

        // Under empty queue / zero-event conditions, one turn must not spin
        // (busy_rounds must remain 0) and must immediately trigger park/idle.
        let (work_done, completions) = worker.run_one_turn(&mut driver);

        assert!(
            !work_done,
            "zero-event turn should perform no productive work"
        );
        assert_eq!(completions, 0, "zero-event condition has no completions");
        assert_eq!(
            worker.metrics.busy_rounds, 0,
            "Bug #46 regression: empty turn must NOT spin in inner loop (busy_rounds must be 0)"
        );
        assert_eq!(
            driver.park_count(),
            1,
            "empty turn must directly trigger park/idle on event loop driver"
        );
        assert_eq!(worker.metrics.parks, 1);
        assert_eq!(worker.metrics.park_timeouts, 1);
        assert_eq!(worker.metrics.flushes, 0);

        // Run multiple simulated empty turns — verify invariant holds over repeated iterations.
        for i in 2..=10 {
            let (work_done, completions) = worker.run_one_turn(&mut driver);
            assert!(!work_done);
            assert_eq!(completions, 0);
            assert_eq!(
                worker.metrics.busy_rounds, 0,
                "busy_rounds must remain 0 across idle iterations"
            );
            assert_eq!(driver.park_count(), i);
            assert_eq!(worker.metrics.parks, i);
        }
    }

    #[test]
    fn simulated_driver_advances_virtual_time_and_feeds_synthetic_completions() {
        let mut worker = Worker::new_test(0);
        let mut driver = crate::io::SimulatedLoopDriver::new();

        let initial_time = driver.now();

        // Feed synthetic completions
        driver.feed_completions(5);

        let n = worker.park_or_poll(&mut driver);
        assert_eq!(n, 5);
        assert_eq!(driver.park_count(), 1);
        assert_eq!(worker.metrics.parks, 1);
        assert_eq!(worker.metrics.park_completions, 5);
        assert_eq!(worker.metrics.park_timeouts, 0);

        // Verify logical virtual time advanced without calling OS sleep or park
        let current_time = driver.now();
        assert!(current_time > initial_time, "virtual time must advance");
    }

    #[test]
    fn worker_tick_tasks_and_drain_inbox_contract() {
        let mut worker = Worker::new_test(0);
        assert!(!worker.drain_inbox());
        assert!(!worker.tick_tasks());
    }

    #[cfg(loom)]
    #[test]
    fn loom_worker_sleep_gate_cannot_lose_notification() {
        loom::model(|| {
            let gate = std::sync::Arc::new(WorkerSleepGate::new());
            let notifier_gate = gate.clone();
            let notifier = loom::thread::spawn(move || notifier_gate.notify());

            let should_park = gate.begin_sleep();
            let notified_while_sleeping = notifier.join().expect("notifier thread");

            // If notification won before begin_sleep, begin_sleep consumes the
            // pending bit and refuses to park. Otherwise notify observes the
            // sleeping state and the real eventfd path is responsible for the
            // wakeup.
            assert!(!should_park || notified_while_sleeping);
            gate.end_sleep();
        });
    }
}
