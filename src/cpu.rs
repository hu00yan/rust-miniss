use std::cell::{RefCell, UnsafeCell};
use std::ptr;
use std::task::Waker;
use std::time::Instant;

use crate::io::{CompletionKind, IoError, IoProvider, IoToken};
use crate::timer::{TimerId, TimerWheel};

// --- I/O State Management ---

type IoBackend = dyn IoProvider<Completion = (IoToken, Result<CompletionKind, IoError>)>;

#[cfg(miri)]
struct MiriProvider;

#[cfg(miri)]
impl IoProvider for MiriProvider {
    type Completion = (IoToken, Result<CompletionKind, IoError>);

    fn submit(&self, _op: crate::io::Op) -> Result<IoToken, IoError> {
        Err(IoError::Other("I/O backend unavailable under Miri".into()))
    }

    fn drain_completions(&self) -> std::task::Poll<Vec<Self::Completion>> {
        std::task::Poll::Pending
    }
}

pub(crate) fn create_default_io_backend() -> Box<IoBackend> {
    #[cfg(miri)]
    {
        return Box::new(MiriProvider);
    }

    #[cfg(all(not(miri), target_os = "linux", io_backend = "io_uring"))]
    {
        Box::new(
            crate::io::uring::UringBackend::new(crate::config::uring_entries())
                .unwrap_or_else(|e| panic!("Failed to create io_uring backend: {e}")),
        )
    }

    #[cfg(all(target_os = "macos", io_backend = "kqueue"))]
    {
        // macOS shares the mio readiness backend: mio maps to kqueue there.
        // See `crate::io::mio_poll` for what that abstraction does and does
        // not normalize.
        Box::new(
            crate::io::mio_poll::MioBackend::new()
                .unwrap_or_else(|e| panic!("Failed to create mio (kqueue) backend: {e}")),
        )
    }

    #[cfg(all(
        unix,
        any(
            io_backend = "epoll",
            all(not(target_os = "linux"), not(target_os = "macos"))
        )
    ))]
    {
        Box::new(
            crate::io::mio_poll::MioBackend::new()
                .unwrap_or_else(|e| panic!("Failed to create mio (epoll) backend: {e}")),
        )
    }

    #[cfg(not(any(
        all(target_os = "linux", io_backend = "io_uring"),
        all(target_os = "macos", io_backend = "kqueue"),
        all(
            unix,
            any(
                io_backend = "epoll",
                all(not(target_os = "linux"), not(target_os = "macos"))
            )
        )
    )))]
    {
        panic!("No I/O backend enabled. Please enable io_uring, epoll, or kqueue support.");
    }
}

/// Holds the state related to pending and completed I/O operations for a CPU.
/// This is shared between the `Cpu` and any `IoFuture`s running on it.
///
/// SAFETY: All fields are accessed only from the owning CPU thread.
/// The UnsafeCell is safe because thread-per-core guarantees single-threaded access.
///
/// I/O tokens are sequential slab indices, so we use a flat `Vec` of slots
/// instead of HashMap for O(1) direct-indexed access with zero hashing overhead.
/// The vec grows lazily as needed; resizes are amortized O(1).
///
/// ```compile_fail
/// fn requires_send<T: Send>(_: T) {}
/// requires_send(rust_miniss::cpu::CpuIoState::default());
/// ```
#[repr(C)]
pub struct CpuIoState {
    /// The I/O backend for submitting operations.
    pub io_backend: Box<IoBackend>,
    /// Per-token state packed into a single slot to avoid three separate table lookups.
    /// SAFETY: Single-threaded access only.
    pub io_slots: UnsafeCell<Vec<IoSlot>>,
    /// Task identities completed on this owner thread.
    pub(crate) owner_completions: UnsafeCell<Vec<OwnerCompletion>>,
    pub(crate) owner_completion: UnsafeCell<Option<(IoToken, Result<CompletionKind, IoError>)>>,
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}

pub(crate) struct OwnerCompletion {
    pub(crate) task_id: crate::waker::TaskId,
    pub(crate) token: IoToken,
    pub(crate) result: Result<CompletionKind, IoError>,
}

#[derive(Default)]
pub struct IoSlot {
    token_id: u64,
    waker: Option<Waker>,
    completed: Option<Result<CompletionKind, IoError>>,
    pending_task: Option<crate::waker::TaskId>,
    discarded: bool,
}

impl Default for CpuIoState {
    fn default() -> Self {
        let mut io_slots = Vec::with_capacity(4096);
        io_slots.resize_with(4096, IoSlot::default);
        Self {
            io_backend: create_default_io_backend(),
            // Pre-fill to the default ring size so the common path can write
            // slots directly without growing the vector first.
            io_slots: UnsafeCell::new(io_slots),
            owner_completions: UnsafeCell::new(Vec::with_capacity(256)),
            owner_completion: UnsafeCell::new(None),
            _local: std::marker::PhantomData,
        }
    }
}

#[doc(hidden)]
pub fn test_io_state<P>(provider: P) -> CpuIoState
where
    P: IoProvider<Completion = (IoToken, Result<CompletionKind, IoError>)>,
{
    CpuIoState {
        io_backend: Box::new(provider),
        io_slots: Default::default(),
        owner_completions: Default::default(),
        owner_completion: Default::default(),
        _local: std::marker::PhantomData,
    }
}

impl std::fmt::Debug for CpuIoState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpuIoState")
            .field("io_backend", &"<IoBackend>")
            .field("io_slots", &"<UnsafeCell>")
            .field("owner_completions", &"<UnsafeCell>")
            .finish()
    }
}

impl CpuIoState {
    /// # Safety
    ///
    /// The caller must run on the owning shard and provide a live token. No
    /// other thread may access the owner completion queue concurrently.
    #[inline(always)]
    #[allow(dead_code)]
    pub(crate) unsafe fn push_owner_completion(
        &self,
        task_id: crate::waker::TaskId,
        token: IoToken,
        result: Result<CompletionKind, IoError>,
    ) {
        // SAFETY: the shard-local `owner_completions` queue; the caller contract
        // above grants this thread exclusive access to it.
        unsafe { &mut *self.owner_completions.get() }.push(OwnerCompletion {
            task_id,
            token,
            result,
        });
    }

    /// Swap the owner completion batch with a caller-owned buffer. Both
    /// vectors retain their allocations, so draining a busy shard does not
    /// allocate a replacement vector or move each completion individually.
    ///
    /// # Safety
    ///
    /// The caller must run on the owning shard and provide exclusive access to
    /// the owner completion batch and destination vector.
    #[inline]
    pub(crate) unsafe fn swap_owner_completions(&self, batch: &mut Vec<OwnerCompletion>) {
        // SAFETY: same exclusive access to the shard-local `owner_completions` batch.
        std::mem::swap(unsafe { &mut *self.owner_completions.get() }, batch);
    }

    /// # Safety
    ///
    /// The caller must run on the owning shard; the token must belong to this
    /// runtime and no completion may be published concurrently.
    pub(crate) unsafe fn set_owner_completion(
        &self,
        token: IoToken,
        result: Result<CompletionKind, IoError>,
    ) {
        // SAFETY: writes the shard's own `owner_completion` slot; exclusive access
        // is the caller contract above.
        *unsafe { &mut *self.owner_completion.get() } = Some((token, result));
    }

    /// # Safety
    ///
    /// The caller must run on the owning shard and pass the token currently
    /// stored in the owner completion slot.
    pub(crate) unsafe fn take_owner_completion(
        &self,
        token: IoToken,
    ) -> Option<Result<CompletionKind, IoError>> {
        // SAFETY: takes the shard's own `owner_completion` slot; exclusive access
        // is the caller contract above.
        let completion = unsafe { &mut *self.owner_completion.get() };
        if completion
            .as_ref()
            .is_some_and(|(current, _)| *current == token)
        {
            let result = completion.take().expect("owner completion was present").1;
            // The result left this state; the token's cpu-side slot holds
            // nothing pending (delivery took the waker and the pending task),
            // so its index is releasable. The live-slot guard inside makes
            // this a no-op when a later path already released the slot.
            // SAFETY: owning thread per this method's contract.
            unsafe { self.release_consumed_slot(token) };
            Some(result)
        } else {
            None
        }
    }

    /// Retain an owner completion the task poll did not consume.
    ///
    /// A completion is delivered to a task by polling it once; if that poll
    /// did not reach the future awaiting the token (for example the task was
    /// in a timer wait while the read completed, or the wrapper future
    /// short-circuited on another branch), dropping the result would lose the
    /// data and the next poll of the owning future would wait forever. The
    /// result stays in the token's cpu slot so the next poll finds it through
    /// `take_completed`; the caller reschedules the task to guarantee that
    /// poll happens.
    ///
    /// Returns `None` when the poll consumed the completion, and
    /// `Some(waker)` when the result was parked — the waker is the one the
    /// awaiting future registered at its last poll, so waking it re-arms any
    /// wrapper (e.g. a `FuturesUnordered` task) that must re-poll the inner
    /// future before the parked result can be taken.
    ///
    /// # Safety
    ///
    /// The caller must run on the owning shard while no completion consumer is
    /// active.
    pub(crate) unsafe fn park_owner_completion(&self) -> Option<Option<Waker>> {
        // SAFETY: takes the shard's own `owner_completion` slot; exclusive access
        // is the caller contract above.
        let completion = unsafe { &mut *self.owner_completion.get() };
        let (token, result) = completion.take()?;
        // SAFETY: same owning-thread exclusive access; the token is this shard's
        // and its slot is where the awaiting future looks next.
        unsafe { self.insert_completed(token, result) };
        // SAFETY: same live shard-local token; the delivery path kept the
        // pending waker in the slot so it can be woken here.
        Some(unsafe { self.take_waker(token) })
    }

    /// # Safety
    ///
    /// The caller must run on the owning shard while no completion consumer is
    /// active.
    pub(crate) unsafe fn clear_owner_completion(&self) {
        // SAFETY: clears the shard's own `owner_completion` slot; exclusive access
        // is the caller contract above.
        if let Some((token, _)) = unsafe { &mut *self.owner_completion.get() }.take() {
            // A stale wake drops the result unconsumed; the token's slot
            // is dead either way, so its index stays reusable. Without
            // this release a cancelled task racing its completion would
            // pin one slot forever.
            // SAFETY: owning thread per this method's contract.
            unsafe { self.release_consumed_slot(token) };
        }
    }

    /// Ensure vec is large enough for the given index (grows by 64-slot chunks).
    ///
    /// # Safety
    ///
    /// The caller must have exclusive access to the shard-local vector through
    /// the owning CPU thread.
    #[inline(always)]
    unsafe fn ensure_capacity<T: Default>(vec: &mut Vec<T>, idx: usize) {
        if idx >= vec.len() {
            // Round up to next multiple of 64 for amortized O(1) growth
            let new_len = (idx + 64) & !(64 - 1);
            vec.resize_with(new_len, T::default);
        }
    }

    /// # Safety
    ///
    /// Callers must be running on the owning CPU thread with exclusive
    /// shard-local access to `slots`.
    #[inline(always)]
    unsafe fn prepare_slot(slots: &mut Vec<IoSlot>, token: IoToken) -> &mut IoSlot {
        let idx = token.slot_index();
        Self::ensure_capacity(slots, idx);
        // SAFETY: ensure_capacity guarantees idx is in-bounds.
        let slot = unsafe { slots.get_unchecked_mut(idx) };
        if slot.token_id != token.id() {
            slot.token_id = token.id();
            slot.waker = None;
            slot.completed = None;
            slot.pending_task = None;
            slot.discarded = false;
        }
        slot
    }

    /// # Safety
    ///
    /// Callers must be running on the owning CPU thread with exclusive
    /// shard-local access to `slots`.
    #[inline(always)]
    unsafe fn live_slot(slots: &mut [IoSlot], token: IoToken) -> Option<&mut IoSlot> {
        let idx = token.slot_index();
        let slot = slots.get_mut(idx)?;
        if slot.token_id == token.id() {
            Some(slot)
        } else {
            None
        }
    }

    /// Stores the waker for a pending I/O token.
    ///
    /// # Safety
    ///
    /// `token` must refer to a live operation owned by this `CpuIoState`, and
    /// callers must ensure slot reuse cannot race with this store.
    #[inline(always)]
    pub unsafe fn store_waker(&self, token: IoToken, waker: &Waker) {
        let slots = &mut *self.io_slots.get();
        // SAFETY: This method is only called by the owning CPU thread.
        let slot = unsafe { Self::prepare_slot(slots, token) };
        match &mut slot.waker {
            Some(existing) if existing.will_wake(waker) => {}
            slot => *slot = Some(waker.clone()),
        }
    }

    /// Store the waker and pending task for a token with one slot lookup.
    ///
    /// # Safety
    ///
    /// `token` must refer to a live operation owned by this `CpuIoState`, and
    /// callers must ensure slot reuse cannot race with this store.
    #[inline(always)]
    pub unsafe fn store_waker_and_pending_task(
        &self,
        token: IoToken,
        waker: &Waker,
        task_id: Option<crate::waker::TaskId>,
    ) {
        let slots = &mut *self.io_slots.get();
        // SAFETY: This method is only called by the owning CPU thread.
        let slot = unsafe { Self::prepare_slot(slots, token) };
        match &mut slot.waker {
            Some(existing) if existing.will_wake(waker) => {}
            entry => *entry = Some(waker.clone()),
        }
        if let Some(task_id) = task_id {
            if slot.pending_task != Some(task_id) {
                slot.pending_task = Some(task_id);
            }
        }
    }

    /// Removes and returns the waker for a pending I/O token.
    ///
    /// # Safety
    ///
    /// `token` must refer to a live operation owned by this `CpuIoState`, and
    /// callers must ensure the slot has not been released for reuse.
    #[inline(always)]
    pub unsafe fn take_waker(&self, token: IoToken) -> Option<Waker> {
        let slots = &mut *self.io_slots.get();
        // SAFETY: `live_slot` wants the owning thread with exclusive `slots`, which
        // is this method's contract; `token` is live for the same reason.
        unsafe { Self::live_slot(slots, token) }?.waker.take()
    }

    /// Stores the completion result for a token.
    ///
    /// # Safety
    ///
    /// `token` must refer to a live operation owned by this `CpuIoState`, and
    /// only one completion may be stored for a token before it is consumed.
    #[inline(always)]
    pub unsafe fn insert_completed(&self, token: IoToken, result: Result<CompletionKind, IoError>) {
        let slots = &mut *self.io_slots.get();
        // SAFETY: `prepare_slot` wants the owning thread with exclusive `slots`,
        // which is this method's contract.
        let slot = unsafe { Self::prepare_slot(slots, token) };
        slot.completed = Some(result);
    }

    /// Removes and returns the completion result for a token.
    ///
    /// Consuming a completion also releases the slot: the result has left the
    /// table and no future poll of this token can observe slot state again.
    /// The release keeps `CpuIoState::io_slots` bounded by peak in-flight
    /// operations instead of cumulative operations (ledger #45).
    ///
    /// # Safety
    ///
    /// `token` must refer to a live operation owned by this `CpuIoState`, and
    /// callers must ensure the token has not been recycled.
    #[inline(always)]
    pub unsafe fn take_completed(&self, token: IoToken) -> Option<Result<CompletionKind, IoError>> {
        let slots = &mut *self.io_slots.get();
        // SAFETY: as in `take_waker` — owning thread, exclusive `slots`, live token.
        let slot = unsafe { Self::live_slot(slots, token) }?;
        let completed = slot.completed.take()?;
        // The completion left the slot; the remaining fields are dead state
        // (the waker was taken at delivery, so this cannot drop a live wake).
        slot.token_id = 0;
        slot.waker = None;
        slot.pending_task = None;
        slot.discarded = false;
        // The backend may now reissue the index under a new generation.
        self.io_backend.recycle_io_slot(token);
        Some(completed)
    }

    /// Returns whether a token has a stored completion.
    ///
    /// # Safety
    ///
    /// `token` must refer to a live operation owned by this `CpuIoState`, and
    /// callers must ensure the token has not been recycled.
    #[inline(always)]
    pub unsafe fn has_completed(&self, token: IoToken) -> bool {
        let slots = &mut *self.io_slots.get();
        // SAFETY: as in `take_waker` — owning thread, exclusive `slots`, live token.
        unsafe { Self::live_slot(slots, token) }
            .and_then(|slot| slot.completed.as_ref())
            .is_some()
    }

    /// Removes and returns the task waiting on a pending I/O token.
    ///
    /// # Safety
    ///
    /// `token` must refer to a live operation owned by this `CpuIoState`, and
    /// callers must ensure the token has not been recycled.
    #[inline(always)]
    pub unsafe fn take_pending_task(&self, token: IoToken) -> Option<crate::waker::TaskId> {
        let slots = &mut *self.io_slots.get();
        // SAFETY: as in `take_waker` — owning thread, exclusive `slots`, live token.
        unsafe { Self::live_slot(slots, token) }?
            .pending_task
            .take()
    }

    /// Store a completion result and take the current waker in one slot lookup.
    ///
    /// # Safety
    ///
    /// Must be called from the owning CPU thread. The token must refer to a
    /// live slot owned by this `CpuIoState`.
    #[inline(always)]
    pub unsafe fn insert_completed_and_take_waker(
        &self,
        token: IoToken,
        result: Result<CompletionKind, IoError>,
    ) -> Option<Waker> {
        let slots = &mut *self.io_slots.get();
        // SAFETY: This method is only called by the owning CPU thread.
        let slot = unsafe { Self::prepare_slot(slots, token) };
        slot.completed = Some(result);
        slot.waker.take()
    }

    /// Mark an operation as abandoned while retaining its slot until the
    /// backend publishes terminal completion. The completion handler then
    /// drops the result and clears the slot instead of resurrecting it.
    /// # Safety
    ///
    /// The caller must own the shard and keep the token slot reserved until
    /// the backend reports terminal completion.
    pub(crate) unsafe fn cancel_and_discard(&self, token: IoToken) {
        // A token whose backend generation ledger no longer names it is
        // dead: its slot was already consumed and the index already
        // returned to the recycle pool (ledger #45). A late drop — off-shard
        // `CancelIoToken` racing the owner's consumption, or a second drop
        // path — must be a no-op here. Without this check the trailing
        // `prepare_slot` below would stamp the dead identity back into the
        // (already zeroed, so the slot-local stale check cannot see it)
        // slot, and that residue later trips the parking poll's
        // `recycle_unprepared_slot` assertion when the index is reissued
        // to an operation that never prepares a cpu-side slot.
        // The backend generation ledger is the single source of truth for
        // liveness; the cpu-side slot cannot distinguish "never prepared"
        // from "already released".
        if !self.io_backend.is_live_iotoken(token) {
            return;
        }
        let idx = token.slot_index();
        // SAFETY: the contract above says the caller owns the shard, so this thread
        // has exclusive `slots` access.
        let slots = &mut *self.io_slots.get();

        // 1. Stale token check:
        // If idx is within slots bounds, and the slot is active (token_id != 0)
        // but belongs to a different token generation (token_id != token.id()),
        // this token is STALE! Do NOT touch the slot, and do NOT touch the backend.
        if idx < slots.len() && slots[idx].token_id != 0 && slots[idx].token_id != token.id() {
            return;
        }

        let has_terminal = self.io_backend.has_terminal_completion(token);
        // If the slot is live and already holds a completion, or if the backend
        // already holds a terminal completion for it (e.g. a multishot terminal CQE
        // that arrived before the stream was dropped), no future terminal CQE will
        // arrive for this operation. Clear the slot, purge any multishot queue,
        // and recycle the index immediately.
        // SAFETY: the caller owns the shard, so this thread has exclusive `slots` access.
        if let Some(slot) = unsafe { Self::live_slot(slots, token) } {
            if slot.completed.is_some() || has_terminal {
                self.io_backend.discard_multishot_recv_queue(token);
                slot.token_id = 0;
                slot.waker = None;
                slot.completed = None;
                slot.pending_task = None;
                slot.discarded = false;
                // Terminal without a future CQE: release quarantined leases
                // bound to this token now (see `clear_slot`).
                crate::lease::confirm_terminal_token(token);
                self.io_backend.recycle_io_slot(token);
                return;
            }
        } else if has_terminal {
            self.io_backend.discard_multishot_recv_queue(token);
            crate::lease::confirm_terminal_token(token);
            self.io_backend.recycle_io_slot(token);
            return;
        }

        // Operation is still in-flight in the kernel backend.
        let cancel_requested = self.io_backend.cancel(token);
        self.io_backend.discard_multishot_recv_queue(token);

        // For readiness backends (mio/epoll/kqueue), cancel() deregisters/retires the op synchronously,
        // and NO CQE/completion is ever published for this token.
        // Therefore, if cancel succeeded on a non-completion backend, the op is retired immediately.
        // We must recycle the slot index immediately instead of leaving it marked `discarded = true`
        // waiting for a terminal CQE that will never arrive.
        if !self.io_backend.uses_completion_io() && cancel_requested {
            // SAFETY: slots is exclusive to this CpuCore thread.
            if let Some(slot) = unsafe { Self::live_slot(slots, token) } {
                slot.token_id = 0;
                slot.waker = None;
                slot.completed = None;
                slot.pending_task = None;
                slot.discarded = false;
            }
            // Readiness backend retired the op synchronously: no terminal
            // CQE will arrive, so quarantined leases are releasable now.
            crate::lease::confirm_terminal_token(token);
            self.io_backend.recycle_io_slot(token);
            return;
        }

        // Even if the future was dropped before its first poll (so `live_slot` was None),
        // prepare the slot so it is marked `discarded = true`. When the late CQE arrives,
        // `take_discarded` reclaims the completion result and recycles the slot rather
        // than leaking the buffer and token index permanently.
        // SAFETY: caller owns the shard-local state on the worker thread, granting exclusive access to `slots`.
        let slot = unsafe { Self::prepare_slot(slots, token) };
        slot.waker = None;
        slot.pending_task = None;
        slot.completed = None;
        // Retain the discard marker until a terminal CQE arrives.
        slot.discarded = true;
    }

    /// Consume a terminal completion for an abandoned operation.
    ///
    /// Consuming the terminal completion is also the release point: the
    /// backend published the last event for this token, so its slot index may
    /// be recycled (ledger #45).
    ///
    /// # Safety
    ///
    /// The caller must own the shard and call this only after terminal
    /// completion for the token has been observed.
    #[allow(dead_code)]
    pub(crate) unsafe fn take_discarded(&self, token: IoToken) -> bool {
        let slots = &mut *self.io_slots.get();
        // SAFETY: as above — the caller owns the shard, so `slots` is exclusively held.
        let Some(slot) = (unsafe { Self::live_slot(slots, token) }) else {
            return false;
        };
        if !slot.discarded {
            return false;
        }
        slot.token_id = 0;
        slot.waker = None;
        slot.completed = None;
        slot.pending_task = None;
        slot.discarded = false;
        // Terminal completion consumed for an abandoned op: release any
        // quarantined lease bound to this token (same thread-local scan
        // rationale as `clear_slot`).
        crate::lease::confirm_terminal_token(token);
        // SAFETY: owning thread per this method's contract.
        self.io_backend.recycle_io_slot(token);
        true
    }

    /// Clear the per-token slot in one lookup.
    ///
    /// Clearing is the release point for callers that have just consumed the
    /// slot's completion (`poll_readiness`'s readiness-consumed path): the
    /// cleared index is handed back to the backend's recycle pool.
    ///
    /// # Safety
    ///
    /// Must be called from the owning CPU thread. The token must refer to a
    /// live slot owned by this `CpuIoState`.
    #[inline(always)]
    pub unsafe fn clear_slot(&self, token: IoToken) {
        let slots = &mut *self.io_slots.get();
        // SAFETY: as above — the caller owns the shard, so `slots` is exclusively held.
        let Some(slot) = (unsafe { Self::live_slot(slots, token) }) else {
            return;
        };
        slot.token_id = 0;
        slot.waker = None;
        slot.completed = None;
        slot.pending_task = None;
        slot.discarded = false;
        // The token reached terminal completion and its slot is released:
        // any lease quarantined under this token (abandoned while submitted)
        // becomes reclaimable at the next event-loop boundary. Two
        // thread-local scans over an empty quarantine in the common case —
        // no locks, atomics, or cross-core traffic (architecture audit).
        crate::lease::confirm_terminal_token(token);
        // SAFETY: owning thread per this method's contract.
        self.io_backend.recycle_io_slot(token);
    }

    /// Release a fully consumed slot back to the backend's recycle pool.
    ///
    /// A slot enters the pool only after its completion has been consumed or
    /// dropped and its waker/pending-task state is gone, so a reissued index
    /// can never carry data for the token that released it. The zeroed
    /// `token_id` doubles as the double-release guard: a second release for
    /// the same token fails the `live_slot` match and no-ops.
    ///
    /// # Safety
    ///
    /// The caller must run on the owning CPU thread with exclusive shard-local
    /// access to `slots`.
    #[inline(always)]
    unsafe fn release_consumed_slot(&self, token: IoToken) {
        if token.id() == 0 {
            // The degenerate all-zero identity (stale CQE reconstruction for
            // an already-retired backend slot) never owned a cpu-side slot.
            return;
        }
        let slots = &mut *self.io_slots.get();
        // SAFETY: the caller owns the shard, so `slots` is exclusively held.
        let Some(slot) = (unsafe { Self::live_slot(slots, token) }) else {
            return;
        };
        slot.token_id = 0;
        slot.waker = None;
        slot.completed = None;
        slot.pending_task = None;
        slot.discarded = false;
        // SAFETY: owning thread per this method's contract.
        self.io_backend.recycle_io_slot(token);
    }

    /// Release a token whose cpu-side slot was never prepared.
    ///
    /// Backend-internal tokens (the shard parking poll) never store a waker,
    /// completion, or pending task, so their cpu-side entry is untouched state
    /// with `token_id == 0`. There is nothing to clear; only the index is
    /// returned to the backend's recycle pool.
    ///
    /// # Safety
    ///
    /// The caller must run on the owning CPU thread, and `token` must name an
    /// operation whose slot was never prepared on this `CpuIoState`.
    // The only caller is the io_uring fused drain's parking-poll branch, so
    // this is dead code on other backends.
    #[cfg(all(target_os = "linux", io_backend = "io_uring"))]
    pub(crate) unsafe fn recycle_unprepared_slot(&self, token: IoToken) {
        debug_assert_ne!(token.id(), 0);
        let idx = token.slot_index();
        let slots = &mut *self.io_slots.get();
        if idx < slots.len() {
            debug_assert_eq!(
                slots[idx].token_id, 0,
                "recycle_unprepared_slot on a prepared slot"
            );
        }
        self.io_backend.recycle_io_slot(token);
    }
}

impl Drop for CpuIoState {
    fn drop(&mut self) {
        // SAFETY: Drop has exclusive access to CpuIoState; no worker can access
        // these UnsafeCell-backed vectors after the owner is being dropped.
        unsafe {
            // Vec::clear is O(n) but fast — just sets len to 0,
            // dropping all remaining values.
            (*self.io_slots.get()).clear();
        }
    }
}

thread_local! {
    /// Thread-local raw pointer to the current CPU's IoState.
    /// Zero-cost access — no Arc clone, no Mutex, no atomic.
    static CURRENT_IO_STATE: std::cell::Cell<*const CpuIoState> = const { std::cell::Cell::new(ptr::null()) };
    static CURRENT_TIMER_WHEEL: std::cell::Cell<*mut TimerWheel> = const { std::cell::Cell::new(ptr::null_mut()) };
    /// Outbox that routes timer cancels to this shard when a `SleepFuture`
    /// registered here is dropped on a foreign thread (the wheel itself is
    /// only reachable from the owning thread). See `cancel_timer_waker`.
    static CURRENT_TIMER_CANCEL_OUTBOX: RefCell<Option<TimerCancelOutbox>> =
        const { RefCell::new(None) };
    /// Thread-local current TaskId, set before polling each task.
    /// Used by IoFuture to register for inline completion.
    static CURRENT_TASK_ID: std::cell::Cell<Option<crate::waker::TaskId>> =
        const { std::cell::Cell::new(None) };
    /// The shard currently installed on this thread, if any.
    static CURRENT_CORE_ID: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Cross-thread cancel route for timers registered on a shard's wheel.
///
/// A `SleepFuture` dropped off its owning shard cannot touch that shard's
/// wheel, so its drop invokes this closure instead: it posts a bounded
/// [`crate::multicore::CoreMessage::CancelTimer`] to the owning shard's inbox
/// (the same owner-routing shape as `CoreMessage::CancelIoToken`).
pub(crate) type TimerCancelOutbox = std::sync::Arc<dyn Fn(crate::timer::TimerId) + Send + Sync>;

/// Scoped installation for all runtime TLS state.
///
/// The guard restores the complete previous context on normal return, panic,
/// and nesting. It deliberately owns no reference to the installed state: the
/// raw pointers are used only while the caller keeps the owner alive.
#[doc(hidden)]
pub struct RuntimeContextGuard {
    previous_io: *const CpuIoState,
    previous_timer: *mut TimerWheel,
    previous_outbox: Option<TimerCancelOutbox>,
    previous_task: Option<crate::waker::TaskId>,
    previous_core: Option<usize>,
}

impl RuntimeContextGuard {
    /// # Safety
    /// `io_state` and `timer_wheel` must outlive the returned guard. Callers
    /// must keep both owners on this thread until the guard is dropped.
    pub unsafe fn enter(
        io_state: &CpuIoState,
        timer_wheel: &mut TimerWheel,
        core_id: Option<usize>,
        timer_cancel_outbox: Option<TimerCancelOutbox>,
    ) -> Self {
        let previous_io = CURRENT_IO_STATE.with(|cell| cell.replace(io_state));
        let previous_timer = CURRENT_TIMER_WHEEL.with(|cell| cell.replace(timer_wheel));
        let previous_outbox =
            CURRENT_TIMER_CANCEL_OUTBOX.with(|cell| cell.replace(timer_cancel_outbox));
        let previous_task = CURRENT_TASK_ID.with(|cell| cell.replace(None));
        let previous_core = CURRENT_CORE_ID.with(|cell| cell.replace(core_id));
        Self {
            previous_io,
            previous_timer,
            previous_outbox,
            previous_task,
            previous_core,
        }
    }
}

impl Drop for RuntimeContextGuard {
    fn drop(&mut self) {
        CURRENT_CORE_ID.with(|cell| cell.set(self.previous_core));
        CURRENT_TASK_ID.with(|cell| cell.set(self.previous_task));
        CURRENT_TIMER_CANCEL_OUTBOX.with(|cell| cell.replace(self.previous_outbox.take()));
        CURRENT_TIMER_WHEEL.with(|cell| cell.set(self.previous_timer));
        CURRENT_IO_STATE.with(|cell| cell.set(self.previous_io));
    }
}

/// Executes `f` with the current shard I/O state.
///
/// The higher-ranked closure prevents safe code from returning a reference to
/// stack-owned runtime state.
///
/// ```compile_fail
/// let escaped = rust_miniss::cpu::with_io_state(|state| state);
/// let _ = escaped.io_backend.pending_submission_count();
/// ```
#[inline(always)]
pub fn with_io_state<R>(f: impl for<'a> FnOnce(&'a CpuIoState) -> R) -> R {
    CURRENT_IO_STATE.with(|cell| {
        let ptr = cell.get();
        assert!(
            !ptr.is_null(),
            "I/O operation attempted outside of a miniss runtime thread"
        );
        // SAFETY: RuntimeContextGuard installs this pointer only while its
        // owner is alive, and the borrow cannot escape `f`.
        f(unsafe { &*ptr })
    })
}

/// Executes `f` with the current shard I/O state when one is installed.
#[inline(always)]
pub fn try_with_io_state<R>(f: impl for<'a> FnOnce(&'a CpuIoState) -> R) -> Option<R> {
    CURRENT_IO_STATE.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            None
        } else {
            // SAFETY: see with_io_state.
            Some(f(unsafe { &*ptr }))
        }
    })
}

/// Returns the installed state for unsafe internals that already prove their
/// execution is confined to the owning shard turn.
///
/// # Safety
/// The caller must not retain the reference past the active
/// `RuntimeContextGuard`, nor access it from another thread.
#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
pub(crate) unsafe fn current_io_state_unchecked() -> &'static CpuIoState {
    CURRENT_IO_STATE.with(|cell| {
        let ptr = cell.get();
        assert!(
            !ptr.is_null(),
            "I/O operation attempted outside miniss runtime"
        );
        // SAFETY: upheld by the caller's contract above.
        unsafe { &*ptr }
    })
}

/// Get the current task ID (set before polling each task).
#[inline(always)]
pub fn current_task_id() -> Option<crate::waker::TaskId> {
    CURRENT_TASK_ID.with(|cell| cell.get())
}

/// Set the current task ID for inline completion registration.
///
/// SAFETY: Does NOT touch CURRENT_IO_STATE. That's set once by the core
/// event loop and must remain valid for all task polling. A previous bug
/// cleared it here, which caused every I/O op to panic with a null pointer.
#[inline(always)]
pub(crate) fn set_current_task_id(id: Option<crate::waker::TaskId>) {
    CURRENT_TASK_ID.with(|cell| cell.set(id));
}

pub(crate) fn current_core_id() -> Option<usize> {
    CURRENT_CORE_ID.with(std::cell::Cell::get)
}

fn with_current_timer<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut TimerWheel) -> R,
{
    CURRENT_TIMER_WHEEL.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            None
        } else {
            // SAFETY: The pointer is only set while the owning runtime thread is active
            // and no other mutable references exist. Access is confined to that thread.
            Some(f(unsafe { &mut *ptr }))
        }
    })
}

pub(crate) fn register_timer_waker(at: Instant, waker: &Waker) -> Option<TimerId> {
    with_current_timer(|wheel| wheel.schedule(at, waker))
}

pub(crate) fn cancel_timer_waker(id: TimerId) -> bool {
    with_current_timer(|wheel| wheel.cancel(id)).unwrap_or(false)
}

/// Returns the installed cross-thread timer-cancel route, if any. A
/// `SleepFuture` clones this at registration time so its drop can reach the
/// owning shard even from a foreign thread.
pub(crate) fn timer_cancel_outbox() -> Option<TimerCancelOutbox> {
    CURRENT_TIMER_CANCEL_OUTBOX.with(|cell| cell.borrow().clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    static_assertions::assert_not_impl_any!(CpuIoState: Send, Sync);
    use crate::io::{CompletionKind, IoError, IoProvider, Op};
    use std::task::Poll;

    struct DummyProvider;

    impl IoProvider for DummyProvider {
        type Completion = (IoToken, Result<CompletionKind, IoError>);

        fn submit(&self, _op: Op) -> Result<IoToken, IoError> {
            Ok(IoToken::from_id(1))
        }

        fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
            Poll::Pending
        }
    }

    #[test]
    fn cpu_io_slots_do_not_alias_different_token_generations() {
        let state = CpuIoState {
            io_backend: Box::new(DummyProvider),
            io_slots: Default::default(),
            owner_completions: Default::default(),
            owner_completion: Default::default(),
            _local: std::marker::PhantomData,
        };
        let old = IoToken::from_id((1u64 << 32) | 7);
        let new = IoToken::from_id((2u64 << 32) | 7);

        // SAFETY: The test owns this CpuIoState and never shares it across
        // threads, matching the runtime's shard-local access contract.
        unsafe {
            state.insert_completed(old, Ok(CompletionKind::Nop));
            assert!(state.has_completed(old));
            assert!(!state.has_completed(new));

            state.insert_completed(new, Ok(CompletionKind::Nop));
            assert!(!state.has_completed(old));
            assert!(state.has_completed(new));

            state.clear_slot(old);
            assert!(state.has_completed(new));
            assert!(state.take_completed(new).is_some());
        }
    }

    #[test]
    fn owner_completion_is_delivered_once_and_cleared_for_stale_tasks() {
        let state = CpuIoState::default();
        let task = crate::waker::TaskId::from_key(crate::waker::TaskKey::new(1, 2, 3, 4));
        let token = IoToken::from_id(19);

        // SAFETY: this test keeps the shard-local state on one thread.
        unsafe {
            state.push_owner_completion(task, token, Ok(CompletionKind::Nop));
            let mut queued = Vec::new();
            state.swap_owner_completions(&mut queued);
            assert_eq!(queued.len(), 1);
            let completion = queued.pop().expect("queued owner completion");
            assert_eq!(completion.task_id, task);
            state.set_owner_completion(completion.token, completion.result);
            assert!(matches!(
                state.take_owner_completion(token),
                Some(Ok(CompletionKind::Nop))
            ));
            assert!(state.take_owner_completion(token).is_none());

            state.set_owner_completion(token, Ok(CompletionKind::Nop));
            state.clear_owner_completion();
            assert!(state.take_owner_completion(token).is_none());
        }
    }

    #[test]
    fn abandoned_slot_discards_late_completion_even_when_cancel_request_is_rejected() {
        // Seeded on the recording provider so the identity is live in its
        // generation ledger (its `cancel` is the trait default, i.e.
        // rejected) and the discard-marker fall-through is exercised on
        // every host backend shape. The previous hand-minted identity on
        // the real default backend only worked because the ledger had no
        // entry for it — and `cancel_and_discard` now (correctly) no-ops
        // on identities the ledger has already released.
        let (state, _recycled) = recording_state();
        let token = packed(1, 23);
        // SAFETY: the test owns this shard-local state.
        unsafe {
            let waker = futures::task::noop_waker();
            state.store_waker(token, &waker);
            state.cancel_and_discard(token);
            assert!(state.take_discarded(token));
            assert!(!state.has_completed(token));
        }
    }

    #[test]
    fn runtime_context_guard_restores_timer_task_and_core_on_nesting() {
        let outer_io = CpuIoState::default();
        let mut outer_timer = TimerWheel::default();
        // SAFETY: both owners live until their matching guards are dropped.
        let outer =
            unsafe { RuntimeContextGuard::enter(&outer_io, &mut outer_timer, Some(7), None) };
        set_current_task_id(Some(crate::waker::TaskId(11)));
        let outer_ptr = with_io_state(|state| state as *const _);
        let waker = futures::task::noop_waker();
        let timer = register_timer_waker(Instant::now(), &waker).expect("outer timer");

        let inner_io = CpuIoState::default();
        let mut inner_timer = TimerWheel::default();
        // SAFETY: both owners live until their matching guards are dropped.
        let inner =
            unsafe { RuntimeContextGuard::enter(&inner_io, &mut inner_timer, Some(8), None) };
        set_current_task_id(Some(crate::waker::TaskId(12)));
        assert_eq!(current_core_id(), Some(8));
        assert_eq!(current_task_id(), Some(crate::waker::TaskId(12)));
        assert_ne!(outer_ptr, with_io_state(|state| state as *const _));

        drop(inner);
        assert_eq!(current_core_id(), Some(7));
        assert_eq!(current_task_id(), Some(crate::waker::TaskId(11)));
        assert_eq!(outer_ptr, with_io_state(|state| state as *const _));
        assert!(cancel_timer_waker(timer));

        drop(outer);
        assert!(try_with_io_state(|_| ()).is_none());
        assert_eq!(current_core_id(), None);
        assert_eq!(current_task_id(), None);
    }

    /// Records `recycle_io_slot` notifications so tests can assert the exact
    /// release discipline behind ledger #45.
    ///
    /// `released: (slot_index, generation)` mirrors the real backends'
    /// generation ledger: `recycle_io_slot` zeroes that entry, so an
    /// identity whose generation the ledger no longer names is dead.
    /// `is_live_iotoken` derives from it the same way the real backends do.
    struct RecordingProvider {
        recycled: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        released: std::rc::Rc<std::cell::RefCell<Vec<(usize, u32)>>>,
    }

    impl IoProvider for RecordingProvider {
        type Completion = (IoToken, Result<CompletionKind, IoError>);

        fn submit(&self, _op: Op) -> Result<IoToken, IoError> {
            Ok(IoToken::from_id(1))
        }

        fn uses_completion_io(&self) -> bool {
            true
        }

        fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
            Poll::Pending
        }

        fn recycle_io_slot(&self, token: IoToken) {
            self.released
                .borrow_mut()
                .push((token.slot_index(), token.generation()));
            self.recycled.borrow_mut().push(token.id());
        }

        fn is_live_iotoken(&self, token: IoToken) -> bool {
            !self
                .released
                .borrow()
                .contains(&(token.slot_index(), token.generation()))
        }
    }

    fn recording_state() -> (CpuIoState, std::rc::Rc<std::cell::RefCell<Vec<u64>>>) {
        let recycled = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let state = test_io_state(RecordingProvider {
            recycled: std::rc::Rc::clone(&recycled),
            released: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
        });
        (state, recycled)
    }

    fn packed(generation: u32, slot: usize) -> IoToken {
        IoToken::from_id(((generation as u64) << 32) | slot as u64)
    }

    #[test]
    fn consumed_completion_releases_slot_exactly_once() {
        let (state, recycled) = recording_state();
        let token = packed(1, 5);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(token, &waker);
            assert!(recycled.borrow().is_empty(), "store must not release");

            state.insert_completed(token, Ok(CompletionKind::Nop));
            assert!(recycled.borrow().is_empty(), "delivery must not release");

            assert!(state.take_completed(token).is_some());
            assert_eq!(*recycled.borrow(), vec![token.id()], "consumption releases");

            assert!(state.take_completed(token).is_none());
            assert_eq!(
                *recycled.borrow(),
                vec![token.id()],
                "a released slot must not release again"
            );
            state.clear_slot(token);
            assert_eq!(
                *recycled.borrow(),
                vec![token.id()],
                "clear after release must be a no-op"
            );
        }
    }

    #[test]
    fn clear_slot_releases_only_when_the_slot_is_live() {
        let (state, recycled) = recording_state();
        let token = packed(3, 9);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(token, &waker);
            state.clear_slot(token);
            assert_eq!(*recycled.borrow(), vec![token.id()]);
            state.clear_slot(token);
            assert_eq!(*recycled.borrow(), vec![token.id()], "no double release");
        }
    }

    #[test]
    fn owner_completion_consumption_releases_the_slot() {
        let (state, recycled) = recording_state();
        let token = packed(1, 2);
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            // Production delivery requires `take_pending_task`, whose live-slot
            // check guarantees the future polled first; mirror that here.
            let waker = futures::task::noop_waker();
            state.store_waker_and_pending_task(token, &waker, Some(crate::waker::TaskId(3)));
            // `set_owner_completion` is the delivery step the owner drain
            // performs after swapping the owner completion batch.
            state.set_owner_completion(token, Ok(CompletionKind::Nop));
            assert!(state.take_owner_completion(token).is_some());
            assert_eq!(*recycled.borrow(), vec![token.id()]);
            assert!(state.take_owner_completion(token).is_none());
            assert_eq!(*recycled.borrow(), vec![token.id()]);

            // The stale-wake drop path (delivery raced task cancellation) also
            // releases: the result is dropped unconsumed against a live slot.
            let stale = packed(1, 3);
            let waker = futures::task::noop_waker();
            state.store_waker_and_pending_task(stale, &waker, Some(crate::waker::TaskId(4)));
            state.set_owner_completion(stale, Ok(CompletionKind::Nop));
            state.clear_owner_completion();
            assert_eq!(*recycled.borrow(), vec![token.id(), stale.id()]);
            state.clear_owner_completion();
            assert_eq!(recycled.borrow().len(), 2, "no double release");
        }
    }

    #[test]
    fn abandoned_slot_releases_at_terminal_completion() {
        let (state, recycled) = recording_state();
        let token = packed(2, 4);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(token, &waker);
            state.cancel_and_discard(token);
            assert!(
                recycled.borrow().is_empty(),
                "abandonment must retain the slot until the terminal CQE"
            );
            assert!(state.take_discarded(token));
            assert_eq!(*recycled.borrow(), vec![token.id()]);
            assert!(!state.take_discarded(token));
            assert_eq!(*recycled.borrow(), vec![token.id()]);
        }
    }

    #[test]
    fn unpolled_future_drop_prepares_slot_and_discards_late_completion() {
        let (state, recycled) = recording_state();
        let token = packed(3, 5);
        // SAFETY: the test owns this shard-local state on one thread.
        // Drop before first poll: store_waker was never called.
        unsafe {
            state.cancel_and_discard(token);
            assert!(
                recycled.borrow().is_empty(),
                "abandonment before poll must retain the slot until the terminal CQE"
            );
            assert!(
                state.take_discarded(token),
                "terminal CQE must be caught by take_discarded even if unpolled"
            );
            assert_eq!(*recycled.borrow(), vec![token.id()]);
            assert!(!state.take_discarded(token));
        }
    }

    /// Mechanism probe (VM parallel `test_protocols` failure, 2026-12-13):
    /// a token whose completion was already consumed and whose slot index
    /// was already returned to the backend recycle pool can still reach
    /// `cancel_and_discard` late (off-shard `CancelIoToken` racing the
    /// owner's consumption, or a second drop path). The slot is already
    /// zeroed, so the stale check (`token_id != 0`) does not fire, and the
    /// trailing `prepare_slot` stamps the *dead* identity back into the
    /// slot with `discarded = true`. When that index is later reissued to
    /// the parking poll — which by design never prepares a cpu-side slot —
    /// its fused-drain recycle trips `recycle_unprepared_slot`'s
    /// `token_id == 0` assertion on the residue. Semantics mapping:
    /// source = backend generation ledger (released ⇒ dead); miniss
    /// semantics = a dead identity must be a no-op at every cpu-side entry
    /// point; pin = this test fails if the dead-token guard is removed.
    #[test]
    fn cancelled_dead_token_does_not_restamp_released_slot() {
        let (state, recycled) = recording_state();
        let dead = packed(5, 1);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(dead, &waker);
            state.insert_completed(dead, Ok(CompletionKind::Nop));
            assert!(state.take_completed(dead).is_some());
            assert_eq!(
                *recycled.borrow(),
                vec![dead.id()],
                "consumption releases the slot exactly once"
            );
            // Late cancel for the already-released identity.
            state.cancel_and_discard(dead);
            let slots = &*state.io_slots.get();
            assert_eq!(
                slots[dead.slot_index()].token_id,
                0,
                "a released identity must not be stamped back into its slot"
            );
            assert_eq!(
                *recycled.borrow(),
                vec![dead.id()],
                "a dead-token cancel must not release the slot again"
            );
            assert!(!state.take_discarded(dead));
        }
    }

    #[test]
    fn cancel_and_discard_on_already_completed_slot_recycles_immediately() {
        let (state, recycled) = recording_state();
        let token = packed(1, 9);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(token, &waker);
            state.insert_completed(token, Ok(CompletionKind::Nop));
            assert!(recycled.borrow().is_empty());
            // Drop future when completion already arrived in slot:
            state.cancel_and_discard(token);
            assert_eq!(
                *recycled.borrow(),
                vec![token.id()],
                "already-completed slot must be recycled immediately on cancel_and_discard"
            );
            assert!(!state.take_discarded(token));
        }
    }

    #[test]
    fn released_slot_rejects_stale_tokens_and_serves_the_new_generation() {
        let (state, recycled) = recording_state();
        let old = packed(1, 7);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(old, &waker);
            state.insert_completed(old, Ok(CompletionKind::Nop));
            assert!(state.take_completed(old).is_some());
            assert_eq!(*recycled.borrow(), vec![old.id()]);

            // The backend reissues the index under a bumped generation.
            let new = packed(2, 7);
            state.store_waker(new, &waker);

            // Stale-token consumers observe nothing and cannot reset the slot.
            assert!(!state.has_completed(old));
            assert!(state.take_completed(old).is_none());
            assert!(state.take_waker(old).is_none());
            assert!(state.take_pending_task(old).is_none());
            assert_eq!(
                recycled.borrow().len(),
                1,
                "stale touches must not release the reissued slot"
            );

            // The live generation is intact after the stale touches.
            assert!(state.take_waker(new).is_some());
        }
    }

    struct MultishotTerminalProvider {
        terminal_token: std::rc::Rc<std::cell::Cell<u64>>,
        recycled: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        discard_called: std::rc::Rc<std::cell::Cell<bool>>,
        cancel_called: std::rc::Rc<std::cell::Cell<bool>>,
    }

    impl IoProvider for MultishotTerminalProvider {
        type Completion = (IoToken, Result<CompletionKind, IoError>);

        fn submit(&self, _op: Op) -> Result<IoToken, IoError> {
            Ok(IoToken::from_id(1))
        }

        fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
            Poll::Pending
        }

        fn cancel(&self, token: IoToken) -> bool {
            self.cancel_called.set(true);
            // Real UringBackend::cancel wipes the multishot queue if token is already terminal
            if token.id() == self.terminal_token.get() {
                self.terminal_token.set(0);
            }
            false
        }

        fn recycle_io_slot(&self, token: IoToken) {
            self.recycled.borrow_mut().push(token.id());
        }

        fn has_terminal_completion(&self, token: IoToken) -> bool {
            token.id() == self.terminal_token.get() && self.terminal_token.get() != 0
        }

        fn discard_multishot_recv_queue(&self, token: IoToken) {
            if token.id() == self.terminal_token.get() {
                self.discard_called.set(true);
                self.terminal_token.set(0);
            }
        }
    }

    #[test]
    fn cancel_and_discard_on_multishot_terminal_completion_recycles_immediately() {
        let recycled = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let token = packed(1, 42);
        let terminal_token = std::rc::Rc::new(std::cell::Cell::new(token.id()));
        let discard_called = std::rc::Rc::new(std::cell::Cell::new(false));
        let cancel_called = std::rc::Rc::new(std::cell::Cell::new(false));
        let provider = MultishotTerminalProvider {
            terminal_token: std::rc::Rc::clone(&terminal_token),
            recycled: std::rc::Rc::clone(&recycled),
            discard_called: std::rc::Rc::clone(&discard_called),
            cancel_called: std::rc::Rc::clone(&cancel_called),
        };
        let state = test_io_state(provider);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(token, &waker);
            // Simulate that the terminal CQE already arrived in the backend
            // (e.g. peer closed while connection was idle) before stream drop.
            state.cancel_and_discard(token);
            assert_eq!(
                *recycled.borrow(),
                vec![token.id()],
                "slot must be recycled immediately when backend already holds terminal completion"
            );
            // Must not be marked discarded or awaiting future CQE
            assert!(!state.take_discarded(token));
            // When already terminal, cancel() must not be called, but discard_multishot_recv_queue must be called.
            assert!(discard_called.get());
            assert!(!cancel_called.get());
        }
    }

    #[test]
    fn cancel_and_discard_before_multishot_terminal_completion_recycles_on_late_cqe() {
        let recycled = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let token = packed(1, 43);
        let terminal_token = std::rc::Rc::new(std::cell::Cell::new(0)); // not yet terminal
        let discard_called = std::rc::Rc::new(std::cell::Cell::new(false));
        let cancel_called = std::rc::Rc::new(std::cell::Cell::new(false));
        let provider = MultishotTerminalProvider {
            terminal_token: std::rc::Rc::clone(&terminal_token),
            recycled: std::rc::Rc::clone(&recycled),
            discard_called: std::rc::Rc::clone(&discard_called),
            cancel_called: std::rc::Rc::clone(&cancel_called),
        };
        let state = test_io_state(provider);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(token, &waker);
            // Stream dropped before terminal CQE arrived:
            state.cancel_and_discard(token);
            assert!(
                cancel_called.get(),
                "cancel must be called when arm is active"
            );
            assert!(
                recycled.borrow().is_empty(),
                "slot must not be recycled yet while arm is still active in kernel"
            );
            // Late CQE arrives: take_discarded consumes discarded marker and recycles slot
            assert!(state.take_discarded(token));
            assert_eq!(
                *recycled.borrow(),
                vec![token.id()],
                "slot must be recycled upon terminal CQE via take_discarded"
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Adversarial lifecycle probes (chaos/attack-probes). Pure CPU: no
    // sockets, fds, threads, sleeps, or wall clocks (Tier 1 negative list).
    // Each probe attacks one seam of the cancellation/discard protocol and
    // records a verdict in its name and comments.
    // ─────────────────────────────────────────────────────────────────────────

    /// Seam mock recording every backend call the discard protocol makes.
    /// `terminal_tokens` models backends that hold an undrained terminal
    /// marker (`has_terminal_completion`), `cancel_consumes_terminal` models
    /// a backend whose `cancel` retires the op synchronously (readiness
    /// backends: no follow-up completion is ever published).
    struct AdversarialProvider {
        terminal_tokens: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        recycled: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        cancels: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        discards: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        cancel_consumes_terminal: bool,
        uses_completion_io: bool,
    }

    impl IoProvider for AdversarialProvider {
        type Completion = (IoToken, Result<CompletionKind, IoError>);

        fn submit(&self, _op: Op) -> Result<IoToken, IoError> {
            Ok(IoToken::from_id(1))
        }

        fn uses_completion_io(&self) -> bool {
            self.uses_completion_io
        }

        fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
            Poll::Pending
        }

        fn cancel(&self, token: IoToken) -> bool {
            self.cancels.borrow_mut().push(token.id());
            if self.cancel_consumes_terminal {
                self.terminal_tokens
                    .borrow_mut()
                    .retain(|id| *id != token.id());
            }
            true
        }

        fn recycle_io_slot(&self, token: IoToken) {
            // Mirror the real backends: the pool entry derives from the token
            // (same slot index, generation bumped).
            self.recycled
                .borrow_mut()
                .push(recycled_identity(token.id()));
        }

        fn has_terminal_completion(&self, token: IoToken) -> bool {
            self.terminal_tokens.borrow().contains(&token.id())
        }

        fn discard_multishot_recv_queue(&self, token: IoToken) {
            self.discards.borrow_mut().push(token.id());
            self.terminal_tokens
                .borrow_mut()
                .retain(|id| *id != token.id());
        }
    }

    /// The identity a real backend pushes into its recycle pool for `id`:
    /// same slot index, generation bumped (`wrapping_add(1).max(1)`).
    fn recycled_identity(id: u64) -> u64 {
        let slot = id & 0xffff_ffff;
        let generation = ((id >> 32) as u32).wrapping_add(1).max(1) as u64;
        (generation << 32) | slot
    }

    type AdversarialStateHandles = (
        CpuIoState,
        std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
        std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
    );

    fn adversarial_state_with_completion(
        cancel_consumes_terminal: bool,
        uses_completion_io: bool,
    ) -> AdversarialStateHandles {
        let recycled = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let cancels = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let discards = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let terminal_tokens = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let provider = AdversarialProvider {
            terminal_tokens: std::rc::Rc::clone(&terminal_tokens),
            recycled: std::rc::Rc::clone(&recycled),
            cancels: std::rc::Rc::clone(&cancels),
            discards: std::rc::Rc::clone(&discards),
            cancel_consumes_terminal,
            uses_completion_io,
        };
        let state = test_io_state(provider);
        (state, terminal_tokens, recycled, cancels, discards)
    }

    fn adversarial_state(cancel_consumes_terminal: bool) -> AdversarialStateHandles {
        adversarial_state_with_completion(cancel_consumes_terminal, true)
    }

    fn adversarial_readiness_state() -> AdversarialStateHandles {
        adversarial_state_with_completion(false, false)
    }

    /// VERDICT: FIXED.
    ///
    /// Stale token check prevents hijacking: a stale token (slot already released and
    /// reissued under a newer generation) enters `cancel_and_discard`.
    /// The stale check detects that `slots[idx].token_id != token.id()` and immediately
    /// returns without wiping the newer generation's waker/pending task or corrupting
    /// the recycle pool.
    #[test]
    fn adversarial_stale_token_into_cancel_and_discard_hijacks_the_reissued_live_slot() {
        let (state, _terminal, recycled, _cancels, _discards) = adversarial_state(false);
        let old = packed(1, 7);
        let new = packed(2, 7);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            // Generation 1 completes and is consumed: its index is recycled.
            state.store_waker(old, &waker);
            state.insert_completed(old, Ok(CompletionKind::Nop));
            assert!(state.take_completed(old).is_some());
            assert_eq!(*recycled.borrow(), vec![recycled_identity(old.id())]);

            // The backend reissues the index under generation 2. The new op
            // is live with a stored waker and pending task.
            state.store_waker_and_pending_task(new, &waker, Some(crate::waker::TaskId(9)));

            // Attack: the abandoned generation-1 future drops NOW, after the
            // index was reissued to generation 2.
            state.cancel_and_discard(old);

            // The live generation's registration is preserved:
            assert!(
                state.take_waker(new).is_some(),
                "stale cancel_and_discard did not destroy the live generation's waker"
            );
            assert!(
                state.take_pending_task(new).is_some(),
                "stale cancel_and_discard did not destroy the live generation's pending task"
            );
            // ...the slot does NOT answer to the dead token...
            assert!(
                !state.take_discarded(old),
                "the dead token did not take ownership of the reissued slot"
            );
            // ...and the recycle pool was not duplicated with the live identity.
            assert_eq!(recycled.borrow().len(), 1);
            assert_eq!(
                *recycled.borrow(),
                vec![recycled_identity(old.id())],
                "only the initial generation 1 recycle identity is present"
            );
        }
    }

    /// VERDICT: FIXED.
    ///
    /// Even if the backend reports a stale terminal marker for the dead token,
    /// `cancel_and_discard` checks for stale token first and refuses to recycle
    /// without a matching live-slot guard.
    #[test]
    fn adversarial_stale_token_with_terminal_backend_recycles_a_live_identity() {
        let (state, terminal, recycled, cancels, discards) = adversarial_state(false);
        let old = packed(1, 5);
        let new = packed(2, 5);
        let waker = futures::task::noop_waker();
        // The backend's terminal marker is keyed by slot index only, so the
        // stale generation-1 token still sees a "terminal completion".
        terminal.borrow_mut().push(old.id());
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker_and_pending_task(new, &waker, Some(crate::waker::TaskId(3)));
            state.cancel_and_discard(old);

            // The live op itself is untouched:
            assert!(
                state.take_waker(new).is_some(),
                "the live op keeps its waker"
            );
            assert!(
                state.take_pending_task(new).is_some(),
                "the live op keeps its pending task"
            );
            // Live identity was NOT recycled behind its back!
            assert!(
                recycled.borrow().is_empty(),
                "stale token did not trigger recycling"
            );
            assert!(cancels.borrow().is_empty(), "stale token skipped cancel");
            assert!(discards.borrow().is_empty(), "stale token skipped discard");
        }
    }

    /// VERDICT: HELD.
    ///
    /// Attack: live slot that holds a completion AND has a backend terminal
    /// marker at the same time. The combined condition recycles exactly once,
    /// skips cancel, drains the queue, and leaves no discarded marker.
    #[test]
    fn adversarial_completed_slot_with_terminal_backend_recycles_exactly_once() {
        let (state, terminal, recycled, cancels, discards) = adversarial_state(false);
        let token = packed(1, 9);
        let waker = futures::task::noop_waker();
        terminal.borrow_mut().push(token.id());
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker(token, &waker);
            state.insert_completed(token, Ok(CompletionKind::Nop));
            state.cancel_and_discard(token);
            assert_eq!(
                *recycled.borrow(),
                vec![recycled_identity(token.id())],
                "combined completion+terminal recycles exactly once"
            );
            assert!(cancels.borrow().is_empty());
            assert_eq!(*discards.borrow(), vec![token.id()]);
            assert!(!state.take_discarded(token));

            // Repeating the abandonment after release must not recycle again.
            state.cancel_and_discard(token);
            assert_eq!(
                recycled.borrow().len(),
                1,
                "no second release for a released slot"
            );
        }
    }

    /// VERDICT: HELD (release discipline), with a note.
    ///
    /// Attack: abandon the same token twice before any terminal completion.
    /// The slot is never released twice and the marker survives, but the
    /// backend sees TWO cancel requests — the primitive re-issues backend
    /// work without checking whether the slot is already marked discarded.
    /// Real backends tolerate a stale cancel (it no-ops), so this is
    /// redundant work, not corruption.
    #[test]
    fn adversarial_cancel_and_discard_twice_never_releases_the_slot_twice() {
        let (state, _terminal, recycled, cancels, discards) = adversarial_state(false);
        let token = packed(1, 3);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker_and_pending_task(token, &waker, Some(crate::waker::TaskId(4)));
            state.cancel_and_discard(token);
            state.cancel_and_discard(token);
            assert_eq!(
                cancels.borrow().len(),
                2,
                "backend.cancel is re-issued on repeat abandonment"
            );
            assert_eq!(discards.borrow().len(), 2);
            assert!(
                recycled.borrow().is_empty(),
                "no release before a terminal completion"
            );
            assert!(state.take_discarded(token));
            assert_eq!(
                recycled.borrow().len(),
                1,
                "single release despite double abandonment"
            );
            assert!(!state.take_discarded(token));
            assert_eq!(recycled.borrow().len(), 1, "no double release");
        }
    }

    /// VERDICT: FIXED.
    ///
    /// Readiness backends (mio/kqueue on macOS, epoll on Linux): `cancel` retires
    /// the operation synchronously and NO completion is ever published.
    /// `cancel_and_discard` recognizes non-completion backends and immediately
    /// recycles the slot upon successful cancellation, preventing any slot index leak.
    #[test]
    fn adversarial_readiness_cancel_without_terminal_cqe_leaks_the_slot_index() {
        // cancel_consumes_terminal = false and no terminal marker is ever
        // registered: exactly the readiness-backend shape.
        let (state, _terminal, recycled, cancels, _discards) = adversarial_readiness_state();
        let token = packed(1, 4);
        let waker = futures::task::noop_waker();
        // SAFETY: the test owns this shard-local state on one thread.
        unsafe {
            state.store_waker_and_pending_task(token, &waker, Some(crate::waker::TaskId(5)));
            state.cancel_and_discard(token);
            assert_eq!(
                *cancels.borrow(),
                vec![token.id()],
                "backend.cancel succeeded synchronously (op retired)"
            );
            assert_eq!(
                *recycled.borrow(),
                vec![recycled_identity(token.id())],
                "the slot index returned to the recycle pool immediately upon synchronous cancel"
            );
            assert!(
                !state.take_discarded(token),
                "marker is not armed for non-existent CQE"
            );
        }
    }

    /// VERDICT: HELD (reasoned, not executed).
    ///
    /// Generation wraparound: `recycled_identity` of generation `u32::MAX`
    /// wraps to 1 — but fresh identities are generation 1 only on
    /// never-before-issued slot indices, and a wrapped recycled identity
    /// names an index that WAS issued before. The two populations are
    /// disjoint by construction, so no wraparound collision is reachable.
    /// Fabricating a generation-`u32::MAX` token needs 2^32 recycle cycles,
    /// which no test can execute; this probe documents the reasoning.
    #[test]
    fn adversarial_generation_wraparound_collides_with_nothing_by_construction() {
        let maxgen = packed(u32::MAX, 11);
        assert_eq!(recycled_identity(maxgen.id()), packed(1, 11).id());
        // A fresh generation-1 identity for index 11 is only issued if index
        // 11 was never issued before — impossible for an index that entered
        // the recycle pool. (Documentation probe; no state exercised.)
    }

    #[test]
    fn unconsumed_owner_completion_is_parked_for_the_next_poll() {
        let state = CpuIoState::default();
        let task = crate::waker::TaskId::from_key(crate::waker::TaskKey::new(1, 2, 3, 4));
        let token = IoToken::from_id(31);
        let waker = Waker::noop();

        // SAFETY: this test keeps the shard-local state on one thread.
        unsafe {
            state.store_waker_and_pending_task(token, waker, Some(task));
            state.set_owner_completion(token, Ok(CompletionKind::Nop));
            // The poll did not reach the future awaiting `token`: the result is
            // parked in the token's slot and the registered waker comes back so
            // the caller can re-arm the wrapper that owns that future.
            let parked = state.park_owner_completion();
            assert!(matches!(parked, Some(Some(_))), "completion was parked");
            assert!(state.take_owner_completion(token).is_none());
            assert!(matches!(
                state.take_completed(token),
                Some(Ok(CompletionKind::Nop))
            ));
            // A consumed completion is not parked a second time.
            state.set_owner_completion(token, Ok(CompletionKind::Nop));
            assert!(state.take_owner_completion(token).is_some());
            assert!(state.park_owner_completion().is_none());
        }
    }
}
