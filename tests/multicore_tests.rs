#[cfg(test)]
mod tests {
    use rust_miniss::timer::*;
    use std::{task::*, time::*};

    fn init_tracing() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .try_init();
    }

    fn create_test_waker() -> Waker {
        Waker::noop().clone()
    }

    #[test]
    fn test_wheel_insert_cancel_expire() {
        init_tracing();
        let mut wheel = TimerWheel::new(10, 1); // Small wheel for testing
        let now = Instant::now();

        // Test scheduling
        let waker = create_test_waker();
        let timer_id = wheel.schedule(now + Duration::from_millis(5), &waker);
        assert_eq!(wheel.pending_count(), 1);

        // Test cancelling
        assert!(wheel.cancel(timer_id));
        assert_eq!(wheel.pending_count(), 0);

        // Test expiry
        let mut ready = Vec::new();
        wheel.expire(now + Duration::from_millis(5), &mut ready);
        assert_eq!(ready.len(), 0);
    }
}

#[test]
fn test_timer_schedule_across_cpus() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(None).unwrap();
    let cpus_completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let (tx, rx) = std::sync::mpsc::channel();
    let cores = runtime.cpu_count();
    for core_id in 0..4 {
        let cpus_completed_clone = cpus_completed.clone();
        let tx_clone = tx.clone();
        runtime
            .start_on(core_id % cores, move || async move {
                // Simulate timer scheduling work on this CPU
                cpus_completed_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tx_clone.send(()).unwrap();
            })
            .unwrap();
    }

    let mut received_count = 0;
    for _ in 0..4 {
        rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        received_count += 1;
    }

    assert_eq!(received_count, 4);

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    runtime.join().unwrap();
}

#[test]
fn test_graceful_shutdown_no_leaks() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = rust_miniss::multicore::MultiCoreRuntime::new(Some(2)).unwrap();

    // Spawn a task to ensure there are active tasks when we drop the runtime
    runtime
        .start_on(0, || async {
            // Just a simple task that completes quickly
            std::thread::yield_now();
        })
        .unwrap();

    // Drop the runtime, which should trigger a graceful shutdown
    drop(runtime);

    // Allow some time for shutdown to complete
    std::thread::yield_now();

    // If we get here without hanging, the Drop implementation worked correctly
}

/// Integration tests for multi-core runtime functionality
use rust_miniss::*;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::{Duration, Instant};

#[path = "common/quiescent.rs"]
mod quiescent;

// A runtime owns worker threads and pins them to shard CPUs.  Serialize this
// binary's runtime tests so concurrent runtime startup/shutdown cannot make a
// passing test leave workers behind or contend on the same affinity plan.
static RUNTIME_TEST_LOCK: Mutex<()> = Mutex::new(());

fn runtime_test_lock() -> MutexGuard<'static, ()> {
    match RUNTIME_TEST_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn init_tracing() {
    // Initialize tracing to prevent panics in multi-threaded environment
    // Use try_init to avoid panic if already initialized
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
}

#[test]
fn test_multicore_basic_functionality() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    // Test basic properties
    assert_eq!(runtime.cpu_count(), 2);

    // Test spawning a simple task
    let counter = Arc::new(AtomicU32::new(0));
    let counter_clone = counter.clone();

    let (tx, rx) = mpsc::channel();
    runtime
        .start_on(0, move || async move {
            counter_clone.fetch_add(1, Ordering::Relaxed);
            tx.send(()).unwrap();
        })
        .unwrap();

    // Wait for task to complete
    rx.recv_timeout(Duration::from_millis(200)).unwrap();
    assert_eq!(counter.load(Ordering::Acquire), 1);

    runtime.shutdown().unwrap();
}

#[test]
fn test_spawn_local_requires_worker_core() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    let result = runtime.spawn_local(async {});
    assert!(result.is_err());

    runtime.shutdown().unwrap();
}

#[test]
fn test_spawn_local_runs_from_worker_core() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let (tx, rx) = mpsc::channel();

    let rt = runtime.clone();
    runtime
        .start_on(0, move || async move {
            let tx_inner = tx.clone();
            rt.spawn_local(async move {
                tx_inner.send(()).unwrap();
            })
            .unwrap();
        })
        .unwrap();

    rx.recv_timeout(Duration::from_millis(200)).unwrap();
    runtime.shutdown().unwrap();
}

#[test]
fn test_spawn_local_accepts_non_send_future() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let (tx, rx) = mpsc::channel();
    let rt = runtime.clone();
    runtime
        .start_on(0, move || async move {
            // Rc makes this future !Send; it must remain on the accepting
            // shard and never enter the cross-core message queue.
            let local = std::rc::Rc::new(7_u32);
            let tx_inner = tx.clone();
            rt.spawn_local(async move {
                tx_inner.send(*local).unwrap();
            })
            .unwrap();
        })
        .unwrap();

    assert_eq!(rx.recv_timeout(Duration::from_millis(200)).unwrap(), 7);
    runtime.shutdown().unwrap();
}

#[test]
fn test_runtime_metrics_snapshot_reports_each_core() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    let metrics = runtime
        .metrics_snapshot(Duration::from_millis(200))
        .unwrap();

    assert_eq!(metrics.cores.len(), 2);
    assert_eq!(metrics.cores[0].core_id, 0);
    assert_eq!(metrics.cores[1].core_id, 1);

    runtime.shutdown().unwrap();
}

#[test]
fn test_multicore_cross_cpu_communication() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(None).unwrap();

    let (tx, rx) = mpsc::channel();
    let cores = runtime.cpu_count();
    for core_id in 0..4 {
        let tx_clone = tx.clone();
        runtime
            .start_on(core_id % cores, move || async move {
                // Simulate some work
                std::thread::yield_now();
                tx_clone.send(1usize).unwrap();
            })
            .unwrap();
    }

    // Wait for all tasks to complete
    let mut results = Vec::new();
    for _ in 0..4 {
        results.push(rx.recv_timeout(Duration::from_millis(200)).unwrap());
    }

    assert_eq!(results.len(), 4);

    runtime.shutdown().unwrap();
}

#[test]
fn test_multicore_round_robin_distribution() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(None).unwrap();
    let task_counter = Arc::new(AtomicU32::new(0));

    let (tx, rx) = mpsc::channel();
    let cores = runtime.cpu_count();
    for core_id in 0..15 {
        let counter = task_counter.clone();
        let tx_clone = tx.clone();
        runtime
            .start_on(core_id % cores, move || async move {
                counter.fetch_add(1, Ordering::Relaxed);
                tx_clone.send(()).unwrap();
            })
            .unwrap();
    }

    // Wait for tasks to complete
    for _ in 0..15 {
        rx.recv_timeout(Duration::from_millis(200)).unwrap();
    }

    // Check that tasks were executed
    let total_tasks = task_counter.load(Ordering::Acquire);
    assert_eq!(total_tasks, 15, "Expected 15 tasks to be executed");

    runtime.shutdown().unwrap();
}

#[test]
fn test_multicore_block_on() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    // Test block_on with immediate value
    let result = runtime.block_on(async { 42 });
    assert_eq!(result, 42);

    // Test block_on with computation
    let result = runtime.block_on(async {
        let mut sum = 0;
        for i in 1..=10 {
            sum += i;
        }
        sum
    });
    assert_eq!(result, 55);

    runtime.shutdown().unwrap();
}

#[test]
fn test_multicore_error_handling() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    // Test invalid CPU count
    let result = MultiCoreRuntime::new(Some(0));
    assert!(result.is_err());

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    runtime.join().unwrap();
}

#[test]
fn test_multicore_zero_cpus_error() {
    let _test_lock = runtime_test_lock();
    let result = MultiCoreRuntime::new(Some(0));
    assert!(result.is_err());
}

#[test]
fn test_multicore_concurrent_spawning() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = Arc::new(MultiCoreRuntime::new(None).unwrap());
    let counter = Arc::new(AtomicU32::new(0));
    let mut handles = Vec::new();

    // Spawn multiple threads that each spawn tasks
    let cores = runtime.cpu_count();
    for _ in 0..4 {
        let runtime_clone = runtime.clone();
        let counter_clone = counter.clone();

        let handle = std::thread::spawn(move || {
            for task_index in 0..10 {
                let counter_inner = counter_clone.clone();
                runtime_clone
                    .start_on(task_index % cores, move || async move {
                        counter_inner.fetch_add(1, Ordering::Relaxed);
                    })
                    .unwrap();
            }
        });

        handles.push(handle);
    }

    // Wait for all spawning threads to complete
    for handle in handles {
        handle.join().unwrap();
    }

    // Wait for all tasks to complete - use a more reliable method
    // Since task execution is asynchronous, we need to wait longer
    for _ in 0..100 {
        if counter.load(Ordering::Acquire) == 40 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let final_count = counter.load(Ordering::Acquire);
    assert_eq!(
        final_count, 40,
        "Expected 40 tasks to complete, but only {final_count} completed"
    );

    // Shutdown the runtime
    runtime.shutdown().unwrap();
}

#[test]
fn test_multicore_optimal_cpu_count() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(None).unwrap();

    // Should use at least 1 CPU, and not more than available logical cores
    let cpu_count = runtime.cpu_count();
    assert!(cpu_count >= 1);
    assert!(cpu_count <= num_cpus::get());

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    runtime.join().unwrap();
}

#[test]
fn test_multicore_task_isolation() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    // Create data that should be isolated between CPUs
    let cpu0_data = Arc::new(AtomicU32::new(0));
    let cpu1_data = Arc::new(AtomicU32::new(0));

    let (tx, rx) = mpsc::channel();
    let cpu0_clone = cpu0_data.clone();
    let tx_clone = tx.clone();
    runtime
        .start_on(0, move || async move {
            for _ in 0..100 {
                cpu0_clone.fetch_add(1, Ordering::Relaxed);
            }
            tx_clone.send(()).unwrap();
        })
        .unwrap();

    let cpu1_clone = cpu1_data.clone();
    let tx_clone = tx.clone();
    runtime
        .start_on(1, move || async move {
            for _ in 0..50 {
                cpu1_clone.fetch_add(2, Ordering::Relaxed);
            }
            tx_clone.send(()).unwrap();
        })
        .unwrap();

    // Wait for tasks to complete
    for _ in 0..2 {
        rx.recv_timeout(Duration::from_millis(200)).unwrap();
    }

    assert_eq!(cpu0_data.load(Ordering::Acquire), 100);
    assert_eq!(cpu1_data.load(Ordering::Acquire), 100);

    runtime.shutdown().unwrap();
}

#[test]
fn test_multicore_graceful_shutdown() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(None).unwrap();
    let running_tasks = Arc::new(AtomicU32::new(0));

    let (tx, rx) = mpsc::channel();
    let cores = runtime.cpu_count();
    for core_id in 0..5 {
        let counter = running_tasks.clone();
        let tx_clone = tx.clone();
        runtime
            .start_on(core_id % cores, move || async move {
                counter.fetch_add(1, Ordering::Relaxed);
                // Simulate some work
                std::thread::yield_now();
                counter.fetch_sub(1, Ordering::Relaxed);
                tx_clone.send(()).unwrap();
            })
            .unwrap();
    }

    // Give tasks time to start
    for _ in 0..5 {
        rx.recv_timeout(Duration::from_millis(200)).unwrap();
    }

    // Graceful shutdown should wait for tasks to complete
    runtime.shutdown().unwrap();

    // All tasks should have completed
    assert_eq!(running_tasks.load(Ordering::Acquire), 0);
}

#[test]
fn test_shutdown_drains_running_timer_task() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let (tx, rx) = mpsc::channel();

    runtime
        .start_on(0, move || async move {
            rust_miniss::timer::sleep(Duration::from_millis(20)).await;
            tx.send(()).unwrap();
        })
        .unwrap();

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    runtime.join().unwrap();

    rx.recv_timeout(Duration::from_millis(500))
        .expect("shutdown did not drain the timer task");
}

#[test]
fn test_shutdown_deadline_escalates_permanently_pending_task() {
    let _test_lock = runtime_test_lock();
    let runtime = rust_miniss::multicore::MultiCoreRuntime::new(Some(1)).unwrap();
    runtime
        .start_on(0, || async {
            std::future::pending::<()>().await;
        })
        .unwrap();

    let started = std::time::Instant::now();
    runtime
        .shutdown_with_timeout(Duration::from_millis(20))
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "shutdown deadline did not return promptly"
    );
    // Dropping the last Arc joins the escalated worker and owns all driver
    // cleanup on the worker thread.
    drop(runtime);
}

/// Join a runtime before any assertion can unwind, so a failing expectation
/// never leaves worker threads behind.
struct RuntimeGuard(Arc<rust_miniss::multicore::MultiCoreRuntime>);

impl RuntimeGuard {
    fn new(cores: usize) -> Self {
        Self(rust_miniss::multicore::MultiCoreRuntime::new(Some(cores)).expect("create runtime"))
    }

    fn new_available() -> Self {
        Self(rust_miniss::multicore::MultiCoreRuntime::new(None).expect("create available runtime"))
    }

    fn runtime(&self) -> &rust_miniss::multicore::MultiCoreRuntime {
        &self.0
    }
}

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        let _ = self.0.shutdown_with_timeout(Duration::from_secs(1));
        let _ = self.0.join();
    }
}

/// A task that re-arms its own waker on every poll.
///
/// The signal measures *runnable* work, and a task that reschedules itself
/// stays in the ready queue. A task parked on a channel would drain out of the
/// ready queue and publish zero, which is the opposite of the load under test.
async fn run_until(release: Arc<AtomicBool>) {
    let mut released = false;
    std::future::poll_fn(move |context| {
        if released || release.load(Ordering::Acquire) {
            released = true;
            return Poll::Ready(());
        }
        context.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

#[test]
fn single_shard_runtime_pins_every_start_to_shard_zero() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    const TASKS: usize = 32;
    let guard = RuntimeGuard::new(1);
    let runtime = guard.runtime();

    let mut counts = [0_usize; 1];
    for _ in 0..TASKS {
        let task_id = runtime
            .start_on(0, || async {})
            .expect("start on single shard");
        assert_eq!(task_id.cpu_id(), 0, "single-shard runtime must not reroute");
        counts[task_id.cpu_id()] += 1;
    }
    assert_eq!(counts, [TASKS]);
}

#[test]
fn start_on_ignores_the_ready_hint_and_pins_exactly() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    const PER_SHARD: usize = 16;
    let guard = RuntimeGuard::new_available();
    let runtime = guard.runtime();
    let shard_count = runtime
        .metrics_snapshot(Duration::from_secs(1))
        .expect("read available shard count")
        .cores
        .len();
    assert!(shard_count >= 2, "start_on pinning requires two shards");
    let release = Arc::new(AtomicBool::new(false));

    // Pin an identical self-re-arming load to shards 0 and 1, so the hint
    // cannot break the tie and `start_on` is the only thing keeping tasks where
    // the caller asked.
    for core_id in [0_usize, 1] {
        for _ in 0..PER_SHARD {
            let release = release.clone();
            runtime
                .start_on(core_id, move || run_until(release.clone()))
                .expect("pin task");
        }
    }

    let mut counts = vec![0_usize; shard_count];
    for core_id in 0..shard_count {
        let task_id = runtime
            .start_on(core_id, || async {})
            .expect("pinned start admitted");
        counts[task_id.cpu_id()] += 1;
    }
    assert_eq!(counts, vec![1; shard_count]);

    release.store(true, Ordering::Release);
}

#[test]
fn steady_state_thread_inventory_is_exactly_the_workers() {
    let _test_lock = runtime_test_lock();
    const SHARDS: usize = 2;
    let runtime = MultiCoreRuntime::new(Some(SHARDS)).unwrap();
    // Let every worker reach its event loop; any late-spawned helper would
    // have to exist by now.
    std::thread::sleep(Duration::from_millis(50));

    let mut names = runtime.owned_thread_names();
    names.sort();
    let expected: Vec<String> = (0..SHARDS)
        .map(|core_id| format!("miniss-core-{core_id}"))
        .collect();
    assert_eq!(
        names, expected,
        "the runtime must own exactly its worker threads"
    );
    assert_eq!(
        runtime.core_metrics_slot_count(),
        SHARDS,
        "one single-writer metrics slot per shard"
    );

    #[cfg(target_os = "linux")]
    {
        let mut miniss_core_threads = 0usize;
        for entry in std::fs::read_dir("/proc/self/task").expect("read /proc/self/task") {
            let entry = entry.expect("read task entry");
            let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
            let name = comm.trim();
            if name.starts_with("miniss-") {
                assert!(
                    name.starts_with("miniss-core-"),
                    "unexpected non-worker miniss thread {name:?} at steady state"
                );
                miniss_core_threads += 1;
            }
        }
        assert!(
            miniss_core_threads >= SHARDS,
            "expected at least {SHARDS} worker threads, found {miniss_core_threads}"
        );
    }

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .unwrap();
    runtime.join().unwrap();
}

#[cfg(not(miri))]
#[test]
fn test_task_builder_spawn_multi_core() {
    let _test_lock = runtime_test_lock();
    let _ = rust_miniss::multicore::init_runtime(Some(2));

    let completed = Arc::new(AtomicBool::new(false));
    let completed_clone = completed.clone();

    let mut executor = rust_miniss::Executor::new();
    let handle = executor.spawn(async move {
        completed_clone.store(true, Ordering::Release);
        "hello from multicore"
    });

    executor.run();

    assert!(handle.is_finished());
    assert!(completed.load(Ordering::Acquire));
}

#[test]
fn escaped_waker_wakes_from_other_thread_and_late_wake_is_harmless() {
    let queue = Arc::new(crossbeam_queue::ArrayQueue::new(16));
    let (waker, state) =
        rust_miniss::waker::create_waker(rust_miniss::waker::TaskId(88), queue.clone());
    let thread_waker = waker.clone();
    std::thread::spawn(move || thread_waker.wake())
        .join()
        .unwrap();
    assert_eq!(queue.pop(), Some(rust_miniss::waker::TaskId(88)));
    state.deactivate();
    waker.wake_by_ref();
    assert_eq!(queue.pop(), None);
}

#[test]
fn escaped_wake_race_with_task_retirement_cannot_revive_reused_slot() {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    struct PendingUntil {
        ready: Arc<AtomicBool>,
        waker: Arc<parking_lot::Mutex<Option<Waker>>>, // arch-audit: allow
    }

    impl Future for PendingUntil {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if self.ready.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                *self.waker.lock() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    let mut executor = rust_miniss::Executor::with_task_capacity(1);
    let ready = Arc::new(AtomicBool::new(false));
    let saved_waker = Arc::new(parking_lot::Mutex::new(None)); // arch-audit: allow
    executor.spawn(PendingUntil {
        ready: ready.clone(),
        waker: saved_waker.clone(),
    });
    assert!(executor.tick(), "initial task was not polled");

    let stale_waker = saved_waker
        .lock()
        .take()
        .expect("task did not publish its waker");
    let producer_done = Arc::new(AtomicBool::new(false));
    let wake_thread = {
        let producer_done = producer_done.clone();
        std::thread::spawn(move || {
            for _ in 0..10_000 {
                stale_waker.wake_by_ref();
                std::thread::yield_now();
            }
            stale_waker.wake_by_ref();
            producer_done.store(true, Ordering::Release);
        })
    };

    ready.store(true, Ordering::Release);
    for _ in 0..20_000 {
        executor.tick();
        if producer_done.load(Ordering::Acquire) && executor.task_count() == 0 {
            break;
        }
        std::thread::yield_now();
    }
    wake_thread.join().expect("wake thread panicked");
    assert_eq!(executor.task_count(), 0, "task was not retired");

    let replacement_ran = Arc::new(AtomicBool::new(false));
    let replacement_flag = replacement_ran.clone();
    executor.spawn(async move {
        replacement_flag.store(true, Ordering::Release);
    });
    executor.run();
    assert!(replacement_ran.load(Ordering::Acquire));
    assert_eq!(executor.task_count(), 0);
}

#[test]
fn loaded_shutdown_helper_asserts_snapshot_and_fd_quiescence() {
    let _test_lock = runtime_test_lock();
    let guard = quiescent::QuiescenceGuard::start(Some(2));
    guard
        .runtime()
        .start_on(0, || async {
            rust_miniss::timer::sleep(Duration::from_millis(5)).await;
        })
        .expect("helper probe task admitted");
    guard.finish_quiescent("lib quiescence helper");
}

#[test]
fn test_runtime_creation() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let stats = runtime.stats();
    assert_eq!(stats.num_cores, 2);
    assert!(!stats.is_shutdown);
}

#[test]
#[cfg(target_os = "linux")]
fn parked_shards_shut_down_and_join() {
    let _test_lock = runtime_test_lock();
    for _ in 0..16 {
        let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
        for core in 0..2 {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !runtime.core_is_sleeping(core) {
                assert!(
                    Instant::now() < deadline,
                    "core {core} did not enter the parked state"
                );
                std::thread::yield_now();
            }
        }
        runtime.shutdown().unwrap();
        runtime.join().unwrap();
    }
}

#[test]
fn test_task_execution() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter_clone = counter.clone();

    let _task_id = runtime
        .start_on(0, move || async move {
            counter_clone.fetch_add(1, Ordering::Release);
        })
        .unwrap();

    std::thread::sleep(Duration::from_millis(100));

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    match Arc::try_unwrap(runtime) {
        Ok(rt) => rt.join().unwrap(),
        Err(_) => panic!("Failed to get unique ownership of runtime"),
    }

    assert_eq!(counter.load(Ordering::Acquire), 1);
}

#[test]
fn spawn_local_above_poll_budget_uses_ready_queue_without_starvation() {
    let _test_lock = runtime_test_lock();
    const LOCAL_TASKS: usize = 256;
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let worker_runtime = Arc::clone(&runtime);
    let (completed_tx, completed_rx) = std::sync::mpsc::channel();

    runtime
        .start_on(0, move || async move {
            for task_number in 0..LOCAL_TASKS {
                let local_only = std::rc::Rc::new(std::cell::Cell::new(false));
                let completed_tx = completed_tx.clone();
                worker_runtime
                    .spawn_local(async move {
                        local_only.set(true);
                        completed_tx
                            .send(task_number)
                            .expect("completion receiver remains live");
                    })
                    .expect("local task admitted");
            }
        })
        .unwrap();

    let mut observed = vec![false; LOCAL_TASKS];
    for _ in 0..LOCAL_TASKS {
        let task_number = completed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("every local task must make progress");
        observed[task_number] = true;
    }
    assert!(observed.into_iter().all(|completed| completed));

    runtime.shutdown().unwrap();
    match Arc::try_unwrap(runtime) {
        Ok(rt) => rt.join().unwrap(),
        Err(_) => panic!("Failed to get unique ownership of runtime"),
    }
}

#[test]
fn test_shutdown() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    runtime.shutdown().unwrap();
    match Arc::try_unwrap(runtime) {
        Ok(rt) => rt.join().unwrap(),
        Err(_) => panic!("Failed to get unique ownership of runtime"),
    }
}

#[test]
fn shutdown_with_timeout_waits_for_worker_exit_ack() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    match Arc::try_unwrap(runtime) {
        Ok(rt) => rt.join().unwrap(),
        Err(_) => panic!("Failed to get unique ownership of runtime"),
    }
}

#[test]
fn concurrent_shutdown_calls_are_idempotent() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let callers = (0..4)
        .map(|_| {
            let runtime = Arc::clone(&runtime);
            std::thread::spawn(move || {
                runtime
                    .shutdown_with_timeout(Duration::from_secs(1))
                    .unwrap();
            })
        })
        .collect::<Vec<_>>();

    for caller in callers {
        caller.join().expect("shutdown caller panicked");
    }
    runtime.join().unwrap();
}

#[test]
fn shutdown_publishes_explicit_lifecycle_phases() {
    use rust_miniss::multicore::ShutdownPhase;
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    assert_eq!(runtime.stats().shutdown_phase, ShutdownPhase::Running);
    runtime.shutdown().unwrap();
    assert!(matches!(
        runtime.stats().shutdown_phase,
        ShutdownPhase::Cancelling | ShutdownPhase::DrainingIo
    ));
    runtime.join().unwrap();
    assert_eq!(runtime.stats().shutdown_phase, ShutdownPhase::Joined);
}

#[test]
fn admission_rejects_spawn_after_shutdown_cutoff() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    runtime.shutdown().unwrap();
    assert!(runtime.start_on(0, || async {}).is_err());
    match Arc::try_unwrap(runtime) {
        Ok(rt) => rt.join().unwrap(),
        Err(_) => panic!("Failed to get unique ownership of runtime"),
    }
}

#[test]
fn termination_snapshot_is_zero_after_join() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    runtime
        .start_on(0, || async {
            rust_miniss::timer::sleep(Duration::from_secs(5)).await;
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    runtime
        .shutdown_with_timeout(Duration::from_millis(50))
        .unwrap();
    match Arc::try_unwrap(runtime) {
        Ok(runtime) => {
            runtime.join().unwrap();
            let snapshot = runtime.termination_snapshot().unwrap();
            assert!(snapshot.all_zero(), "non-zero termination: {snapshot:?}");
        }
        Err(_) => panic!("Failed to get unique ownership of runtime"),
    }
}

#[test]
#[cfg(target_os = "linux")]
fn cross_core_spawn_wakes_a_parked_worker() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !runtime.core_is_sleeping(1) {
        assert!(
            Instant::now() < deadline,
            "target worker did not enter the parked state"
        );
        std::thread::yield_now();
    }

    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    runtime
        .start_on(1, move || async move {
            completed_tx
                .send(std::thread::current().name().map(str::to_owned))
                .expect("completion receiver remains live");
        })
        .unwrap();

    let worker_name = completed_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("parked worker was not woken by cross-core admission");
    assert_eq!(worker_name.as_deref(), Some("miniss-core-1"));

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    runtime.join().unwrap();
}

#[test]
fn metrics_slots_do_not_extend_runtime_lifetime() {
    let _test_lock = runtime_test_lock();
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let _ = runtime.metrics_refresh(Duration::from_secs(2));
    let _ = runtime.metrics_view();
    let _ = runtime.metrics_snapshot(Duration::from_secs(1));

    runtime.shutdown().unwrap();
    let owned = Arc::try_unwrap(runtime)
        .expect("the metrics control plane must not hold the runtime alive");
    owned.join().unwrap();
}

#[test]
fn metrics_slot_publication_survives_a_concurrent_reader() {
    use rust_miniss::multicore::{CoreMetricsSlot, CoreMetricsSnapshot};
    const GENERATIONS: u64 = 20_000;
    let slot = Arc::new(CoreMetricsSlot::default());
    let writer_slot = Arc::clone(&slot);
    let writer = std::thread::spawn(move || {
        for generation in 1..=GENERATIONS {
            let snapshot = CoreMetricsSnapshot {
                tasks_spawned: generation,
                tasks_completed: 2 * generation,
                ..CoreMetricsSnapshot::default()
            };
            writer_slot.publish(&snapshot);
        }
    });

    let mut reads = 0u64;
    while !writer.is_finished() {
        let read = slot.load(0);
        reads += 1;
        assert!(
            read.tasks_spawned <= GENERATIONS,
            "fabricated tasks_spawned {}",
            read.tasks_spawned
        );
        assert!(
            read.tasks_completed <= 2 * GENERATIONS,
            "fabricated tasks_completed {}",
            read.tasks_completed
        );
    }
    writer.join().unwrap();

    let final_read = slot.load(0);
    assert_eq!(final_read.tasks_spawned, GENERATIONS);
    assert_eq!(final_read.tasks_completed, 2 * GENERATIONS);
    assert!(reads > 0, "the reader must have attempted reads");
}

#[test]
fn loop_boundary_publication_is_rate_limited_final_publication_is_not() {
    let _test_lock = runtime_test_lock();
    // SAFETY: lib tests may run in parallel, but no other test asserts publication
    // cadence; serialized under runtime_test_lock so no concurrent tests observe this.
    unsafe {
        std::env::set_var("MINISS_METRICS_PUBLISH_MIN_MS", "10000");
    }
    let runtime = MultiCoreRuntime::new(Some(1)).expect("rate-limit runtime");

    let deadline = Instant::now() + Duration::from_secs(2);
    while runtime.core_metrics_slot_seq(0).unwrap_or(0) < 2 {
        assert!(
            Instant::now() < deadline,
            "the worker never published its first turn"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let after_first = runtime.core_metrics_slot_seq(0).unwrap();
    assert_eq!(after_first % 2, 0, "the slot must rest on an even version");

    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        runtime.core_metrics_slot_seq(0).unwrap(),
        after_first,
        "a second publication ran inside the 10 s minimum interval"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        runtime.core_metrics_slot_seq(0).unwrap(),
        after_first,
        "a third publication ran inside the 10 s minimum interval"
    );

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .unwrap();
    runtime.join().unwrap();

    let final_seq = runtime.core_metrics_slot_seq(0).unwrap();
    assert_eq!(
        final_seq,
        after_first + 2,
        "the final publication must run exactly once despite the 10 s interval"
    );
    // SAFETY: restores default environment variable after test completion.
    unsafe {
        std::env::remove_var("MINISS_METRICS_PUBLISH_MIN_MS");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn cross_core_spawn_stress_keeps_bounded_admission_and_affinity() {
    let _test_lock = runtime_test_lock();
    const TASKS: usize = 256;
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !runtime.core_is_sleeping(1) {
        assert!(
            Instant::now() < deadline,
            "target worker did not enter the parked state"
        );
        std::thread::yield_now();
    }

    let (completed_tx, completed_rx) = std::sync::mpsc::sync_channel(TASKS);
    for task_id in 0..TASKS {
        let completed_tx = completed_tx.clone();
        runtime
            .start_on(1, move || async move {
                completed_tx
                    .send((task_id, std::thread::current().name().map(str::to_owned)))
                    .expect("completion receiver remains live");
            })
            .expect("bounded cross-core admission");
    }
    drop(completed_tx);

    let mut seen = vec![false; TASKS];
    for _ in 0..TASKS {
        let (task_id, worker_name) = completed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cross-core stress task did not complete");
        assert!(!seen[task_id], "task completed twice: {task_id}");
        seen[task_id] = true;
        assert_eq!(worker_name.as_deref(), Some("miniss-core-1"));
    }
    assert!(seen.into_iter().all(|completed| completed));

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    runtime.join().unwrap();
    assert!(runtime
        .termination_snapshot()
        .expect("termination snapshot")
        .all_zero());
}

#[test]
fn start_on_self_from_worker_task_does_not_deadlock() {
    let runtime = MultiCoreRuntime::new(Some(2)).expect("runtime");
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let rt = Arc::clone(&runtime);
    runtime
        .start_on(0, move || async move {
            assert_eq!(std::thread::current().name(), Some("miniss-core-0"));
            let res = rt.start_on(0, move || async move {
                done_tx.send(true).unwrap();
            });
            assert!(res.is_ok(), "start_on to current core must succeed");
        })
        .expect("initial start");

    assert!(
        done_rx.recv_timeout(Duration::from_millis(500)).is_ok(),
        "task started on self must execute without deadlock"
    );
    let _ = runtime.shutdown_with_timeout(Duration::from_secs(1));
    let _ = runtime.join();
}

#[test]
fn start_on_constructor_and_poll_panics_leave_owner_alive() {
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    runtime
        .start_on(0, || -> std::future::Ready<()> {
            panic!("foreign constructor")
        })
        .unwrap();
    runtime
        .start_on(0, || async { panic!("foreign poll") })
        .unwrap();
    let rt = runtime.clone();
    runtime
        .start_on(0, move || async move {
            // Catch the synchronous local constructor panic so the parent can
            // submit the remaining checks, not to hide a failed owner.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rt.start_on(0, || -> std::future::Ready<()> {
                    panic!("local constructor")
                })
            }));
            let local_constructor_panicked = result.is_err();
            rt.start_on(0, || async { panic!("local poll") }).unwrap();
            rt.start_on(0, move || async move {
                tx.send(local_constructor_panicked).unwrap();
            })
            .unwrap();
        })
        .unwrap();
    let alive = rx.recv_timeout(Duration::from_secs(2));
    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    let joined = runtime.join();
    assert!(joined.is_ok(), "recipe panic killed worker: {joined:?}");
    assert_eq!(
        alive.ok(),
        Some(true),
        "owner did not survive all four panic paths"
    );
}

#[test]
fn multicore_task_distribution() {
    let _test_lock = runtime_test_lock();
    let runtime = rust_miniss::MultiCoreRuntime::new(None).expect("create multicore runtime");

    let counters = Arc::new([
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ]);

    let cores = runtime.cpu_count();
    runtime.block_on(async {
        for i in 0..4 {
            let counters = counters.clone();
            runtime
                .start_on(i % cores, move || async move {
                    for _j in 0..250 {
                        counters[i].fetch_add(1, Ordering::Relaxed);
                    }
                })
                .expect("spawn task");
        }

        rust_miniss::timer::sleep(std::time::Duration::from_millis(50)).await;
    });

    runtime
        .shutdown_with_timeout(std::time::Duration::from_secs(1))
        .expect("multicore shutdown request");
    runtime.join().expect("multicore workers joined");

    let counts: Vec<_> = counters.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let total: usize = counts.iter().sum();
    assert_eq!(
        total, 1000,
        "expected 1000 total tasks, got {total} with counts {counts:?}"
    );
}

#[test]
fn multicore_sustained_cross_core_wake_pressure_drains_cleanly() {
    let _test_lock = runtime_test_lock();
    let runtime = rust_miniss::MultiCoreRuntime::new(None).expect("create multicore runtime");
    let shard_count = runtime
        .metrics_snapshot(Duration::from_secs(1))
        .expect("read available shard count")
        .cores
        .len();
    assert!(
        shard_count > 1,
        "cross-core pressure requires at least two shards"
    );
    let completed = Arc::new(AtomicUsize::new(0));
    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    const TASKS: usize = 1024;

    for index in 0..TASKS {
        let completed = completed.clone();
        let completed_tx = completed_tx.clone();
        runtime
            .start_on((index % (shard_count - 1)) + 1, move || async move {
                completed.fetch_add(1, Ordering::Relaxed);
                completed_tx
                    .send(())
                    .expect("completion receiver remains live");
            })
            .expect("cross-core task admission");
    }
    drop(completed_tx);
    for _ in 0..TASKS {
        completed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cross-core task did not complete");
    }
    assert_eq!(completed.load(Ordering::Acquire), TASKS);

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .expect("cross-core pressure shutdown request");
    runtime.join().expect("cross-core pressure workers joined");
    assert!(runtime
        .termination_snapshot()
        .expect("cross-core pressure termination snapshot")
        .all_zero());
}

#[test]
fn multicore_udp_owned_shards_exchange_and_close_cleanly() {
    let _test_lock = runtime_test_lock();
    let runtime = rust_miniss::MultiCoreRuntime::new(Some(2)).expect("create multicore runtime");
    let server_runtime = runtime.clone();
    let client_runtime = runtime.clone();
    let (addr_tx, addr_rx) = futures::channel::oneshot::channel();
    let (server_done_tx, server_done_rx) = std::sync::mpsc::channel();
    let (client_done_tx, client_done_rx) = std::sync::mpsc::channel();
    const MESSAGES: usize = 128;

    runtime
        .start_on(0, move || async move {
            let socket = rust_miniss::net::AsyncUdpSocket::bind(
                "127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap(),
            )
            .expect("bind server UDP socket");
            let socket = Arc::new(socket);
            let addr = socket.local_addr().expect("server UDP address");
            addr_tx.send(addr).expect("client shard remains live");

            let mut completions = Vec::with_capacity(MESSAGES);
            for _ in 0..MESSAGES {
                let socket = socket.clone();
                let (done_tx, done_rx) = futures::channel::oneshot::channel();
                server_runtime
                    .spawn_local(async move {
                        let result = async {
                            let mut buffer = [0_u8; 64];
                            let (len, peer) = socket.recv_from(&mut buffer).await?;
                            if !buffer[..len].starts_with(b"udp-") {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "invalid UDP payload",
                                ));
                            }
                            socket.send_to(&buffer[..len], peer).await?;
                            Ok(String::from_utf8_lossy(&buffer[..len]).into_owned())
                        }
                        .await
                        .map_err(|error: std::io::Error| error.to_string());
                        let _ = done_tx.send(result);
                    })
                    .expect("admit concurrent server UDP task");
                completions.push(done_rx);
            }
            let mut payloads = Vec::with_capacity(MESSAGES);
            for completion in completions {
                payloads.push(
                    completion
                        .await
                        .expect("server UDP task result")
                        .expect("server UDP task succeeded"),
                );
            }
            payloads.sort();
            let mut expected = (0..MESSAGES)
                .map(|index| format!("udp-{index}"))
                .collect::<Vec<_>>();
            expected.sort();
            assert_eq!(payloads, expected, "server received an incomplete UDP set");
            server_done_tx.send(()).expect("server result receiver");
        })
        .expect("admit server shard task");

    runtime
        .start_on(1, move || async move {
            let server_addr = addr_rx.await.expect("server shard remains live");
            let mut completions = Vec::with_capacity(MESSAGES);
            for index in 0..MESSAGES {
                let (done_tx, done_rx) = futures::channel::oneshot::channel();
                client_runtime
                    .spawn_local(async move {
                        let result = async {
                            let socket = rust_miniss::net::AsyncUdpSocket::bind(
                                "127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap(),
                            )
                            .expect("bind client UDP socket");
                            let mut buffer = [0_u8; 64];
                            let payload = format!("udp-{index}");
                            socket.send_to(payload.as_bytes(), server_addr).await?;
                            let (len, peer) = socket.recv_from(&mut buffer).await?;
                            assert_eq!(peer, server_addr);
                            assert_eq!(&buffer[..len], payload.as_bytes());
                            Ok::<_, std::io::Error>(())
                        }
                        .await
                        .map_err(|error: std::io::Error| error.to_string());
                        let _ = done_tx.send(result);
                    })
                    .expect("admit concurrent client UDP task");
                completions.push(done_rx);
            }
            for completion in completions {
                completion
                    .await
                    .expect("client UDP task result")
                    .expect("client UDP task succeeded");
            }
            client_done_tx.send(()).expect("client result receiver");
        })
        .expect("admit client shard task");

    server_done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("server shard did not finish UDP exchange");
    client_done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("client shard did not finish UDP exchange");

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .expect("multicore UDP shutdown request");
    runtime.join().expect("multicore UDP workers joined");
    assert!(runtime
        .termination_snapshot()
        .expect("UDP termination snapshot")
        .all_zero());
}
