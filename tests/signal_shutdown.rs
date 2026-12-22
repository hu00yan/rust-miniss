//! `SIGTERM` → drain → stop → exit, exercised with a real process signal.
//!
//! This module holds exactly **one** test on purpose: signal dispositions are
//! process-wide, so a second test in the same binary could replace the handler
//! the first one is about to exercise. Each phase therefore installs its own
//! handler and finishes before the next one starts.
//!
//! Every wait is bounded; a wedged drain is a failure with a diagnosis, not a
//! hung test process.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::bounded;
use rust_miniss::{timer, MultiCoreRuntime};

const BOUND: Duration = Duration::from_secs(5);

#[test]
fn sigterm_drains_before_workers_stop_and_bounds_the_drain() {
    // ── Phase 1: the drain hook runs while the workers are still polling ─────
    let runtime = MultiCoreRuntime::new(Some(2)).expect("create runtime");
    let ticks = Arc::new(AtomicU64::new(0));
    // Shard tasks that finish once the drain hook releases them: the graceful
    // shutdown that follows the drain then quiesces instead of waiting for an
    // endless task.
    let keep_ticking = Arc::new(AtomicBool::new(true));
    for core in 0..2 {
        let ticks = ticks.clone();
        let keep_ticking = keep_ticking.clone();
        runtime
            .start_on(core, move || async move {
                while keep_ticking.load(Ordering::Relaxed) {
                    ticks.fetch_add(1, Ordering::Relaxed);
                    timer::sleep(Duration::from_millis(2)).await;
                }
            })
            .expect("start ticker");
    }

    let (report_tx, report_rx) = bounded(1);
    let hook_ticks = ticks.clone();
    let hook_keep_ticking = keep_ticking.clone();
    runtime
        .install_graceful_signal_handler(BOUND, move || {
            let before = hook_ticks.load(Ordering::Relaxed);
            // A window in which the shard tickers can advance only if the
            // workers are still being polled.
            std::thread::sleep(Duration::from_millis(50));
            let after = hook_ticks.load(Ordering::Relaxed);
            // Release the shard tasks *after* the measurement, so the drain hook
            // observes live workers and the stop that follows can quiesce.
            hook_keep_ticking.store(false, Ordering::Relaxed);
            let _ = report_tx.send((before, after));
        })
        .expect("install the graceful signal handler");

    // SAFETY: sending SIGTERM to our own process is exactly what this pin
    // exercises; the runtime installed a handler for it immediately above.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGTERM);
    }

    let (before, after) = report_rx
        .recv_timeout(BOUND)
        .expect("the drain hook must run on SIGTERM");
    assert!(
        after > before,
        "workers must still be polling inside the drain hook: ticks went {before} -> {after}"
    );

    assert!(
        runtime.wait_for_shutdown_with_timeout(BOUND),
        "workers must stop once the drain hook returned"
    );
    runtime.join_with_timeout(BOUND).expect("join workers");

    // ── Phase 2: an overrunning drain hook cannot wedge shutdown ─────────────
    let runtime = MultiCoreRuntime::new(Some(1)).expect("create runtime");
    let hook_finished = Arc::new(AtomicBool::new(false));
    let hook_flag = hook_finished.clone();
    runtime
        .install_graceful_signal_handler(Duration::from_millis(50), move || {
            std::thread::sleep(Duration::from_millis(500));
            hook_flag.store(true, Ordering::Release);
        })
        .expect("install the graceful signal handler");

    // SAFETY: as above; this phase installs its own handler first.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGTERM);
    }

    assert!(
        runtime.wait_for_shutdown_with_timeout(BOUND),
        "a drain hook that overruns its window must still stop the workers"
    );
    assert!(
        !hook_finished.load(Ordering::Acquire),
        "shutdown must not wait for the wedged drain hook itself"
    );
    runtime.join_with_timeout(BOUND).expect("join workers");
}
