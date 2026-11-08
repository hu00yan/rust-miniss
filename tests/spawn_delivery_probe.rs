//! Deterministic probes for the invented-deadline discipline (owner verdict:
//! "那个一秒写死超时肯定是错的"). Pins the contract that foreign-thread
//! `spawn`/`cancel` return definitive delivery outcomes **without** waiting
//! for the owner shard to process its inbox — the old admission-ack wait
//! (`recv_timeout(1s)`, timeouts misreported as `RuntimeStopping`) must stay
//! dead. Reference shape per AGENTS.md MUST NOT #9 / MUST #10.

use std::future::Future;
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use rust_miniss::multicore::CancelOutcome;
use rust_miniss::MultiCoreRuntime;

/// One poll that busy-spins for `duration` without ever yielding: while it
/// runs, the shard thread is stuck inside a single `poll` and cannot process
/// its inbox, so any invented admission-ack wait would block for the full
/// duration. Deterministic by construction: the spin is wall-clock bounded
/// and the assertion margins (100 ms vs >= 280 ms) are wide.
fn busy_spin_poll(duration: Duration) -> impl Future<Output = ()> {
    futures::future::poll_fn(move |_cx| {
        let start = Instant::now();
        while start.elapsed() < duration {
            std::hint::spin_loop();
        }
        Poll::Ready(())
    })
}

/// Give the shard a bounded moment to admit and start the previous task.
fn settle() {
    std::thread::sleep(Duration::from_millis(20));
}

#[test]
fn foreign_spawn_returns_while_owner_shard_is_busy() {
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();

    runtime
        .spawn_on(0, busy_spin_poll(Duration::from_millis(300)))
        .expect("spawn spin task");
    settle();

    // The shard is now stuck inside the spin's single poll for ~300ms.
    let start = Instant::now();
    runtime
        .spawn_on(0, async {})
        .expect("foreign spawn must deliver");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(100),
        "foreign spawn blocked for {elapsed:?} waiting for shard admission: \
         the invented admission-ack deadline came back",
    );

    runtime
        .shutdown_with_timeout(Duration::from_secs(3))
        .expect("shutdown");
    runtime.join().expect("join");
}

#[test]
fn cancel_outcome_returns_while_owner_shard_is_busy() {
    use rust_miniss::multicore::CancelOutcome as CO;
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();

    let task = runtime
        .spawn_on(0, async { std::future::pending::<()>().await })
        .expect("spawn pending task");
    settle();

    runtime
        .spawn_on(0, busy_spin_poll(Duration::from_millis(300)))
        .expect("spawn spin task");
    settle();

    // The shard is stuck spinning for ~300ms; a cancel must still return its
    // definitive delivery outcome immediately instead of blocking on the
    // owner's acknowledgement and misreporting a timeout as RuntimeStopping.
    let start = Instant::now();
    let outcome = runtime.cancel_task_outcome(task).expect("cancel outcome");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(100),
        "cancel blocked for {elapsed:?} waiting for the owner's acknowledgement: \
         the invented 1s deadline came back",
    );
    assert!(
        matches!(outcome, CO::Accepted | CO::Backpressured),
        "delivery outcome must not fabricate RuntimeStopping on a live runtime, got {outcome:?}",
    );

    // The pending task holds a wheel-free future; force escalation drops it.
    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("shutdown");
    runtime.join().expect("join");
}

/// TaskId payloads are `Copy`; keep a pinned reference alive so the probe
/// compiles on toolchains that warn about unused Pin imports otherwise.
#[allow(dead_code)]
fn _pin_alive(_p: Pin<&mut ()>) {}
