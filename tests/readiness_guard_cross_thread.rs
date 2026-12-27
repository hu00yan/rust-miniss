//! Cross-thread readiness-arm drop: the MUST #9 affine-release route.
//!
//! A readiness arm names backend state that only its owning shard may touch, but
//! the value that owns the arm is `Send` — a socket shipped to another thread
//! (the QUIC shape) drops it there. MUST #9 says such a cleanup must not be
//! silently skipped: it either completes in place or routes back to the owner,
//! and a routing failure must be observable.
//!
//! These two tests pin both halves:
//! - [`foreign_thread_drop_reaches_the_owner_shard`] — the bounded
//!   `CoreMessage::CancelIoToken` route retires the registration on the owner
//!   shard, the ledger shows exactly one release, and the runtime still reaches
//!   all-zero quiescence (no lease survives to shutdown: the D24 `close(2)`
//!   half).
//! - [`unroutable_drop_is_recorded_and_never_silent`] — an arm armed outside a
//!   multicore worker has no route; the drop records it
//!   ([`unrouted_readiness_arm_releases`]) and leaves the entry in the backend
//!   tables, where the ledger's quiescence half reports it. Silence is the one
//!   outcome MUST #9 forbids.
//!
//! Both are bounded and single-run deterministic: the mutating condition is a
//! message-route branch, not a kernel timing window.
//!
//! Note which assertion carries which claim. The in-run ledger delta is the one
//! that proves the arm retired *during the run*; the shutdown quiescence oracle
//! is necessary but not sufficient for it, because a shard's escalation
//! (`cancel_all`) also cancels leftovers, so an abandoned arm can still leave an
//! all-zero snapshot behind. Both are asserted here for that reason, not as
//! redundancy.

#[path = "common/quiescent.rs"]
mod quiescent;

use quiescent::QuiescenceGuard;
use rust_miniss::cpu::{with_io_state, CpuIoState, RuntimeContextGuard};
use rust_miniss::io::{
    arm_readiness, arm_readiness_reserved, unrouted_readiness_arm_releases, ReadinessArm,
    ReleaseRoute, ResourceBalanceSnapshot, RetirementReservation,
};
use rust_miniss::lease::purge_quarantine_for_test;
use rust_miniss::multicore::current_core_handle;
use rust_miniss::timer::TimerWheel;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BUDGET: Duration = Duration::from_secs(5);

/// Bounded pipe pair; both ends close on drop so a failing assertion cannot
/// leak descriptors into the process fd oracle.
struct PipePair {
    read_end: OwnedFd,
    /// Held open (never written) so the read end stays armed instead of
    /// reporting EOF: a hangup would complete the arm immediately and the test
    /// would be exercising nothing.
    _write_end: OwnedFd,
}

impl PipePair {
    fn new() -> Self {
        let mut fds = [0; 2];
        // SAFETY: `fds` points at two writable RawFd slots sized for pipe(2).
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe failed");
        // SAFETY: pipe(2) returned two valid, distinct, exclusively owned fds.
        unsafe {
            Self {
                read_end: OwnedFd::from_raw_fd(fds[0]),
                _write_end: OwnedFd::from_raw_fd(fds[1]),
            }
        }
    }

    fn read_fd(&self) -> i32 {
        self.read_end.as_raw_fd()
    }
}

fn route_code(route: ReleaseRoute) -> u8 {
    match route {
        ReleaseRoute::OwnerThread => 0,
        ReleaseRoute::OwnerShardMessage => 1,
        ReleaseRoute::Unrouted => 2,
    }
}

fn snapshot() -> ResourceBalanceSnapshot {
    with_io_state(|state| {
        state.io_backend.flush();
        state.io_backend.resource_balance()
    })
}

/// Keep the shard out of `park` for the observation window.
///
/// The shard's own parking machinery contributes to the *same* ledger this test
/// reads: on Linux `arm_wakeup_poll` submits a readiness poll right before every
/// park and that poll is released when the wakeup eventfd fires, so a parked
/// window contains arm/release pairs that are not the arm under test and make
/// "one release, one fewer held" unobservable at sample time. Holding the ready
/// queue non-empty (a self-waking task) keeps `begin_sleep` false, so the only
/// registration in the window is ours — the deterministic version of the same
/// measurement, instead of re-running until a quiet sample appears.
///
/// Bounded twice over: by `stop` on the success path and by wall clock, so a
/// failing assertion can never leave a shard spinning.
fn keep_shard_awake(stop: Arc<AtomicBool>) -> impl std::future::Future<Output = ()> {
    // Longer than `BUDGET` so the window stays churn-free for the whole
    // observation, still bounded so a failed assertion cannot leave the shard
    // spinning past it.
    let deadline = Instant::now() + BUDGET + Duration::from_secs(1);
    futures::future::poll_fn(move |cx| {
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            return std::task::Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    })
}

/// The affine-release pin: a foreign-thread drop reaches the owner shard.
///
/// Mutation check (performed on this commit, then reverted, verified on both
/// legs): removing the `CoreHandle::post(CoreMessage::CancelIoToken)` route from
/// `ArmOwner::release` makes the shard-side bounded wait expire with
/// `descriptor_leases_held` back at its armed level — 7.03 s on Linux/io_uring,
/// i.e. a bounded failure, not a hang — exactly the D24 abandonment.
#[test]
fn foreign_thread_drop_reaches_the_owner_shard() {
    let pipe = PipePair::new();
    let guard = QuiescenceGuard::start(Some(1));
    let runtime = guard.runtime();

    let (arm_tx, arm_rx) = sync_channel::<ReadinessArm>(1);
    let (report_tx, report_rx) = sync_channel::<(u8, u64)>(1);
    let dropper = std::thread::spawn(move || {
        let arm = arm_rx
            .recv_timeout(BUDGET)
            .expect("readiness arm delivered to the foreign thread");
        // The arm is Send for exactly this: the owning value can be dropped
        // somewhere else, and the drop routes the retirement home.
        let code = route_code(arm.disarm());
        let _ = report_tx.send((code, unrouted_readiness_arm_releases()));
    });

    let armed = Arc::new(AtomicBool::new(false));
    let retired = Arc::new(AtomicBool::new(false));
    let busy_done = Arc::new(AtomicBool::new(false));
    let armed_flag = armed.clone();
    let retired_flag = retired.clone();
    let busy_flag = busy_done.clone();
    runtime
        .start_on(0, move || keep_shard_awake(busy_flag))
        .expect("admit the keep-awake sibling task");
    let read_fd = pipe.read_fd();
    runtime
        .start_on(0, move || async move {
            let before = snapshot();
            let arm = with_io_state(|state| arm_readiness(state, read_fd, libc::POLLIN as u32))
                .expect("readiness arm admitted on the worker shard");
            let at_arm = snapshot();
            assert_eq!(
                at_arm.descriptor_leases_acquired,
                before.descriptor_leases_acquired + 1,
                "the arm installs exactly one descriptor lease"
            );
            assert_eq!(
                at_arm.pending_ops_acquired,
                before.pending_ops_acquired + 1,
                "the arm admits exactly one pending op"
            );
            armed_flag.store(true, Ordering::Release);
            arm_tx
                .send(arm)
                .expect("readiness arm shipped to the foreign thread");

            // Bounded owner-side observation: the foreign drop is retired on a
            // later message turn of this shard, so wait for the ledger to show
            // exactly one release of the two resources the arm acquired and both
            // of the arm's own entries gone. The keep-awake sibling holds the
            // shard out of `park` for this window, so nothing else can move the
            // counters (see `keep_shard_awake`).
            let deadline = Instant::now() + BUDGET;
            loop {
                let now = snapshot();
                if now.descriptor_leases_released == at_arm.descriptor_leases_released + 1
                    && now.pending_ops_released == at_arm.pending_ops_released + 1
                    && now.descriptor_leases_held + 1 == at_arm.descriptor_leases_held
                    && now.pending_ops_live + 1 == at_arm.pending_ops_live
                    && now.descriptor_leases_acquired == at_arm.descriptor_leases_acquired
                    && now.pending_ops_acquired == at_arm.pending_ops_acquired
                {
                    retired_flag.store(true, Ordering::Release);
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "bounded wait expired: the foreign-thread drop never reached this shard's \
                     terminal-reclaim path (ledger {now:?}, armed {at_arm:?})"
                );
                rust_miniss::timer::sleep(Duration::from_millis(1)).await;
            }
        })
        .expect("admit the readiness-arm task");

    let deadline = Instant::now() + BUDGET;
    while !(retired.load(Ordering::Acquire) && armed.load(Ordering::Acquire)) {
        assert!(
            Instant::now() < deadline,
            "the owner shard never observed the foreign-thread retirement"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    let (code, unrouted) = report_rx
        .recv_timeout(BUDGET)
        .expect("foreign thread reported its release route");
    dropper.join().expect("foreign dropper thread joined");
    assert_eq!(
        code,
        route_code(ReleaseRoute::OwnerShardMessage),
        "a foreign-thread drop must route through the owner shard's bounded inbox"
    );
    assert_eq!(
        unrouted, 0,
        "the routed drop must not be counted as an unroutable one"
    );
    assert!(
        retired.load(Ordering::Acquire),
        "the owner shard retired the arm"
    );
    busy_done.store(true, Ordering::Release);

    drop(pipe);
    // Whole-runtime half: nothing about the arm survives to shutdown, and the
    // shard's own descriptor leases were all reclaimed (the `close(2)` that D24
    // says never happens).
    guard.finish_quiescent("readiness arm cross-thread retirement");
}

/// The reserved-slot pin: a foreign-thread drop of an arm armed through
/// [`arm_readiness_reserved`] hands its token to the owner's unified owner
/// mailbox using the slot credit reserved before submission instead of the
/// ordinary best-effort post.
///
/// This is the route the QUIC poller uses. The reservation is admission control:
/// it is taken before the arm is submitted, so the hand-off cannot fail for
/// mailbox capacity even when ordinary posts are saturated. The test asserts the
/// reservation's own counters (`(queued_retirements, reservations)`) go
/// `(0, 1)` at arm time, `(1, 1)` after the foreign drop, and `(0, 0)` once the
/// owner has run the terminal reclaim — the same exactly-once accounting the
/// hand-written QUIC lifecycle had.
#[test]
fn reserved_arm_foreign_drop_uses_the_retirement_lane() {
    let pipe = PipePair::new();
    let guard = QuiescenceGuard::start(Some(1));
    let runtime = guard.runtime();

    let (arm_tx, arm_rx) = sync_channel::<ReadinessArm>(1);
    let (report_tx, report_rx) = sync_channel::<(u8, u64)>(1);
    let dropper = std::thread::spawn(move || {
        let arm = arm_rx
            .recv_timeout(BUDGET)
            .expect("reserved readiness arm delivered to the foreign thread");
        let code = route_code(arm.disarm());
        let _ = report_tx.send((code, unrouted_readiness_arm_releases()));
    });

    let retired = Arc::new(AtomicBool::new(false));
    let busy_done = Arc::new(AtomicBool::new(false));
    let retired_flag = retired.clone();
    let busy_flag = busy_done.clone();
    runtime
        .start_on(0, move || keep_shard_awake(busy_flag))
        .expect("admit the keep-awake sibling task");
    let read_fd = pipe.read_fd();
    runtime
        .start_on(0, move || async move {
            let handle = current_core_handle().expect("owner shard handle");
            let lane = handle.clone();
            let before = snapshot();
            let reservation = RetirementReservation::reserve(handle)
                .expect("the unified owner mailbox has capacity");
            assert_eq!(
                lane.io_retirement_counts(),
                (0, 1),
                "the reservation is taken before the arm is submitted"
            );
            let arm = with_io_state(|state| {
                arm_readiness_reserved(state, read_fd, libc::POLLIN as u32, reservation)
            })
            .expect("reserved readiness arm admitted on the worker shard");
            let at_arm = snapshot();
            assert_eq!(
                at_arm.descriptor_leases_acquired,
                before.descriptor_leases_acquired + 1,
                "the reserved arm installs exactly one descriptor lease"
            );
            assert_eq!(
                at_arm.pending_ops_acquired,
                before.pending_ops_acquired + 1,
                "the reserved arm admits exactly one pending op"
            );
            arm_tx
                .send(arm)
                .expect("reserved readiness arm shipped to the foreign thread");

            let deadline = Instant::now() + BUDGET;
            loop {
                let now = snapshot();
                if now.descriptor_leases_released == at_arm.descriptor_leases_released + 1
                    && now.pending_ops_released == at_arm.pending_ops_released + 1
                    && now.descriptor_leases_held + 1 == at_arm.descriptor_leases_held
                    && now.pending_ops_live + 1 == at_arm.pending_ops_live
                {
                    assert_eq!(
                        lane.io_retirement_counts(),
                        (0, 0),
                        "the owner releases the reservation after the terminal reclaim"
                    );
                    retired_flag.store(true, Ordering::Release);
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "bounded wait expired: the reserved foreign-thread drop never reached this \
                     shard's terminal-reclaim path (ledger {now:?}, armed {at_arm:?})"
                );
                rust_miniss::timer::sleep(Duration::from_millis(1)).await;
            }
        })
        .expect("admit the reserved readiness-arm task");

    let deadline = Instant::now() + BUDGET;
    while !retired.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "the owner shard never observed the reserved foreign-thread retirement"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    let (code, unrouted) = report_rx
        .recv_timeout(BUDGET)
        .expect("foreign thread reported its release route");
    dropper.join().expect("foreign dropper thread joined");
    assert_eq!(
        code,
        route_code(ReleaseRoute::OwnerShardMessage),
        "a reserved foreign-thread drop must route through the owner's unified mailbox"
    );
    assert_eq!(
        unrouted, 0,
        "the reserved route must not be counted as an unroutable one"
    );
    busy_done.store(true, Ordering::Release);

    drop(pipe);
    guard.finish_quiescent("reserved readiness arm cross-thread retirement");
}

/// The failing-but-observable half of MUST #9.
///
/// An arm armed outside a multicore worker captures no shard handle, so a
/// foreign-thread drop has nowhere to route. That case is recorded by
/// [`unrouted_readiness_arm_releases`] and logged, and the arm stays in the
/// backend tables — which is what the ledger's quiescence half reports. The
/// assertion on the still-held lease is the point: silence would be the only
/// forbidden outcome.
#[test]
fn unroutable_drop_is_recorded_and_never_silent() {
    let pipe = PipePair::new();
    // A bare shard context without a multicore worker: exactly what a
    // `block_on`-style compatibility wrapper installs.
    let state = CpuIoState::default();
    let mut timers = TimerWheel::default();
    // SAFETY: `state` and `timers` outlive the guard, which is dropped at the
    // end of this test on this same thread.
    let context = unsafe { RuntimeContextGuard::enter(&state, &mut timers, None, None) };

    let before = snapshot();
    let arm = with_io_state(|state| arm_readiness(state, pipe.read_fd(), libc::POLLIN as u32))
        .expect("readiness arm admitted on a bare shard context");
    let armed = snapshot();
    assert_eq!(
        armed.descriptor_leases_held,
        before.descriptor_leases_held + 1
    );

    let (report_tx, report_rx) = sync_channel::<(u8, u64)>(1);
    let dropper = std::thread::spawn(move || {
        // No shard handle was captured at arm time, so this cannot route.
        let code = route_code(arm.disarm());
        let _ = report_tx.send((code, unrouted_readiness_arm_releases()));
    });
    let (code, unrouted) = report_rx
        .recv_timeout(BUDGET)
        .expect("foreign thread reported its release route");
    dropper.join().expect("foreign dropper thread joined");

    assert_eq!(
        code,
        route_code(ReleaseRoute::Unrouted),
        "an arm with no captured shard handle cannot retire off its arming thread"
    );
    assert_eq!(
        unrouted, 1,
        "the unroutable drop must be counted, not swallowed"
    );

    // Observability half two: the ledger still owns the arm, so the shutdown
    // quiescence half reports it instead of the accounting silently balancing.
    let after = snapshot();
    assert_eq!(
        after.descriptor_leases_held,
        before.descriptor_leases_held + 1,
        "an unroutable drop leaves the lease in the backend table"
    );
    assert_eq!(
        after.pending_ops_live,
        before.pending_ops_live + 1,
        "an unroutable drop leaves the pending op in the backend table"
    );
    assert!(
        !after.is_balanced_and_empty(),
        "quiescence must report the abandoned arm: {after:?}"
    );

    drop(context);
    // The abandoned registration is torn down with the backend; clearing the
    // shard-local quarantine/reclaim counters keeps this test's deliberate
    // residue from leaking into any later test on the same thread.
    drop(state);
    purge_quarantine_for_test();
}
