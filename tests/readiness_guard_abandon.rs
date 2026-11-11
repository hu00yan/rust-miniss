//! Pins for the readiness-arm guard (`rust_miniss::io::arm_readiness`).
//!
//! The defect these exist for is D24 / findings #43 in
//! `docs/review/defect-forensics-2026-10.md`: an armed readiness registration
//! whose owner went away holds its descriptor lease until a terminal completion
//! that never arrives, so `close(2)` is never issued. Before the guard, that
//! was the *default* outcome of abandoning an arm; these tests pin that it is
//! now unrepresentable — dropping the arm retires the registration through the
//! backend's single terminal-reclaim point.
//!
//! Every wait is bounded (`BUDGET`) and every failure is an assertion, never a
//! hang: an arm that is not retired leaves its entry in the backend tables, so
//! the bounded wait times out and reports the snapshot instead of stalling the
//! suite. Run serially with the rest of `just test-regular`.

use rust_miniss::cpu::with_io_state;
use rust_miniss::io::ResourceBalanceSnapshot;
use rust_miniss::io::{arm_readiness, unrouted_readiness_arm_releases, ReleaseRoute};
use rust_miniss::timer;
use rust_miniss::Runtime;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// Upper bound for every wait in this file. A retirable arm retires in
/// microseconds on the readiness backend and within one drain turn on io_uring;
/// the budget only has to be generous, never load-bearing.
const BUDGET: Duration = Duration::from_secs(5);

/// Bounded pipe pair; both ends close on drop (including unwind), so a failing
/// assertion cannot leak descriptors into the process fd oracle.
struct PipePair {
    read_end: OwnedFd,
    write_end: OwnedFd,
}

impl PipePair {
    fn new() -> Self {
        let mut fds = [0; 2];
        // SAFETY: `fds` points at two writable RawFd slots sized for pipe(2).
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "pipe creation failed");
        // SAFETY: pipe(2) returned two valid, distinct, exclusively owned fds.
        unsafe {
            Self {
                read_end: OwnedFd::from_raw_fd(fds[0]),
                write_end: OwnedFd::from_raw_fd(fds[1]),
            }
        }
    }

    fn read_fd(&self) -> i32 {
        self.read_end.as_raw_fd()
    }

    fn make_readable(&self) {
        let byte = [0x2Au8; 1];
        // SAFETY: the write end is live and exclusively owned here, and `byte`
        // is a valid 1-byte source for the length given.
        let written =
            unsafe { libc::write(self.write_end.as_raw_fd(), byte.as_ptr().cast(), byte.len()) };
        assert_eq!(written, 1, "pipe write failed");
    }
}

/// Owner-thread ledger snapshot, taken at an event-loop boundary.
fn snapshot() -> ResourceBalanceSnapshot {
    with_io_state(|state| {
        state.io_backend.flush();
        state.io_backend.resource_balance()
    })
}

/// Bounded wait for `predicate` over the shard's resource ledger.
///
/// The body sleeps between samples (1 ms of timer-wheel time) instead of
/// blocking, so the shard keeps draining. That drain is part of the contract,
/// not test scaffolding: the readiness backend deregisters inside `cancel`, so
/// its release is visible as soon as `Drop` returns, while io_uring releases at
/// the cancellation CQE, one owner drain later. Waiting for the ledger instead
/// of asserting instantaneous equality is what lets one test pin both backends —
/// the guard's promise is "retirement requested", and the bounded wait is where
/// the two backends' drain discipline becomes observably equivalent.
async fn wait_for(context: &str, predicate: impl Fn(&ResourceBalanceSnapshot) -> bool) {
    let deadline = Instant::now() + BUDGET;
    loop {
        let now = snapshot();
        if predicate(&now) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}: bounded wait expired with ledger {now:?} — the registration was \
             never retired, which is exactly the D24 abandonment this guard exists to make \
             unrepresentable"
        );
        timer::sleep(Duration::from_millis(1)).await;
    }
}

/// Bounded wait for the arm's retirement, then the exactly-once delta from its
/// armed state.
async fn wait_for_arm_release(context: &'static str, armed: &ResourceBalanceSnapshot) -> ArmDelta {
    wait_for(context, |now| {
        let delta = ArmDelta::between(armed, now);
        delta.leases_released >= 1 && delta.ops_released >= 1
    })
    .await;
    ArmDelta::between(armed, &snapshot())
}

/// One armed readiness registration must show up as exactly one lease and one
/// pending op, and its retirement must remove exactly one of each.
///
/// Deltas, not absolutes: a shard may legitimately own unrelated ledger entries
/// (a Linux worker arms its own wakeup poll into the same ledger), and the claim
/// under test is about *this* arm's pairing — one acquire, one release.
#[derive(Debug, Clone, Copy)]
struct ArmDelta {
    leases_released: i64,
    leases_held: i64,
    ops_released: i64,
    ops_live: i64,
    leases_acquired: i64,
    ops_acquired: i64,
}

impl ArmDelta {
    fn between(before: &ResourceBalanceSnapshot, after: &ResourceBalanceSnapshot) -> Self {
        Self {
            leases_released: after.descriptor_leases_released as i64
                - before.descriptor_leases_released as i64,
            leases_held: after.descriptor_leases_held as i64 - before.descriptor_leases_held as i64,
            ops_released: after.pending_ops_released as i64 - before.pending_ops_released as i64,
            ops_live: after.pending_ops_live as i64 - before.pending_ops_live as i64,
            leases_acquired: after.descriptor_leases_acquired as i64
                - before.descriptor_leases_acquired as i64,
            ops_acquired: after.pending_ops_acquired as i64 - before.pending_ops_acquired as i64,
        }
    }

    fn assert_one_arm_acquired(self, context: &str) {
        assert_eq!(self.leases_acquired, 1, "{context}: lease installs");
        assert_eq!(self.ops_acquired, 1, "{context}: pending-op admissions");
        assert_eq!(self.leases_held, 1, "{context}: held leases");
        assert_eq!(self.ops_live, 1, "{context}: live pending ops");
    }

    fn assert_one_arm_released_exactly_once(self, context: &str) {
        assert_eq!(
            self.leases_released, 1,
            "{context}: lease reclaims (double-or-zero counting is a guard bug, not a \
             reason to weaken the ledger)"
        );
        assert_eq!(self.ops_released, 1, "{context}: pending-op reclaims");
        assert_eq!(self.leases_held, -1, "{context}: held leases");
        assert_eq!(self.ops_live, -1, "{context}: live pending ops");
        assert_eq!(
            self.leases_acquired, 0,
            "{context}: no extra lease installs"
        );
        assert_eq!(self.ops_acquired, 0, "{context}: no extra op admissions");
    }
}

/// The core pin: an arm dropped without ever being awaited retires its
/// registration, its pending op, and the descriptor lease behind them.
///
/// Mutation check (performed on this commit, then reverted): making
/// `ReadinessArm::drop` a no-op makes this test fail with the bounded-wait
/// message and `descriptor_leases_held = 1`, `pending_ops_live = 1`.
#[test]
fn dropping_an_armed_guard_without_awaiting_retires_the_registration() {
    let runtime = Runtime::new();
    let pipe = PipePair::new();
    runtime.block_on(async {
        let before = snapshot();
        let arm = with_io_state(|state| arm_readiness(state, pipe.read_fd(), libc::POLLIN as u32))
            .expect("readiness arm admitted on a live pipe");
        let armed = snapshot();
        ArmDelta::between(&before, &armed).assert_one_arm_acquired("armed arm");

        // The abandoned-owner shape: the value goes away with no `await`, no
        // explicit cancel, and no driver exit to sweep it up.
        drop(arm);

        // Retirement is requested by `Drop` and lands on the backend's own
        // schedule (inside `cancel` on the readiness backend, at the
        // cancellation CQE on io_uring), so the release is observed through the
        // bounded wait rather than assumed instantaneous.
        let released =
            wait_for_arm_release("guard drop (readiness registration retirement)", &armed).await;
        released
            .assert_one_arm_released_exactly_once("guard drop (readiness registration retirement)");
        // The arm's own lease and pending op are gone. `<=` rather than `==` so an
        // unrelated registration acquired while we waited (a Linux worker arms its
        // own wakeup poll) cannot make this observation flaky; the exactly-once
        // claim is carried by the deltas above.
        wait_for("guard drop", |s| {
            s.descriptor_leases_held <= before.descriptor_leases_held
                && s.pending_ops_live <= before.pending_ops_live
        })
        .await;
        assert_eq!(
            with_io_state(|state| state.io_backend.retained_descriptor_count()),
            0,
            "the arm's descriptor lease must be gone: a leftover lease is the \
             `close(2)`-never-issued half of D24"
        );
    });
}

/// Awaiting a ready arm consumes the obligation: the completion take releases
/// the slot, and the following `Drop` must not release it a second time.
///
/// Mutation note, measured rather than assumed: removing the `is_released` latch
/// so `Drop` always cancels does **not** change any ledger number — the
/// backend's terminal-reclaim path is already idempotent on token identity, so
/// `cancel_and_discard` for a token whose slot is gone does nothing to count.
/// The latch is kept as defence in depth (on io_uring it avoids leaving a
/// `discarded` cpu-side marker for a token that will never complete), and the
/// exactly-once claim is pinned by the delta assertions below: a path that
/// really released twice would report `released == 2`, one that released zero
/// times would report `released == 0`.
#[test]
fn awaiting_a_ready_arm_releases_exactly_once() {
    let runtime = Runtime::new();
    let pipe = PipePair::new();
    runtime.block_on(async {
        let before = snapshot();
        let mut arm =
            with_io_state(|state| arm_readiness(state, pipe.read_fd(), libc::POLLIN as u32))
                .expect("readiness arm admitted on a live pipe");
        let armed = snapshot();
        ArmDelta::between(&before, &armed).assert_one_arm_acquired("armed arm");

        // Make the registration fire, then consume it through the guard's own
        // `Future` impl under a bounded timeout.
        pipe.make_readable();
        let events = timer::timeout(BUDGET, &mut arm)
            .await
            .expect("armed readiness poll must fire within the budget")
            .expect("readiness completion");
        assert!(
            events & libc::POLLIN as u32 != 0,
            "expected POLLIN readiness, got {events:#x}"
        );
        assert!(arm.is_released(), "taking the completion releases the arm");

        let retired = snapshot();
        ArmDelta::between(&armed, &retired)
            .assert_one_arm_released_exactly_once("awaiting the ready arm");

        // Dropping the consumed arm must be a no-op, not a second release.
        drop(arm);
        let after_drop = snapshot();
        ArmDelta::between(&retired, &after_drop).assert_nothing_happened("drop after Ready");
    });
}

/// A rejected arm leaves nothing behind: no guard, no lease, no pending op.
#[test]
fn rejected_arm_leaves_no_registration() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let before = snapshot();
        // -1 is never a live descriptor, so the backend rejects the arm before
        // any table entry exists.
        let rejected = with_io_state(|state| arm_readiness(state, -1, libc::POLLIN as u32));
        assert!(rejected.is_err(), "arming on a dead descriptor must fail");
        let after = snapshot();
        ArmDelta::between(&before, &after).assert_nothing_happened("rejected arm");
        wait_for("rejected arm", |s| {
            s.descriptor_leases_held <= before.descriptor_leases_held
        })
        .await;
    });
}

/// The explicit release form reports the route it took, and that route for an
/// arm armed and released on the same thread is retirement in place.
#[test]
fn same_thread_release_reports_the_owner_thread_route() {
    let runtime = Runtime::new();
    let pipe = PipePair::new();
    runtime.block_on(async {
        let arm = with_io_state(|state| arm_readiness(state, pipe.read_fd(), libc::POLLIN as u32))
            .expect("readiness arm admitted on a live pipe");
        let route = arm.disarm();
        assert_eq!(
            route,
            ReleaseRoute::OwnerThread,
            "an arm dropped on the thread that armed it retires in place"
        );
        assert_eq!(
            unrouted_readiness_arm_releases(),
            0,
            "the owner-thread route must not fall through to the recorded-failure route"
        );
        wait_for("disarm", |s| s.descriptor_leases_held == 0).await;
    });
}

impl ArmDelta {
    fn assert_nothing_happened(self, context: &str) {
        assert_eq!(self.leases_released, 0, "{context}: lease reclaims");
        assert_eq!(self.ops_released, 0, "{context}: pending-op reclaims");
        assert_eq!(self.leases_held, 0, "{context}: held leases");
        assert_eq!(self.ops_live, 0, "{context}: live pending ops");
        assert_eq!(self.leases_acquired, 0, "{context}: lease installs");
        assert_eq!(self.ops_acquired, 0, "{context}: op admissions");
    }
}
