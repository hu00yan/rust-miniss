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
//! 1. foreign spawn and cancel return definitive delivery outcomes within
//!    bounded time (the invented 1s deadline must not come back);
//! 2. `shutdown_with_timeout` stays bounded and escalates;
//! 3. after the freeze ends, `join` completes and the termination snapshot
//!    is fully quiesced — no permanent damage.
//!
//! KNOWN GAP (deliberately pinned as documentation, not asserted as fixed):
//! `MultiCoreRuntime::join` has no bounded variant, so while a shard is
//! frozen join cannot complete. Recorded as a chaos finding; a
//! `join_with_timeout` would close it. The test observes the gap instead of
//! widening any timeout to hide it (AGENTS.md MUST NOT #9).

use std::future::Future;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use rust_miniss::multicore::CancelOutcome;
use rust_miniss::MultiCoreRuntime;

fn busy_spin_poll(duration: Duration) -> impl Future<Output = ()> {
    futures::future::poll_fn(move |_cx| {
        let start = Instant::now();
        while start.elapsed() < duration {
            std::hint::spin_loop();
        }
        Poll::Ready(())
    })
}

#[cfg(target_os = "linux")]
#[test]
fn chaos_five_second_shard_freeze() {
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();

    // A permanently-pending task: force escalation must drop it cleanly.
    let task = runtime
        .spawn_on(0, async { std::future::pending::<()>().await })
        .expect("spawn pending task");
    std::thread::sleep(Duration::from_millis(20));

    // Freeze the only shard for 5 seconds inside one poll.
    runtime
        .spawn_on(0, busy_spin_poll(Duration::from_secs(5)))
        .expect("spawn spin task");
    std::thread::sleep(Duration::from_millis(20));

    // 1. Delivery semantics hold during the freeze.
    let start = Instant::now();
    runtime.spawn_on(0, async {}).expect("deliver during freeze");
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "spawn blocked {:?} during shard freeze",
        start.elapsed()
    );

    // 2. Cancel is delivery-outcome too.
    let start = Instant::now();
    let outcome = runtime.cancel_task_outcome(task).expect("cancel outcome");
    assert!(
        matches!(outcome, CancelOutcome::Accepted | CancelOutcome::Backpressured),
        "cancel fabricated {outcome:?} on a live runtime during freeze"
    );
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "cancel blocked {:?} during shard freeze",
        start.elapsed()
    );

    // 3. Bounded shutdown escalates and returns despite the frozen shard.
    let start = Instant::now();
    runtime
        .shutdown_with_timeout(Duration::from_millis(500))
        .expect("bounded shutdown");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "shutdown_with_timeout returned late ({:?})",
        start.elapsed()
    );

    // 4. KNOWN GAP observation: join cannot complete while the shard thread
    //    is inside the 5s poll. Assert it is still in progress after 1s
    //    (documents the missing bounded join), then verify it completes once
    //    the freeze ends and the snapshot is fully quiesced.
    let join_runtime = Arc::clone(&runtime);
    let join_handle = std::thread::spawn(move || join_runtime.join());
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        !join_handle.is_finished(),
        "join completed while the shard was still frozen — behavior changed; \
         investigate whether force escalation now interrupts the poll"
    );

    // The spin ends (~5s from its start); join completes afterwards.
    let joined = join_handle
        .join()
        .expect("join thread panicked")
        .expect("runtime join ok");

    let _ = joined;
    let snapshot = runtime.termination_snapshot().expect("snapshot");
    assert_eq!(
        snapshot.cores[0].timer_count, 0,
        "chaos run left timer residual"
    );
    for core in &snapshot.cores {
        assert_eq!(
            core.resources.pending_ops_live, 0,
            "chaos run left live I/O operations"
        );
        assert_eq!(
            core.resources.descriptor_leases_held, 0,
            "chaos run left descriptor leases held"
        );
    }
}
