//! Deterministic probes for the timer-wheel residual in
//! `docs/review/runtime-safety-findings.md` #50 (the QUIC real leg retained
//! 1-2 wheel entries at termination, load-sensitively). Each probe reproduces
//! one mechanism in a single run — no repeated-run fishing.
//!
//! These are Tier 2 tests (threads, wall clock) and stay out of `just fast`.

use std::future::Future;
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use rust_miniss::timer::SleepFuture;
use rust_miniss::MultiCoreRuntime;

/// Poll `sleep` exactly once so it registers on the current thread's timer
/// wheel, then hand the registered future back for the caller to move/drop.
async fn registered_sleep(deadline: Duration) -> SleepFuture {
    let mut sleep = SleepFuture::new(deadline);
    futures::future::poll_fn(|cx| {
        let _ = Pin::new(&mut sleep).poll(cx);
        Poll::Ready(())
    })
    .await;
    sleep
}

#[test]
fn sleep_registered_on_shard_dropped_on_foreign_thread_leaves_no_residual() {
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<SleepFuture>();

    runtime
        .start_on(0, move || async move {
            let sleep = registered_sleep(Duration::from_secs(60)).await;
            // Hand the registered future to the test thread, which drops it
            // off the owning shard: `SleepFuture::drop`'s cancel can only
            // reach the current thread's wheel, so the entry can only be
            // cleaned up if the cancel is routed to the origin shard.
            let _ = tx.send(sleep);
        })
        .expect("spawn failed");

    let foreign = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("registered future not delivered");
    // The foreign drop happens strictly BEFORE shutdown starts, so any
    // residual in the snapshot below is attributable to it.
    drop(foreign);

    runtime
        .shutdown_with_timeout(Duration::from_secs(3))
        .expect("shutdown");
    runtime.join().expect("join");
    let snapshot = runtime.termination_snapshot().expect("snapshot");
    assert_eq!(
        snapshot.cores[0].timer_count, 0,
        "wheel entry leaked: a SleepFuture registered on the shard was dropped on a \
         foreign thread and its cancel never reached the owning wheel"
    );
}

#[test]
fn sleep_registered_and_dropped_on_owner_shard_is_clean() {
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<()>();

    runtime
        .start_on(0, move || async move {
            let sleep = registered_sleep(Duration::from_secs(60)).await;
            // Dropped exactly where it was registered: the direct
            // `cancel_timer_waker` path must clean it up.
            drop(sleep);
            tx.send(()).expect("test channel");
        })
        .expect("spawn failed");

    rx.recv_timeout(Duration::from_secs(5))
        .expect("task did not finish");

    runtime
        .shutdown_with_timeout(Duration::from_secs(3))
        .expect("shutdown");
    runtime.join().expect("join");
    let snapshot = runtime.termination_snapshot().expect("snapshot");
    assert_eq!(
        snapshot.cores[0].timer_count, 0,
        "owner-thread drop leaked a wheel entry"
    );
}

#[test]
fn naturally_expired_timer_leaves_no_residual() {
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<()>();

    runtime
        .start_on(0, move || async move {
            rust_miniss::timer::sleep(Duration::from_millis(50)).await;
            tx.send(()).expect("test channel");
        })
        .expect("spawn failed");

    rx.recv_timeout(Duration::from_secs(5))
        .expect("task did not finish");

    runtime
        .shutdown_with_timeout(Duration::from_secs(3))
        .expect("shutdown");
    runtime.join().expect("join");
    let snapshot = runtime.termination_snapshot().expect("snapshot");
    assert_eq!(
        snapshot.cores[0].timer_count, 0,
        "a fired timer left a residual wheel entry"
    );
}

/// Two independent wheels deliberately mint the same slot/key/generation.
/// A foreign drop must never interpret that identity against the current wheel.
#[test]
fn foreign_sleep_drop_does_not_cancel_colliding_local_timer() {
    use rust_miniss::cpu::{CpuIoState, RuntimeContextGuard};
    use rust_miniss::timer::TimerWheel;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let owner = std::thread::spawn(move || {
        let io = CpuIoState::default();
        let mut wheel = TimerWheel::new(2, 3_600_000);
        // SAFETY: both owners outlive the guard and remain on this thread.
        let guard = unsafe { RuntimeContextGuard::enter(&io, &mut wheel, None, None) };
        let sleep = futures::executor::block_on(registered_sleep(Duration::from_secs(60))); // arch-audit: allow test control-plane poll, no blocking future
        drop(guard);
        tx.send(sleep).unwrap();
    });
    let foreign = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    owner.join().unwrap();
    let io = CpuIoState::default();
    let mut wheel = TimerWheel::new(2, 3_600_000);
    // SAFETY: both owners outlive the guard and remain on this thread.
    let guard = unsafe { RuntimeContextGuard::enter(&io, &mut wheel, None, None) };
    let local = futures::executor::block_on(registered_sleep(Duration::from_secs(60))); // arch-audit: allow test control-plane poll, no blocking future
    drop(foreign);
    drop(guard);
    let remaining = wheel.pending_count();
    drop(local);
    assert_eq!(
        remaining, 1,
        "foreign drop cancelled the colliding local timer"
    );
}
