//! Chaos probe: a shard frozen for seconds inside a single poll.
//!
//! Fault primitive: one `poll` that busy-spins without yielding — the shard
//! event loop cannot process its inbox, timers, or shutdown flags for the
//! whole duration. Deterministic and user-space only (a real freeze would
//! need ptrace or a cgroup freezer; SIGSTOP cannot target a single thread —
//! it stops the whole thread group).
//!
//! Pinned contracts under freeze (Linux/io_uring leg per the Linux-first
//! directive):
//! 1. foreign task admission returns its definitive delivery outcome within
//!    bounded time (the invented 1s deadline must not come back);
//! 2. `shutdown_with_timeout` stays bounded and escalates;
//! 3. finding #53 fix pin: `join_with_timeout` is bounded — while a shard is
//!    frozen it must return `Err` within its escalation budget instead of
//!    stretching past the caller's deadline, and once the freeze ends it
//!    succeeds;
//! 4. after the freeze ends, the termination snapshot is fully quiesced —
//!    no permanent damage.
//!
//! Oracle dedup: the snapshot half is `probe::assert_termination_quiescent`
//! (the shared `all_zero` family) rather than hand-rolled ledger asserts; the
//! `QuiescenceGuard` does not fit this test because shutdown and the bounded
//! join must run mid-freeze inside the body, which `finish_quiescent` does
//! not support.

#[path = "common/probe.rs"]
mod probe;

#[cfg(target_os = "linux")]
#[test]
fn chaos_five_second_shard_freeze() {
    use std::time::{Duration, Instant};

    use rust_miniss::MultiCoreRuntime;

    use probe::{assert_termination_quiescent, busy_spin_poll};
    if std::env::var("MINISS_CHAOS_FREEZE").as_deref() != Ok("1") {
        eprintln!("explicit chaos gate only: run just chaos-freeze");
        return;
    }
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();

    // A permanently-pending task: force escalation must drop it cleanly.
    runtime
        .start_on(0, || async { std::future::pending::<()>().await })
        .expect("spawn pending task");

    // Freeze the only shard for 5 seconds inside one poll.
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    runtime
        .start_on(0, move || {
            busy_spin_poll(Duration::from_secs(5), entered_tx)
        })
        .expect("spawn spin task");
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("owner did not enter frozen poll");

    // 1. Delivery semantics hold during the freeze.
    let start = Instant::now();
    runtime
        .start_on(0, || async {})
        .expect("deliver during freeze");
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "spawn blocked {:?} during shard freeze",
        start.elapsed()
    );

    // 2. Bounded shutdown escalates and returns despite the frozen shard.
    let start = Instant::now();
    runtime
        .shutdown_with_timeout(Duration::from_millis(500))
        .expect("bounded shutdown");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "shutdown_with_timeout returned late ({:?})",
        start.elapsed()
    );

    // 3. Finding #53 fix pin: the bounded join must FAIL while the shard is
    //    still inside the 5s poll — bounded by its own escalation budget
    //    (two windows), never stretched to the freeze duration.
    let start = Instant::now();
    let join_result = runtime.join_with_timeout(Duration::from_secs(1));
    let elapsed = start.elapsed();
    assert!(
        join_result.is_err(),
        "join_with_timeout succeeded while the shard was still frozen — \
         either the freeze primitive no longer blocks the shard or the \
         bounded-join contract regressed; investigate"
    );
    assert!(
        elapsed < Duration::from_millis(3500),
        "join_with_timeout stretched to {elapsed:?} during the freeze; \
         the caller's budget (2 escalation windows of 1s) was exceeded"
    );

    // 4. The spin ends (~5s from its start); the bounded join then succeeds.
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        match runtime.join_with_timeout(Duration::from_secs(1)) {
            Ok(()) => break,
            Err(err) => {
                assert!(
                    Instant::now() < deadline,
                    "bounded join never succeeded after the freeze ended: {err:?}"
                );
            }
        }
    }

    assert_termination_quiescent(&runtime, "chaos shard freeze");
}
