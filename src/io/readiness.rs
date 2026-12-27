//! Readiness-arm ownership: the RAII/type-state pilot for readiness
//! registrations.
//!
//! # The defect this exists to extinguish
//!
//! `docs/review/defect-forensics-2026-10.md` names the recurring defect class
//! P3 as *acquire/release pairing by convention*: every resource's acquire path
//! and release path live in different functions, files, and completion arms, so
//! each new interaction has to re-derive the pairing by hand. D24 / findings
//! #43 is the readiness instance — an armed readiness registration holds its
//! descriptor lease until a terminal completion that never arrives for an fd
//! that never becomes ready, so `close(2)` is never issued and the peer never
//! sees EOF. The mitigation (`b0a31f2`, `retire_abandoned_registrations` in
//! `src/executor.rs`) retires arms at *driver exit*; the residual — an arm
//! abandoned inside a living runtime — is the DECISION_LOG 2026-10-17 row's own
//! overturn condition.
//!
//! A guard makes the residual unrepresentable: arming a readiness poll returns
//! [`ReadinessArm`], and the arm *is* the registration. Dropping it without
//! awaiting it retires the registration through the same terminal-reclaim entry
//! point every other owner uses, so there is no code path that abandons an arm
//! while its lease is still held.
//!
//! # One implementation, not two
//!
//! The guard is deliberately **backend-agnostic**: [`arm_readiness`] and its
//! reserved-lane form [`arm_readiness_reserved`] are the only places in the
//! crate that arm a readiness registration, and both are free functions over
//! the shard's [`CpuIoState`]. Both backends (`mio_poll` on
//! epoll/kqueue, `uring` on io_uring) are reached through the same
//! [`IoProvider::submit`] and the same [`CpuIoState::cancel_and_discard`]
//! terminal-reclaim path, so there is no per-backend guard code that could
//! drift — sibling-path drift is precisely the defect class this pilot kills.
//! The two backends differ only in *when* the tables drain (the readiness
//! backend deregisters synchronously inside `cancel`, io_uring releases at the
//! terminal cancellation CQE), and that difference is expressed by the guard's
//! contract as "retirement requested" rather than "tables empty now".
//!
//! # Drop route (AGENTS.md MUST #9)
//!
//! [`arm_readiness`] captures, at arm time, the thread that owns the shard
//! (readiness registrations have token identity that is only meaningful on that
//! shard) and — when the arm is created on a multicore worker — that shard's
//! [`CoreHandle`]. Drop then takes exactly one of four routes:
//!
//! | dropped on | route | accounting |
//! |---|---|---|
//! | the arming thread | `CpuIoState::cancel_and_discard` in place | the backend's existing release point counts the lease and the pending op exactly once |
//! | another thread, reserved slot | [`RetirementReservation`] hands the token to the owner's pre-reserved slot on the unified owner mailbox | the owner runs the same terminal-reclaim path and releases the reservation after it |
//! | another thread, shard known | bounded [`CoreMessage::CancelIoToken`] post to the owner shard's unified owner mailbox | the owner runs the same terminal-reclaim path on its next message turn |
//! | another thread, no shard handle | recorded through [`unrouted_readiness_arm_releases`] plus a `tracing::error!`, and left visible to the ledger's quiescence half | the arm stays in the backend tables, so `is_balanced_and_empty()` reports it at shutdown |
//!
//! The reserved-slot row exists for callers whose admission control already
//! reserves cross-thread retirement capacity before submitting (the QUIC
//! poller). It is the same mailbox and the same terminal-reclaim path as the
//! ordinary inbox route; the only difference is that the reservation claims one
//! slot credit of the unified mailbox up front, so a foreign-thread drop cannot
//! be lost to ordinary message pressure. A caller that does not reserve uses
//! the ordinary route and gets the same accounting.
//!
//! The last row is the failing-but-observable route MUST #9 requires (a
//! swallowed cleanup failure is what MUST #9 forbids, silence is not allowed);
//! it cannot happen for an arm armed on a multicore worker, which is every
//! data-plane arm. This also **wires the previously sender-less
//! `CoreMessage::CancelIoToken`** — the concept already existed, consumed by the
//! owner's message loop; the guard supplies the cross-thread sender the
//! 2026-11-07 emergent-concept audit asked for ("由统一机制替代或接线").
//!
//! Nothing here creates a runtime, takes a lock, or touches a global: arm-time
//! capture is two thread-local reads, the owner route is a shard-local state
//! machine, and the foreign routes are the shard's one bounded owner mailbox —
//! as an ordinary message or with a pre-reserved slot in the same channel.
//!
//! # Semantics mapping (AGENTS.md MUST #10)
//!
//! | promise | miniss semantics | blocking / wait difference | pinning test |
//! |---|---|---|---|
//! | `arm_readiness` returns only with the registration owned | the returned [`ReadinessArm`] is the sole owner of the armed registration and its descriptor lease | never waits; a rejected submit returns `Err` with no guard and no backend entry | `readiness_guard_abandon::rejected_arm_leaves_no_registration` |
//! | dropping an unawaited arm retires it | `cancel_and_discard` on the owner shard, or the bounded owner message, or the recorded unroutable route | readiness backend: retired when `Drop` returns; io_uring: retired at the cancellation CQE, i.e. by the next owner drain | `readiness_guard_abandon::dropping_an_armed_guard_without_awaiting_retires_the_registration` |
//! | awaiting a ready arm releases it exactly once | the completion take clears the cpu slot; `Drop` then no-ops (`is_released`) | never waits twice: the second `poll` after `Ready` is unreachable by construction (linear ownership) | `readiness_guard_abandon::awaiting_a_ready_arm_releases_exactly_once` |
//! | a foreign-thread drop is routed | `CoreMessage::CancelIoToken { reserved: false }` on the unified owner mailbox, then the same terminal-reclaim path | bounded post, never blocks; the owner retires on its next message turn | `readiness_guard_cross_thread::foreign_thread_drop_reaches_the_owner_shard` |
//! | a reserved arm's foreign-thread drop is routed infallibly | the pre-reserved slot credit on the same unified owner mailbox, then the same terminal-reclaim path | bounded post that cannot fail for capacity while the reservation is held; the owner releases the reservation after the reclaim | `readiness_guard_cross_thread::reserved_arm_foreign_drop_uses_the_retirement_lane` |
//! | an unroutable drop is observable | counter + `tracing::error!` at drop, and the ledger's quiescence half at shutdown | never blocks and never lies: the arm stays in the tables and is reported | `readiness_guard_cross_thread::unroutable_drop_is_recorded_and_never_silent` |
//!
//! # ResourceLedger interaction
//!
//! The guard introduces **no counting of its own**. Its only effect is to force
//! the arm through the backend's single release point
//! (`recycle_slot` on the readiness backend, `release_descriptor_lease` +
//! `try_remove` on io_uring), which is where `lease_released` / `op_released`
//! already fire. That is what keeps `released == acquired − in_flight` exact:
//! one arm is one `lease_acquired` + one `op_acquired` at submit and exactly one
//! of each at retirement. A double release or a missing release would be a
//! guard bug with a deterministic symptom (`tests/readiness_guard_abandon.rs`
//! asserts the exact counts; a double release trips the drain-tail equation
//! with `acquired=1 released=2`), never a reason to weaken the oracle.

use std::cell::Cell;
use std::future::Future;
use std::os::fd::RawFd;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::thread::ThreadId;

use crate::cpu::{current_task_id, try_with_io_state, with_io_state, CpuIoState};
use crate::io::{CompletionKind, IoError, IoToken, Op};
use crate::multicore::{current_core_handle, CoreHandle, CoreMessage};

/// A pre-reserved slot on a shard's bounded unified owner mailbox.
///
/// Callers whose admission control reserves retirement capacity before
/// submitting (the QUIC poller) pass one of these to
/// [`arm_readiness_reserved`]. The guard then hands a foreign-thread drop to
/// the mailbox carrying this reservation instead of the ordinary best-effort
/// post, so the drop cannot be lost to ordinary message pressure — the same
/// guarantee the hand-written QUIC lifecycle had, now owned by the guard.
///
/// The reservation is released exactly once: in place when the arm completes or
/// is retired on its owner thread, or by the owner after it processes a
/// foreign-thread hand-off. It is not a ledger counter; it is admission
/// capacity, so it never appears in [`crate::io::ResourceBalanceSnapshot`].
#[derive(Debug)]
#[doc(hidden)]
pub struct RetirementReservation {
    shard: CoreHandle,
    active: bool,
}

impl RetirementReservation {
    /// Reserve one slot on `shard`'s bounded unified owner mailbox.
    ///
    /// Returns `None` when the mailbox is at capacity. The caller must not submit
    /// the operation in that case: the reservation *is* the admission control
    /// that makes the later foreign-thread drop infallible.
    #[doc(hidden)]
    pub fn reserve(shard: CoreHandle) -> Option<Self> {
        if shard.reserve_io_retirement() {
            Some(Self {
                shard,
                active: true,
            })
        } else {
            None
        }
    }

    /// Release the reservation on the thread that owns the shard.
    fn release_in_place(&mut self) {
        if self.active {
            self.active = false;
            self.shard.release_io_retirement();
        }
    }

    /// Hand the token to the owner's mailbox, consuming the reservation.
    ///
    /// The owner releases the reservation after it runs the terminal reclaim, so
    /// this side must not release it. Returns `false` only if the mailbox rejected
    /// the token, which cannot happen for capacity while the reservation is held; the caller
    /// then falls back to the ordinary inbox route and the reservation is
    /// released here so it cannot leak.
    fn hand_to_owner(&mut self, token: IoToken) -> bool {
        if !self.active {
            return false;
        }
        if self.shard.retire_io_token(token) {
            self.active = false;
            true
        } else {
            self.release_in_place();
            false
        }
    }
}

thread_local! {
    /// Readiness arms this thread dropped with no route back to their owner.
    ///
    /// A thread-local `Cell` for the same reason the quarantine pools are:
    /// the value describes what *this* thread did, the data plane never reads
    /// it, and a shared counter would be a cross-core atomic on a cleanup path
    /// (AGENTS.md MUST #3/#6). Non-zero is a defect signal, paired with the
    /// shard-side oracle for the same event (the backend tables keep the arm,
    /// so the ledger's quiescence half reports it at shutdown).
    static UNROUTED_READINESS_ARM_RELEASES: Cell<u64> = const { Cell::new(0) };
}

/// Readiness arms this thread dropped without a route to their owning shard.
///
/// `0` on a clean thread. A non-zero value means a [`ReadinessArm`] was dropped
/// on a thread that is neither the arming shard nor one that captured a
/// [`CoreHandle`] at arm time (an arm created outside a multicore worker, e.g.
/// from a `block_on`-style compatibility wrapper). The arm's registration stays
/// in the backend's tables, which is what the shutdown quiescence half reports.
#[inline]
pub fn unrouted_readiness_arm_releases() -> u64 {
    UNROUTED_READINESS_ARM_RELEASES.with(Cell::get)
}

/// Where a [`ReadinessArm`]'s release went.
///
/// Returned by [`ReadinessArm::disarm`] so a caller (and a test) can observe the
/// route instead of inferring it. `Drop` takes the same route and discards the
/// value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseRoute {
    /// Retired in place: the drop ran on the arming shard.
    OwnerThread,
    /// Routed to the owning shard through its unified owner mailbox (ordinary
    /// post or pre-reserved slot).
    OwnerShardMessage,
    /// No route existed; recorded (see [`unrouted_readiness_arm_releases`]).
    Unrouted,
}

/// The shard a readiness arm must be retired by, captured when it was armed.
///
/// Thread identity is the shard identity: AGENTS.md MUST #2 installs exactly one
/// runtime context per worker thread for its whole life, so "same thread" is the
/// only safe in-place case (a different thread — even one running another shard
/// — must route, otherwise it would cancel against the wrong backend's tables).
#[derive(Debug)]
struct ArmOwner {
    thread: ThreadId,
    /// Shard (`current_core_id`) installed when the arm was created, when the
    /// runtime context names one. Production binds one shard per thread; the
    /// deterministic multi-shard simulator runs several shards on one thread,
    /// so a same-thread drop must still route when the current shard differs.
    core: Option<usize>,
    shard: Option<CoreHandle>,
}

impl ArmOwner {
    #[inline]
    fn capture() -> Self {
        Self {
            thread: std::thread::current().id(),
            core: crate::cpu::current_core_id(),
            shard: current_core_handle(),
        }
    }

    #[inline]
    fn on_owner_shard(&self) -> bool {
        if self.thread != std::thread::current().id() {
            return false;
        }
        match (self.core, crate::cpu::current_core_id()) {
            (Some(origin), Some(current)) => origin == current,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => true,
        }
    }

    /// Retire `token` on its owner shard, reporting which route was taken.
    fn release(
        &self,
        token: IoToken,
        reservation: Option<&mut RetirementReservation>,
    ) -> ReleaseRoute {
        if self.on_owner_shard() {
            let retired = try_with_io_state(|state| {
                // SAFETY: this is the thread that armed `token`, and its shard
                // context is installed once for the whole worker life (MUST #2),
                // so no other thread can touch this shard's slot or backend tables
                // concurrently — exactly the contract `cancel_and_discard` states.
                unsafe { state.cancel_and_discard(token) }
            });
            if retired.is_some() {
                if let Some(reservation) = reservation {
                    reservation.release_in_place();
                }
                return ReleaseRoute::OwnerThread;
            }
            // The arming thread no longer has a runtime context installed (its
            // worker loop already exited). Fall through to the bounded route: the
            // shard's message loop may still be draining, and if it is not, the
            // failure is recorded rather than swallowed.
        }
        // A reserved arm hands its token to the unified owner mailbox using the
        // slot credit it holds, so capacity cannot reject it. This is the same
        // terminal-reclaim path as the ordinary route, with the post made
        // infallible by the caller's admission control.
        if let Some(reservation) = reservation {
            if reservation.hand_to_owner(token) {
                return ReleaseRoute::OwnerShardMessage;
            }
        }
        if let Some(shard) = &self.shard {
            if shard.post(CoreMessage::CancelIoToken {
                token,
                reserved: false,
            }) {
                return ReleaseRoute::OwnerShardMessage;
            }
        }
        UNROUTED_READINESS_ARM_RELEASES.with(|count| count.set(count.get() + 1));
        tracing::error!(
            token = token.id(),
            "readiness arm dropped with no route to its owner shard; the \
             registration stays in the backend tables and the shutdown \
             quiescence ledger will report it"
        );
        ReleaseRoute::Unrouted
    }
}

/// An armed readiness registration, owned by exactly one value.
///
/// The arm is the registration: [`ReadinessArm::poll`] arms the waker, and
/// dropping the value without ever reaching `Poll::Ready` retires the
/// registration (see the module docs for the routes). Linear by construction —
/// it is not `Clone`, and both the release and the completion consumption
/// consume the obligation.
#[derive(Debug)]
pub struct ReadinessArm {
    token: IoToken,
    owner: ArmOwner,
    /// Present only for arms armed through [`arm_readiness_reserved`].
    reservation: Option<RetirementReservation>,
    released: bool,
}

impl ReadinessArm {
    fn new(token: IoToken, reservation: Option<RetirementReservation>) -> Self {
        Self {
            token,
            owner: ArmOwner::capture(),
            reservation,
            released: false,
        }
    }

    /// Release the arm's retirement reservation, if it has one.
    ///
    /// Called when the completion is consumed: the operation is terminal, so the
    /// reserved cross-thread capacity is no longer needed.
    fn release_reservation(&mut self) {
        if let Some(mut reservation) = self.reservation.take() {
            reservation.release_in_place();
        }
    }

    /// The backend token this arm owns, for shard-local waker bookkeeping.
    #[inline]
    pub fn token(&self) -> IoToken {
        self.token
    }

    /// Whether the registration has already been retired or consumed.
    #[inline]
    pub fn is_released(&self) -> bool {
        self.released
    }

    /// Retire the arm now and report the route the retirement took.
    ///
    /// The explicit form of what `Drop` does; `Drop` itself discards the route.
    /// Idempotent: an already-released arm reports
    /// [`ReleaseRoute::OwnerThread`] without touching the backend again, so a
    /// double release cannot double-count in the ledger.
    pub fn disarm(mut self) -> ReleaseRoute {
        if self.released {
            return ReleaseRoute::OwnerThread;
        }
        self.released = true;
        self.owner.release(self.token, self.reservation.as_mut())
    }

    fn decode(result: Result<CompletionKind, IoError>) -> Result<u32, IoError> {
        match result {
            Ok(CompletionKind::PollAdd { events }) => Ok(events),
            Ok(other) => Err(IoError::Other(format!(
                "readiness arm received a non-readiness completion: {other:?}"
            ))),
            Err(error) => Err(error),
        }
    }
}

impl Future for ReadinessArm {
    /// Resolves with the readiness bits (`POLLIN` / `POLLOUT`) of the first
    /// terminal event. A one-shot arm has no second event: taking the completion
    /// consumes the obligation, so `Drop` after `Ready` is a no-op.
    type Output = Result<u32, IoError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.released {
            return Poll::Ready(Err(IoError::Other(
                "readiness arm polled after release".into(),
            )));
        }
        // Polling off the owning shard is a contract violation, the same way
        // polling an `IoFuture` is: the token names shard-local state. The
        // accessor below panics rather than silently touching another shard.
        with_io_state(|state| {
            // Owner-thread completion delivery can hand the result straight to
            // this future instead of writing the cpu slot first.
            // SAFETY: `state` is this thread's own shard and `this.token` is a live
            // operation admitted by it.
            if let Some(result) = unsafe { state.take_owner_completion(this.token) } {
                this.released = true;
                this.release_reservation();
                return Poll::Ready(Self::decode(result));
            }
            // SAFETY: same live shard-local token; the completion slot is ours.
            if let Some(result) = unsafe { state.take_completed(this.token) } {
                this.released = true;
                this.release_reservation();
                return Poll::Ready(Self::decode(result));
            }
            // SAFETY: `this.token` was submitted on this shard and has no
            // completion yet, so storing the waker cannot address a recycled slot.
            unsafe {
                state.store_waker_and_pending_task(this.token, cx.waker(), current_task_id())
            };
            Poll::Pending
        })
    }
}

impl Drop for ReadinessArm {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = self.owner.release(self.token, self.reservation.as_mut());
    }
}

/// Arm a one-shot readiness registration on `fd` and return the guard that owns
/// it.
///
/// This is the default readiness-arming entry point in the crate: it is one
/// function over the shard's [`CpuIoState`], so the readiness backends
/// (`mio_poll`, `uring`) cannot diverge in guard semantics — they are both
/// reached through the same `submit` and the same terminal-reclaim path. The
/// reserved-lane form [`arm_readiness_reserved`] shares that path and differs
/// only in which bounded owner lane receives a foreign-thread drop.
///
/// `events` is a `POLLIN`/`POLLOUT` mask. Multishot readiness is deliberately
/// not exposed: a re-arming registration has no single terminal completion, so
/// it cannot be owned by one linear guard (see the module docs' scope note).
///
/// Returns `Err` when the backend rejects the submission; a rejected arm leaves
/// no entry in the backend tables and no guard behind.
pub fn arm_readiness(state: &CpuIoState, fd: RawFd, events: u32) -> Result<ReadinessArm, IoError> {
    let token = state.io_backend.submit(Op::PollAdd {
        fd,
        events,
        multishot: false,
    })?;
    Ok(ReadinessArm::new(token, None))
}

/// Arm a one-shot readiness registration whose foreign-thread retirement is
/// backed by a pre-reserved slot on the owner shard's unified owner mailbox.
///
/// This is [`arm_readiness`] plus the admission guarantee the QUIC poller needs:
/// the caller reserves capacity *before* submitting, so a later drop on another
/// thread hands the token to that slot instead of competing with ordinary
/// mailbox traffic. The guard owns the reservation and releases it exactly once —
/// in place on completion or owner-thread retirement, or on the owner after it
/// processes a foreign-thread hand-off.
///
/// A rejected submission releases the reservation before returning `Err`, so a
/// failed arm leaves neither a backend entry nor reserved capacity behind.
#[doc(hidden)]
pub fn arm_readiness_reserved(
    state: &CpuIoState,
    fd: RawFd,
    events: u32,
    mut reservation: RetirementReservation,
) -> Result<ReadinessArm, IoError> {
    match state.io_backend.submit(Op::PollAdd {
        fd,
        events,
        multishot: false,
    }) {
        Ok(token) => Ok(ReadinessArm::new(token, Some(reservation))),
        Err(error) => {
            reservation.release_in_place();
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ReadinessArm, ReleaseRoute};
    use crate::io::CompletionKind;

    // Linearity pin (type-state half of the pilot): the obligation cannot be
    // duplicated, so "two owners of one registration" is unrepresentable rather
    // than merely untested.
    static_assertions::assert_not_impl_any!(ReadinessArm: Clone);
    // The arm may be dropped on a foreign thread — that is the route MUST #9
    // requires — so it stays `Send`. It is also `Sync`: the QUIC poller is a
    // `Send + Sync` `UdpPoller` and stores the arm in a plain field (no lock),
    // which is only sound because the arm has no interior mutability.
    static_assertions::assert_impl_all!(ReadinessArm: Send, Sync);

    // Pure-CPU pin: the route vocabulary is exhausted by a match, so adding a
    // route without teaching every consumer about it fails to compile instead of
    // defaulting into the wrong branch at runtime.
    #[test]
    fn release_routes_are_distinguishable_and_exhaustively_matched() {
        fn tag(route: ReleaseRoute) -> u8 {
            match route {
                ReleaseRoute::OwnerThread => 0,
                ReleaseRoute::OwnerShardMessage => 1,
                ReleaseRoute::Unrouted => 2,
            }
        }
        assert_eq!(tag(ReleaseRoute::OwnerThread), 0);
        assert_eq!(tag(ReleaseRoute::OwnerShardMessage), 1);
        assert_eq!(tag(ReleaseRoute::Unrouted), 2);
    }

    #[test]
    fn readiness_completion_decodes_to_its_event_bits() {
        let polls = ReadinessArm::decode(Ok(CompletionKind::PollAdd { events: 0b11 }));
        assert_eq!(polls.expect("polladd decodes"), 0b11);
        // A non-readiness completion on a readiness arm is a backend bug; it must
        // surface as an error instead of being reported as spurious readiness.
        assert!(ReadinessArm::decode(Ok(CompletionKind::Nop)).is_err());
        // A cancelled arm surfaces the backend's error unchanged.
        assert!(ReadinessArm::decode(Err(crate::io::IoError::Other("canceled".into()))).is_err());
    }
}
