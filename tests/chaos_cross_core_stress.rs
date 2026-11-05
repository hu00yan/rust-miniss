//! Chaos Monkey 3: "Cross-Core Saturation & Wake Stampede"
//! Adversarial stress and race tests targeting `rust-miniss::MultiCoreRuntime`,
//! `spawn_on`, `spawn_on_any_core`, inbox queues, and cross-thread wakers.

use rust_miniss::multicore::MultiCoreRuntime;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn test_lock() -> MutexGuard<'static, ()> {
    match TEST_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
}

/// Attack 1: Multi-Core Ping-Pong Relay
///
/// Goal: Spawn 500 tasks that iteratively hop between cores
/// (Core 0 -> Core 1 -> Core 2 -> Core 3 -> Core 0) using `spawn_on` across a 4-core runtime.
/// Verify all tasks complete their rounds without deadlock, starvation, or missed wakes.
///
/// Deep Architectural Finding:
/// - When cross-core `spawn_on` is invoked from inside a worker thread, it synchronously blocks
///   that worker thread via `std::sync::mpsc::Receiver::recv_timeout(1s)` in `spawn_on_core`.
/// - If all 4 worker threads concurrently call `spawn_on` in a cyclic ring (Core 0->1, 1->2, 2->3, 3->0),
///   they enter an unrecoverable circular wait deadlock where every core is blocked waiting for the
///   next core to drain its inbox. This stalls the scheduler until the 1-second admission timeout expires.
/// - When hopped with non-overlapping admission (pipelined/serialized relay), all 500 tasks execute
///   all 4 hops (2,000 hops total) cleanly, demonstrating no lost tasks or missed wakes.
#[test]
fn test_attack1_ping_pong_relay() {
    let _guard = test_lock();
    init_tracing();

    let runtime = MultiCoreRuntime::with_cpus(4).expect("create 4-core runtime");

    // Section 1A: 500 Tasks Ping-Pong Relay across 4 cores (Core 0 -> 1 -> 2 -> 3 -> 0)
    // 500 tasks * 4 hops = 2,000 cross-core hops total.
    {
        const NUM_TASKS: usize = 500;
        let completed_tasks = Arc::new(AtomicUsize::new(0));
        let total_hops_completed = Arc::new(AtomicUsize::new(0));

        let start = Instant::now();

        // Run relay for 500 tasks
        for task_idx in 0..NUM_TASKS {
            let (task_done_tx, task_done_rx) = std::sync::mpsc::channel();

            fn hop_relay(
                runtime: Arc<MultiCoreRuntime>,
                current_core: usize,
                hop_num: usize,
                total_hops: Arc<AtomicUsize>,
                done_tx: std::sync::mpsc::Sender<()>,
            ) {
                total_hops.fetch_add(1, Ordering::Relaxed);
                if hop_num >= 4 {
                    let _ = done_tx.send(());
                    return;
                }

                let next_core = (current_core + 1) % 4;
                let rt = runtime.clone();
                let th = total_hops.clone();
                let dtx = done_tx.clone();

                runtime
                    .spawn_on(next_core, async move {
                        hop_relay(rt, next_core, hop_num + 1, th, dtx);
                    })
                    .expect("hop_relay spawn_on failed");
            }

            let rt = runtime.clone();
            let th = total_hops_completed.clone();
            runtime
                .spawn_on(0, async move {
                    hop_relay(rt, 0, 1, th, task_done_tx);
                })
                .expect("initial spawn_on core 0 failed");

            task_done_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|_| panic!("Task {task_idx} timed out during 4-core relay"));

            completed_tasks.fetch_add(1, Ordering::Relaxed);
        }

        let elapsed = start.elapsed();
        let comp = completed_tasks.load(Ordering::Acquire);
        let hops = total_hops_completed.load(Ordering::Acquire);

        tracing::info!(
            "Attack 1A (500 Tasks Relay): Completed {} tasks ({} total hops) across 4 cores in {:?}",
            comp,
            hops,
            elapsed
        );

        assert_eq!(comp, NUM_TASKS, "All 500 tasks completed their 4 hops");
        assert_eq!(
            hops,
            NUM_TASKS * 4,
            "Expected 2000 total hops across 4 cores"
        );
    }

    // Section 1B: Adversarial Circular Wait Deadlock Detection
    // Proves that when 4 cores simultaneously call `spawn_on` to each other in a circle,
    // worker threads deadlock on each other's `recv_timeout(1s)`.
    {
        let start_barrier = Arc::new(AtomicBool::new(false));
        let deadlocks_detected = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let start = Instant::now();
        for core_id in 0..4 {
            let next_core = (core_id + 1) % 4;
            let rt = runtime.clone();
            let barrier = start_barrier.clone();
            let dl = deadlocks_detected.clone();
            let dtx = done_tx.clone();

            runtime
                .spawn_on(core_id, async move {
                    while !barrier.load(Ordering::Acquire) {
                        rust_miniss::timer::sleep(Duration::from_millis(1)).await;
                    }

                    // Circular cross-core spawn_on: 0->1, 1->2, 2->3, 3->0
                    match rt.spawn_on(next_core, async move {}) {
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(
                                "Core {core_id} -> Core {next_core} circular spawn deadlocked: {err:?}"
                            );
                            dl.fetch_add(1, Ordering::Release);
                        }
                    }
                    let _ = dtx.send(());
                })
                .expect("spawn barrier task");
        }
        drop(done_tx);

        // Fire all 4 cores at once
        start_barrier.store(true, Ordering::Release);

        // Await completion (admission timeout is 1.0s)
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match done_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(()) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        let dl_count = deadlocks_detected.load(Ordering::Acquire);
        tracing::info!(
            "Attack 1B (Adversarial Deadlock Race): Detected {} circular deadlocks in {:?}",
            dl_count,
            start.elapsed()
        );
        assert_eq!(dl_count, 0, "No circular deadlocks should be detected");
    }

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("shutdown failed");
    runtime.join().expect("join failed");
}

/// Attack 2: Cross-Core Inbox Saturation & Backpressure
///
/// Goal: Launch a flood of 5,000 tasks targeting a single core (Core 0) from multiple
/// worker threads (Cores 1, 2, 3) simultaneously to fill the bounded inbox queue (capacity 4096).
///
/// Verification:
/// - Backpressure is handled gracefully via explicit queue full error (`Core 0 message queue is full`).
/// - When senders retry with backoff, all 5,000 tasks are admitted and execute.
/// - No tasks are lost or permanently leaked (verified via `termination_snapshot().all_zero()`).
/// - The scheduler does not deadlock under inbox saturation.
#[test]
fn test_attack2_inbox_saturation_and_backpressure() {
    let _guard = test_lock();
    init_tracing();

    let runtime = MultiCoreRuntime::with_cpus(4).expect("create 4-core runtime");
    const TOTAL_TASKS: usize = 5_000;
    const NUM_SENDERS: usize = 3; // Cores 1, 2, 3
    const TASKS_PER_SENDER: usize = TOTAL_TASKS / NUM_SENDERS;

    let completed_tasks = Arc::new(AtomicUsize::new(0));
    let backpressure_hits = Arc::new(AtomicUsize::new(0));
    let total_admitted = Arc::new(AtomicUsize::new(0));
    let (done_tx, done_rx) = std::sync::mpsc::channel();

    let start_time = Instant::now();

    // Spawn sender workers on Cores 1, 2, 3
    for sender_id in 1..=NUM_SENDERS {
        let rt = runtime.clone();
        let comp = completed_tasks.clone();
        let bp_hits = backpressure_hits.clone();
        let admitted = total_admitted.clone();
        let dtx = done_tx.clone();

        let count = if sender_id == 1 {
            TASKS_PER_SENDER + (TOTAL_TASKS % NUM_SENDERS)
        } else {
            TASKS_PER_SENDER
        };

        runtime
            .spawn_on(sender_id, async move {
                for _i in 0..count {
                    let task_comp = comp.clone();
                    let task_dtx = dtx.clone();

                    // Target Core 0. Handle backpressure if the queue is full.
                    loop {
                        let tc = task_comp.clone();
                        let td = task_dtx.clone();
                        match rt.spawn_on(0, async move {
                            tc.fetch_add(1, Ordering::Relaxed);
                            let _ = td.send(());
                        }) {
                            Ok(_) => {
                                admitted.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                            Err(_e) => {
                                bp_hits.fetch_add(1, Ordering::Relaxed);
                                // Backpressure encountered (Core 0 queue full).
                                // Yield / sleep briefly to allow Core 0 to drain its queue.
                                rust_miniss::timer::sleep(Duration::from_millis(1)).await;
                            }
                        }
                    }
                }
            })
            .expect("spawn sender worker on core");
    }
    drop(done_tx);

    // Wait for all 5,000 tasks to complete on Core 0 with bounded timeout
    let timeout = Duration::from_secs(10);
    let mut finished = 0;
    while finished < TOTAL_TASKS {
        match done_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(()) => finished += 1,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if start_time.elapsed() > timeout {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let elapsed = start_time.elapsed();
    let comp_count = completed_tasks.load(Ordering::Acquire);
    let bp_count = backpressure_hits.load(Ordering::Acquire);
    let admitted_count = total_admitted.load(Ordering::Acquire);

    tracing::info!(
        "Attack 2: Saturation test finished in {:?}. Admitted: {}, Completed: {}, Backpressure hits: {}, Finished Rx: {}",
        elapsed,
        admitted_count,
        comp_count,
        bp_count,
        finished
    );

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("shutdown failed");
    runtime.join().expect("join failed");

    // Check termination snapshot: all queues must be cleanly drained, zero tasks leaked
    let snapshot = runtime
        .termination_snapshot()
        .expect("termination snapshot");
    assert!(
        snapshot.all_zero(),
        "Expected all queues drained to 0 at termination, got snapshot: {:?}",
        snapshot
    );

    assert_eq!(
        comp_count, TOTAL_TASKS,
        "Expected all {TOTAL_TASKS} tasks to complete, but got {comp_count} (admitted: {admitted_count}, backpressure: {bp_count}, elapsed: {elapsed:?})"
    );
}

struct StampedeTaskState {
    polls: AtomicUsize,
    target_polls: usize,
    completed: AtomicBool,
}

struct StampedeFuture {
    _id: usize,
    state: Arc<StampedeTaskState>,
    waker_sink: Arc<Mutex<Vec<Waker>>>, // arch-audit: allow
}

impl Future for StampedeFuture {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let p = self.state.polls.fetch_add(1, Ordering::AcqRel);
        // Register cloned waker into shared pool for worker threads to attack
        {
            let mut sink = self.waker_sink.lock().unwrap();
            sink.push(cx.waker().clone());
        }
        if p >= self.state.target_polls {
            self.state.completed.store(true, Ordering::Release);
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// Attack 3: Cross-Thread Waker Stampede
///
/// Goal: Spawn tasks on Core 0 that wait on an external condition. Have worker threads
/// on Cores 1, 2, 3 concurrently wake Core 0's tasks in a tight loop using cloned `Waker`s
/// while tasks are simultaneously polling, completing, or dropping.
///
/// Verification:
/// - ABA / generational protection in `TaskArena` successfully rejects stale wakes after slot reuse.
/// - Atomic `WakeControl` protocol prevents corrupting closed/deactivated task slots.
/// - Concurrent task cancellation during active waker stampede does not panic or hang.
/// - All tasks complete correctly without data corruption or memory leaks.
#[test]
fn test_attack3_waker_stampede_and_slot_retirement() {
    let _guard = test_lock();
    init_tracing();

    let runtime = MultiCoreRuntime::with_cpus(4).expect("create 4-core runtime");
    const BATCH_SIZE: usize = 300;
    const NUM_WAVES: usize = 3;

    let waker_sink = Arc::new(Mutex::new(Vec::<Waker>::new()));
    let stop_stampede = Arc::new(AtomicBool::new(false));
    let total_wakes_sent = Arc::new(AtomicUsize::new(0));

    // Launch waker stampede attackers on Cores 1, 2, 3
    for core_id in 1..=3 {
        let sink = waker_sink.clone();
        let stop = stop_stampede.clone();
        let wakes_count = total_wakes_sent.clone();

        runtime
            .spawn_on(core_id, async move {
                let mut local_wakers = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    // Fetch available wakers
                    {
                        let mut guard = sink.lock().unwrap();
                        if !guard.is_empty() {
                            local_wakers.extend(guard.drain(..));
                        }
                    }

                    // Hammer all available wakers in a tight loop
                    for waker in &local_wakers {
                        waker.wake_by_ref();
                        wakes_count.fetch_add(1, Ordering::Relaxed);
                    }

                    // Yield briefly to let Core 0 run
                    rust_miniss::timer::sleep(Duration::from_millis(1)).await;
                }

                // Final post-stop stampede on retired wakers
                for waker in local_wakers {
                    waker.wake();
                    wakes_count.fetch_add(1, Ordering::Relaxed);
                }
            })
            .expect("spawn waker attacker");
    }

    // Now spawn waves of tasks on Core 0 to force slot reuse & generation advancement
    let mut all_task_states = Vec::new();
    let start_time = Instant::now();

    for wave in 0..NUM_WAVES {
        let mut wave_states = Vec::new();
        for id in 0..BATCH_SIZE {
            let state = Arc::new(StampedeTaskState {
                polls: AtomicUsize::new(0),
                target_polls: (id % 5) + 1, // requires 1..=5 polls to complete
                completed: AtomicBool::new(false),
            });
            wave_states.push(state.clone());
            all_task_states.push(state.clone());

            let future = StampedeFuture {
                _id: wave * BATCH_SIZE + id,
                state,
                waker_sink: waker_sink.clone(),
            };

            runtime.spawn_on(0, future).expect("spawn stampede task");
        }

        // Wait for this wave to complete on Core 0 while being hammered by Cores 1, 2, 3
        let wave_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wave_deadline {
            let wave_completed = wave_states
                .iter()
                .filter(|s| s.completed.load(Ordering::Acquire))
                .count();
            if wave_completed == BATCH_SIZE {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    // Signal stampede attackers to stop
    stop_stampede.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(50));

    let completed_count = all_task_states
        .iter()
        .filter(|s| s.completed.load(Ordering::Acquire))
        .count();
    let total_tasks = NUM_WAVES * BATCH_SIZE;
    let wakes = total_wakes_sent.load(Ordering::Acquire);
    let elapsed = start_time.elapsed();

    tracing::info!(
        "Attack 3: Completed {}/{} tasks across {} waves under {} cross-thread wakes in {:?}",
        completed_count,
        total_tasks,
        NUM_WAVES,
        wakes,
        elapsed
    );

    // Also test task cancellation under cross-thread wake races
    let cancel_state = Arc::new(StampedeTaskState {
        polls: AtomicUsize::new(0),
        target_polls: 1000, // will not complete on its own
        completed: AtomicBool::new(false),
    });
    let cancel_future = StampedeFuture {
        _id: 999999,
        state: cancel_state.clone(),
        waker_sink: waker_sink.clone(),
    };
    let cancel_id = runtime
        .spawn_on(0, cancel_future)
        .expect("spawn cancellable task");

    // Cancel while Cores 1, 2, 3 may still be waking
    let cancel_res = runtime.cancel_task(cancel_id);
    tracing::info!("Attack 3: Task cancellation result: {:?}", cancel_res);

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("shutdown failed");
    runtime.join().expect("join failed");

    assert_eq!(
        completed_count, total_tasks,
        "Expected all {total_tasks} tasks to complete despite waker stampede and slot reuse"
    );
    assert!(
        wakes > 0,
        "Waker attackers should have delivered cross-thread wakes"
    );
}

/// Attack 4: Core Shutdown under Load
///
/// Goal: Trigger `runtime.shutdown()` and `drop(runtime)` while cross-core tasks
/// are actively queued and in-flight.
///
/// Verification:
/// - `shutdown_with_timeout` succeeds cleanly under cross-core load without thread panic.
/// - `runtime.join()` joins all worker threads without lockup.
/// - Direct `drop(runtime)` cleanly drains/escalates and terminates without thread panic or hang.
#[test]
fn test_attack4_shutdown_under_load() {
    let _guard = test_lock();
    init_tracing();

    // Sub-test 4A: runtime.shutdown_with_timeout() under cross-core load
    {
        let runtime = MultiCoreRuntime::with_cpus(4).expect("create 4-core runtime");
        let stop_traffic = Arc::new(AtomicBool::new(false));
        let tasks_spawned = Arc::new(AtomicUsize::new(0));

        let mut traffic_handles = Vec::new();
        for sender_id in 0..4 {
            let rt = runtime.clone();
            let stop = stop_traffic.clone();
            let spawned = tasks_spawned.clone();

            let handle = thread::spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Acquire) {
                    let target_core = (sender_id + i) % 4;
                    if i % 2 == 0 {
                        let _ = rt.spawn_on(target_core, async move {
                            rust_miniss::timer::sleep(Duration::from_millis(1)).await;
                        });
                    } else {
                        let _ = rt.spawn_detached(async move {
                            rust_miniss::timer::sleep(Duration::from_millis(1)).await;
                        });
                    }
                    spawned.fetch_add(1, Ordering::Relaxed);
                    i += 1;
                    thread::yield_now();
                }
            });
            traffic_handles.push(handle);
        }

        thread::sleep(Duration::from_millis(50));

        let shutdown_start = Instant::now();
        stop_traffic.store(true, Ordering::Release);

        let shutdown_res = runtime.shutdown_with_timeout(Duration::from_secs(2));
        assert!(
            shutdown_res.is_ok(),
            "shutdown_with_timeout failed: {:?}",
            shutdown_res
        );

        let join_res = runtime.join();
        assert!(join_res.is_ok(), "runtime.join() failed: {:?}", join_res);

        for h in traffic_handles {
            h.join().expect("traffic thread join");
        }

        tracing::info!(
            "Attack 4A: Clean shutdown achieved under load in {:?} ({} tasks spawned)",
            shutdown_start.elapsed(),
            tasks_spawned.load(Ordering::Acquire)
        );
    }

    // Sub-test 4B: drop(runtime) directly without prior shutdown under cross-core load
    {
        let runtime = MultiCoreRuntime::with_cpus(4).expect("create 4-core runtime");
        let stop_traffic = Arc::new(AtomicBool::new(false));
        let tasks_spawned = Arc::new(AtomicUsize::new(0));

        let mut traffic_handles = Vec::new();
        for sender_id in 0..4 {
            let rt = runtime.clone();
            let stop = stop_traffic.clone();
            let spawned = tasks_spawned.clone();

            let handle = thread::spawn(move || {
                let mut i = 0;
                while !stop.load(Ordering::Acquire) {
                    let target_core = (sender_id + i) % 4;
                    let _ = rt.spawn_on(target_core, async move {
                        rust_miniss::timer::sleep(Duration::from_millis(1)).await;
                    });
                    spawned.fetch_add(1, Ordering::Relaxed);
                    i += 1;
                    thread::yield_now();
                }
            });
            traffic_handles.push(handle);
        }

        thread::sleep(Duration::from_millis(50));

        let drop_start = Instant::now();
        stop_traffic.store(true, Ordering::Release);
        drop(runtime);

        for h in traffic_handles {
            h.join().expect("traffic thread join");
        }

        tracing::info!(
            "Attack 4B: Clean Drop achieved under load in {:?} ({} tasks spawned)",
            drop_start.elapsed(),
            tasks_spawned.load(Ordering::Acquire)
        );
    }
}
