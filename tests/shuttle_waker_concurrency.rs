//! Shuttle Concurrency Tests for Seam 1: Waker & Slot Generational Safety.
//!
//! This suite verifies under randomized Shuttle execution interleavings:
//! 1. Concurrent cross-thread wakers coalesce into `ReadyQueue` without corruption or unbounded growth,
//!    with true dynamic interleaving of wakes, queue drains, and re-polls.
//! 2. Race between cross-thread waker firing and task completion (`poll_with_cached_waker` -> Ready).
//! 3. Race between cross-thread waker firing and task cancellation / early drop (`drop(task)` from Pending).
//! 4. Concurrent slot reuse & ABA prevention: stale waker actively fires concurrently WHILE
//!    owner removes old task, re-allocates slot for next generation, and arms new waker.
//! 5. Thread-per-core lock-free inbox admission without join barriers: producers push concurrently
//!    while the shard owner pops, admits/rejects, and frees slots in `TaskArena`.
//! 6. Generation exhaustion boundary admissions concurrently interleaved with owner-side drains,
//!    verifying permanent slot retirement at `u16::MAX` without wrapping.

use crossbeam_queue::ArrayQueue;
use rust_miniss::waker::{MinissWaker, ReadyQueue, TaskArena, TaskId, TaskKey};
use rust_miniss::Task;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

/// A test future that yields `Poll::Pending` a configured number of times
/// before completing with `Poll::Ready(())`.
struct YieldNFuture {
    remaining_yields: usize,
}

impl YieldNFuture {
    fn new(yields: usize) -> Self {
        Self {
            remaining_yields: yields,
        }
    }
}

impl Future for YieldNFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.remaining_yields > 0 {
            self.remaining_yields -= 1;
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }
}

/// A future that remains permanently `Poll::Pending` to model early cancelled tasks.
struct ForeverPendingFuture;

impl Future for ForeverPendingFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        Poll::Pending
    }
}

/// Test 1: Multiple concurrent threads calling `wake` and `wake_by_ref` while the owner thread
/// drains and re-polls concurrently without barriers, verifying coalescing, clean queue bounds,
/// and deactivation upon completion.
#[test]
#[allow(clippy::waker_clone_wake)]
fn test_shuttle_waker_coalescing_and_interleaved_polling() {
    shuttle::check_random(
        || {
            let ready_queue: ReadyQueue = Arc::new(ArrayQueue::new(4));
            let task_id = TaskId::from_key(TaskKey::new(5, 2, 0, 1));
            // Future yields Pending 2 times, then returns Ready on the 3rd poll.
            let mut task = Task::new(task_id, YieldNFuture::new(2));
            let waker = task.cached_waker(ready_queue.clone()).clone();

            let done = Arc::new(AtomicBool::new(false));
            let mut wake_threads = Vec::new();

            for _ in 0..3 {
                let w = waker.clone();
                let d = done.clone();
                wake_threads.push(shuttle::thread::spawn(move || {
                    while !d.load(Ordering::Acquire) {
                        w.wake_by_ref();
                        w.clone().wake();
                        shuttle::thread::yield_now();
                    }
                    w.wake();
                }));
            }

            // Shard owner drains the ready queue and re-polls concurrently with racing wake threads
            let mut polls = 0;
            while polls < 3 {
                if let Some(popped) = ready_queue.pop() {
                    assert_eq!(popped, task_id);
                    // While scheduled, coalescing guarantees no duplicate entry is queued
                    assert_eq!(
                        ready_queue.pop(),
                        None,
                        "coalescing must prevent duplicate enqueues for scheduled task"
                    );
                    // Re-polling clears WAKE_SCHEDULED via begin_poll(), allowing new wakes to schedule
                    let poll_res = task.poll_with_cached_waker();
                    polls += 1;
                    if polls < 3 {
                        assert_eq!(poll_res, Poll::Pending);
                    } else {
                        assert_eq!(poll_res, Poll::Ready(()));
                    }
                } else {
                    shuttle::thread::yield_now();
                }
            }

            // Task is completed: signal wake threads to stop
            done.store(true, Ordering::Release);
            for h in wake_threads {
                h.join().unwrap();
            }

            // Drain any residual wake delivered before deactivation
            let _ = ready_queue.pop();
            assert_eq!(ready_queue.pop(), None);

            // Any wake attempted after completion/deactivation must be rejected (not queued)
            waker.wake_by_ref();
            waker.wake();
            assert_eq!(
                ready_queue.pop(),
                None,
                "wake on completed task must be a permanent no-op"
            );
        },
        50,
    );
}

/// Test 2: Simulates cross-thread wake racing with owner-side task completion (Poll::Ready).
/// Verifies:
/// - When task completes via poll, deactivation revokes wakers.
/// - Racing wakes arriving before deactivation are queued; owner detects whether key matches live slot.
/// - Replacement task in TaskArena with advanced generation is never corrupted by racing wake.
#[test]
fn test_shuttle_wake_vs_task_completion_race() {
    shuttle::check_random(
        || {
            let ready_queue: ReadyQueue = Arc::new(ArrayQueue::new(4));
            let mut arena = TaskArena::<String>::with_capacity(1, 0, 2);

            let key1 = arena.reserve().expect("slot reserved for task 1");
            let initial_slot = key1.slot;
            assert_eq!(key1.generation, 1);
            assert!(arena.insert(key1, "task_1".to_string()));

            let task_id1 = TaskId::from_key(key1);
            // Yields Pending once, then Ready on second poll
            let mut task1 = Task::new(task_id1, YieldNFuture::new(1));
            let waker1 = task1.cached_waker(ready_queue.clone()).clone();

            // Arm the waker via first poll (returns Pending)
            assert_eq!(task1.poll_with_cached_waker(), Poll::Pending);

            // Spawn remote thread racing to wake task 1
            let w1 = waker1.clone();
            let wake_handle = shuttle::thread::spawn(move || {
                w1.wake();
            });

            // Concurrently on owner thread: complete task 1, remove it, and reuse slot for task 2
            assert_eq!(task1.poll_with_cached_waker(), Poll::Ready(()));
            assert_eq!(arena.remove(key1), Some("task_1".to_string()));

            // Reuse the same slot with generation 2
            let key2 = arena.reserve().expect("slot reused for task 2");
            assert_eq!(key2.slot, initial_slot);
            assert_eq!(key2.generation, key1.generation + 1);
            assert!(arena.insert(key2, "task_2".to_string()));

            wake_handle.join().unwrap();

            // Owner drains ready queue:
            // If the wake raced before completion deactivation, task_id1 was queued.
            // But task_id1.key() (gen 1) must be rejected by arena (which now has gen 2)!
            let mut wakes_seen = 0;
            while let Some(popped_id) = ready_queue.pop() {
                wakes_seen += 1;
                let popped_key = popped_id.key();
                if popped_key == key1 {
                    assert_eq!(
                        arena.get(popped_key),
                        None,
                        "stale key must not match active slot"
                    );
                    assert_eq!(
                        arena.remove(popped_key),
                        None,
                        "stale removal must be rejected"
                    );
                } else {
                    panic!("unexpected task id in ready queue: {:?}", popped_id);
                }
            }

            assert!(
                wakes_seen <= 1,
                "at most 1 wake notification should have been queued"
            );

            // Task 2 must remain completely intact and uncorrupted in arena
            assert_eq!(arena.get(key2), Some(&"task_2".to_string()));
            assert_eq!(arena.remove(key2), Some("task_2".to_string()));
            assert!(arena.is_empty());

            // Post-completion wake is permanently deactivated
            waker1.wake();
            assert_eq!(
                ready_queue.pop(),
                None,
                "waker after completion is permanently deactivated"
            );
        },
        50,
    );
}

/// Test 3: Simulates cross-thread wake racing with owner-side task cancellation / early drop.
/// Tests the distinct `Task::drop` code path where `wake_state.is_some()` (task never reached Ready).
/// Verifies:
/// - `Task::drop` deactivates the waker directly from Pending state.
/// - Racing wakes arriving concurrently with drop do not corrupt queues or resurrect the slot.
/// - Slot reuse in TaskArena is never corrupted by late wake from cancelled task.
#[test]
fn test_shuttle_wake_vs_task_drop_early_cancellation_race() {
    shuttle::check_random(
        || {
            let ready_queue: ReadyQueue = Arc::new(ArrayQueue::new(4));
            let mut arena = TaskArena::<String>::with_capacity(1, 0, 2);

            let key1 = arena.reserve().expect("slot reserved for task 1");
            let initial_slot = key1.slot;
            assert_eq!(key1.generation, 1);
            assert!(arena.insert(key1, "task_1".to_string()));

            let task_id1 = TaskId::from_key(key1);
            // Future stays Pending forever: this task will be cancelled via drop, NOT completion!
            let mut task1 = Task::new(task_id1, ForeverPendingFuture);
            let waker1 = task1.cached_waker(ready_queue.clone()).clone();

            // Initial poll arms the waker (returns Pending). `wake_state` is now Some!
            assert_eq!(task1.poll_with_cached_waker(), Poll::Pending);

            // Spawn remote thread racing to wake task 1
            let w1 = waker1.clone();
            let wake_handle = shuttle::thread::spawn(move || {
                w1.wake();
            });

            // Concurrently on owner thread: CANCEL the task by dropping it while pending!
            // This exercises `Task::drop` -> `state.deactivate()`.
            drop(task1);
            assert_eq!(arena.remove(key1), Some("task_1".to_string()));

            // Reuse slot 0 with generation 2
            let key2 = arena.reserve().expect("slot reused for task 2");
            assert_eq!(key2.slot, initial_slot);
            assert_eq!(key2.generation, key1.generation + 1);
            assert!(arena.insert(key2, "task_2".to_string()));

            wake_handle.join().unwrap();

            // Drain ready queue:
            // If the wake raced before `drop(task1)` deactivation, task_id1 was queued.
            // But arena has key2 (gen 2), so key1 must be rejected!
            let mut wakes_seen = 0;
            while let Some(popped_id) = ready_queue.pop() {
                wakes_seen += 1;
                let popped_key = popped_id.key();
                if popped_key == key1 {
                    assert_eq!(
                        arena.get(popped_key),
                        None,
                        "cancelled key must not match active slot"
                    );
                    assert_eq!(
                        arena.remove(popped_key),
                        None,
                        "cancelled removal must be rejected (no double free)"
                    );
                } else {
                    panic!("unexpected task id in ready queue: {:?}", popped_id);
                }
            }

            assert!(
                wakes_seen <= 1,
                "at most 1 wake notification should have been queued"
            );

            // Replacement task 2 must remain completely intact in arena
            assert_eq!(arena.get(key2), Some(&"task_2".to_string()));
            assert_eq!(arena.remove(key2), Some("task_2".to_string()));
            assert!(arena.is_empty());

            // A second wake call after drop must be rejected
            waker1.wake();
            assert_eq!(
                ready_queue.pop(),
                None,
                "waker after drop is permanently deactivated"
            );
        },
        50,
    );
}

/// Test 4: True concurrent slot reuse & ABA prevention.
///
/// Runs `h_stale` actively calling `w1.wake_by_ref()` concurrently WHILE the owner thread
/// removes `key1`, re-allocates slot for `key2`, inserts `task_2`, and creates `waker2`.
///
/// Verifies:
/// - Stale waker firing during slot reuse does not corrupt `TaskArena` or alias generation 2.
/// - Double-free of generation 1 is blocked.
/// - Active generation 2 occupant is correctly retrieved and removed.
#[test]
fn test_shuttle_cross_thread_wakers_concurrent_aba_prevention() {
    shuttle::check_random(
        || {
            let ready_queue: ReadyQueue = Arc::new(ArrayQueue::new(8));
            let mut arena = TaskArena::<String>::with_capacity(1, 0, 1);

            // Shard owner creates first task in slot 0 (gen 1)
            let key1 = arena.reserve().expect("slot 0 available for task 1");
            let initial_slot = key1.slot;
            assert_eq!(key1.generation, 1);
            assert!(arena.insert(key1, "task_1".to_string()));

            let task_id_1 = TaskId::from_key(key1);
            let waker1 = MinissWaker::create_waker(task_id_1, ready_queue.clone());

            let done = Arc::new(AtomicBool::new(false));

            // Spawn stale waker thread FIRST: actively wakes in a loop concurrently with slot reuse
            let w1 = waker1.clone();
            let done_stale = done.clone();
            let h_stale = shuttle::thread::spawn(move || {
                while !done_stale.load(Ordering::Acquire) {
                    w1.wake_by_ref();
                    shuttle::thread::yield_now();
                }
                w1.wake();
            });

            // Concurrently on owner thread: remove key1, re-allocate slot for key2, and create waker2
            assert_eq!(arena.remove(key1), Some("task_1".to_string()));
            assert!(arena.is_empty());

            let key2 = arena.reserve().expect("slot 0 reused for task 2");
            assert_eq!(key2.slot, initial_slot);
            assert_eq!(
                key2.generation,
                key1.generation + 1,
                "generation must advance monotonically"
            );
            assert!(arena.insert(key2, "task_2".to_string()));

            let task_id_2 = TaskId::from_key(key2);
            let waker2 = MinissWaker::create_waker(task_id_2, ready_queue.clone());

            // Spawn fresh waker thread concurrently
            let w2 = waker2.clone();
            let done_fresh = done.clone();
            let h_fresh = shuttle::thread::spawn(move || {
                while !done_fresh.load(Ordering::Acquire) {
                    w2.wake_by_ref();
                    shuttle::thread::yield_now();
                }
                w2.wake();
            });

            // Yield to allow concurrent interleaved wake executions
            shuttle::thread::yield_now();
            done.store(true, Ordering::Release);

            h_stale.join().unwrap();
            h_fresh.join().unwrap();

            // Owner thread drains the ready queue and validates identities against arena
            let mut processed_task2 = false;
            while let Some(popped_id) = ready_queue.pop() {
                let popped_key = popped_id.key();
                if popped_key == key1 {
                    // Stale wake delivered: TaskArena MUST reject it!
                    assert_eq!(
                        arena.get(popped_key),
                        None,
                        "stale key must not match active slot"
                    );
                    assert_eq!(
                        arena.remove(popped_key),
                        None,
                        "stale removal must be rejected (no double free)"
                    );
                } else if popped_key == key2 {
                    assert_eq!(
                        arena.get(popped_key),
                        Some(&"task_2".to_string()),
                        "current key must match live occupant"
                    );
                    if let Some(removed) = arena.remove(popped_key) {
                        assert_eq!(removed, "task_2".to_string());
                        processed_task2 = true;
                    }
                }
            }

            assert!(processed_task2, "active task 2 must have been processed");
            assert!(arena.is_empty());

            // Double free verification on both keys
            assert_eq!(arena.remove(key1), None);
            assert_eq!(arena.remove(key2), None);
            assert!(arena.is_empty());
        },
        50,
    );
}

/// Test 5: Simulates the real Thread-per-core task admission seam (MUST #1, MUST #3)
/// without join barriers before popping.
///
/// External producer threads concurrently push admission requests (including racing duplicates)
/// into an `ArrayQueue` inbox WHILE the shard owner thread concurrently drains the inbox
/// and calls `TaskArena::insert_external`.
///
/// Verifies under randomized Shuttle interleavings:
/// - Dynamic producer-consumer interleaving without blocking barriers.
/// - Racing concurrent admission requests for the same slot/generation: exactly one wins.
/// - Stale generation replay is rejected by `insert_external`.
/// - Admitted tasks can be removed without double-free.
/// - Monotonically newer generation admission succeeds without any cross-thread Mutex.
#[test]
fn test_shuttle_thread_per_core_inbox_admission_no_barrier() {
    shuttle::check_random(
        || {
            #[derive(Clone, Copy, Debug)]
            struct AdmissionRequest {
                key: TaskKey,
                payload: usize,
            }

            const CAPACITY: usize = 3;
            let inbox: Arc<ArrayQueue<AdmissionRequest>> = Arc::new(ArrayQueue::new(16));
            let mut arena = TaskArena::<usize>::with_capacity(1, 0, CAPACITY);

            let producers_alive = Arc::new(AtomicUsize::new(3));
            let mut handles = Vec::new();

            // Spawn 3 external threads concurrently submitting admission requests to inbox.
            // Threads submit valid initial keys (generation 1) and duplicate racing keys.
            for thread_id in 0..3 {
                let q = inbox.clone();
                let alive = producers_alive.clone();
                handles.push(shuttle::thread::spawn(move || {
                    for slot in 0..CAPACITY {
                        let key = TaskKey::new(1, 0, slot as u16, 1);
                        let req = AdmissionRequest {
                            key,
                            payload: thread_id * 10 + slot,
                        };
                        let _ = q.push(req);
                        shuttle::thread::yield_now();
                    }
                    alive.fetch_sub(1, Ordering::Release);
                }));
            }

            // Shard owner processes admission requests concurrently with producers pushing
            let mut admitted = 0;
            let mut rejected = 0;
            while producers_alive.load(Ordering::Acquire) > 0 || !inbox.is_empty() {
                if let Some(req) = inbox.pop() {
                    if arena.insert_external(req.key, req.payload) {
                        admitted += 1;
                    } else {
                        rejected += 1;
                    }
                } else {
                    shuttle::thread::yield_now();
                }
            }

            for h in handles {
                h.join().unwrap();
            }

            // Exactly CAPACITY slots admitted (one per slot); duplicates rejected
            assert_eq!(
                admitted, CAPACITY,
                "exactly one admission per slot should succeed"
            );
            assert!(rejected > 0, "duplicate admissions must be rejected");
            assert_eq!(arena.len(), CAPACITY);

            // Shard owner completes all tasks and removes them
            for slot in 0..CAPACITY {
                let key = TaskKey::new(1, 0, slot as u16, 1);
                assert!(arena.get(key).is_some());
                assert!(arena.remove(key).is_some(), "first remove must succeed");
                // Double-free verification
                assert_eq!(arena.remove(key), None, "double free must be rejected");
            }
            assert!(arena.is_empty());

            // Stale replay verification: trying to re-insert the old generation must fail
            for slot in 0..CAPACITY {
                let stale_key = TaskKey::new(1, 0, slot as u16, 1);
                assert!(
                    !arena.insert_external(stale_key, 999),
                    "stale generation replay must be rejected"
                );
            }

            // Monotonic advancement (Phase 2): submit generation 2 concurrently without barrier
            let producers_alive_gen2 = Arc::new(AtomicUsize::new(CAPACITY));
            let mut handles_gen2 = Vec::new();
            for slot in 0..CAPACITY {
                let q = inbox.clone();
                let alive = producers_alive_gen2.clone();
                handles_gen2.push(shuttle::thread::spawn(move || {
                    let next_key = TaskKey::new(1, 0, slot as u16, 2);
                    let _ = q.push(AdmissionRequest {
                        key: next_key,
                        payload: 200 + slot,
                    });
                    // Also submit a racing stale generation 1 request
                    let stale_key = TaskKey::new(1, 0, slot as u16, 1);
                    let _ = q.push(AdmissionRequest {
                        key: stale_key,
                        payload: 999,
                    });
                    alive.fetch_sub(1, Ordering::Release);
                }));
            }

            let mut gen2_admitted = 0;
            let mut gen2_rejected = 0;
            while producers_alive_gen2.load(Ordering::Acquire) > 0 || !inbox.is_empty() {
                if let Some(req) = inbox.pop() {
                    if arena.insert_external(req.key, req.payload) {
                        gen2_admitted += 1;
                    } else {
                        gen2_rejected += 1;
                    }
                } else {
                    shuttle::thread::yield_now();
                }
            }

            for h in handles_gen2 {
                h.join().unwrap();
            }

            assert_eq!(gen2_admitted, CAPACITY);
            assert!(gen2_rejected >= CAPACITY); // stale gen 1 requests rejected
            assert_eq!(arena.len(), CAPACITY);

            for slot in 0..CAPACITY {
                let next_key = TaskKey::new(1, 0, slot as u16, 2);
                assert_eq!(arena.remove(next_key), Some(200 + slot));
                assert_eq!(arena.remove(next_key), None);
            }
            assert!(arena.is_empty());
        },
        50,
    );
}

/// Test 6: Verifies slot generation exhaustion in the Thread-per-core admission seam
/// with concurrent producer submissions and owner drains (no join barriers between stages).
///
/// External threads submit boundary keys (`u16::MAX - 1`, `u16::MAX`, stale keys, wrapped `1`)
/// concurrently while the owner thread drains, admits, and removes occupants in `TaskArena`.
///
/// Verifies:
/// - When a slot reaches `u16::MAX`, `TaskArena` permanently retires it.
/// - Subsequent wrapped keys (`generation = 1` or older) are rejected by `insert_external`.
/// - `reserve()` permanently skips the exhausted slot.
/// - Zero Mutex used throughout.
#[test]
fn test_shuttle_thread_per_core_inbox_generation_exhaustion_concurrent() {
    shuttle::check_pct(
        || {
            #[derive(Clone, Copy, Debug)]
            struct AdmissionRequest {
                key: TaskKey,
                payload: u8,
            }

            const CAPACITY: usize = 2;
            let inbox: Arc<ArrayQueue<AdmissionRequest>> = Arc::new(ArrayQueue::new(16));
            let mut arena = TaskArena::<u8>::with_capacity(2, 1, CAPACITY);

            let producers_alive = Arc::new(AtomicUsize::new(CAPACITY));
            let mut handles = Vec::new();

            // External threads submit a progression of boundary keys for their slot:
            // 1. Generation u16::MAX - 1 (valid)
            // 2. Generation u16::MAX (valid, boundary)
            // 3. Stale key u16::MAX - 1 (must be rejected)
            // 4. Wrapped key 1 (must be rejected)
            // 5. Stale duplicate u16::MAX (must be rejected)
            for thread_id in 0..CAPACITY {
                let q = inbox.clone();
                let alive = producers_alive.clone();
                handles.push(shuttle::thread::spawn(move || {
                    let slot = thread_id as u16;

                    // Push u16::MAX - 1
                    let _ = q.push(AdmissionRequest {
                        key: TaskKey::new(2, 1, slot, u16::MAX - 1),
                        payload: thread_id as u8,
                    });
                    shuttle::thread::yield_now();

                    // Push u16::MAX
                    let _ = q.push(AdmissionRequest {
                        key: TaskKey::new(2, 1, slot, u16::MAX),
                        payload: (thread_id + 10) as u8,
                    });
                    shuttle::thread::yield_now();

                    // Push stale u16::MAX - 1 attempt
                    let _ = q.push(AdmissionRequest {
                        key: TaskKey::new(2, 1, slot, u16::MAX - 1),
                        payload: 98,
                    });
                    shuttle::thread::yield_now();

                    // Push wrapped generation 1 attempt
                    let _ = q.push(AdmissionRequest {
                        key: TaskKey::new(2, 1, slot, 1),
                        payload: 99,
                    });
                    shuttle::thread::yield_now();

                    // Push stale u16::MAX duplicate attempt
                    let _ = q.push(AdmissionRequest {
                        key: TaskKey::new(2, 1, slot, u16::MAX),
                        payload: 100,
                    });

                    alive.fetch_sub(1, Ordering::Release);
                }));
            }

            // Owner thread drains inbox CONCURRENTLY with producer submissions without barriers
            let mut max_minus_1_admitted = 0;
            let mut max_admitted = 0;
            let mut rejected_stale_or_wrapped = 0;

            while producers_alive.load(Ordering::Acquire) > 0 || !inbox.is_empty() {
                if let Some(req) = inbox.pop() {
                    if arena.insert_external(req.key, req.payload) {
                        if req.key.generation == u16::MAX - 1 {
                            max_minus_1_admitted += 1;
                            // Complete and remove occupant so next generation can be admitted
                            assert_eq!(arena.remove(req.key), Some(req.payload));
                        } else if req.key.generation == u16::MAX {
                            max_admitted += 1;
                            // Complete and remove: slot reaches permanent exhaustion
                            assert_eq!(arena.remove(req.key), Some(req.payload));
                        }
                    } else {
                        // Stale u16::MAX - 1, duplicate u16::MAX, or wrapped generation 1 rejected
                        rejected_stale_or_wrapped += 1;
                    }
                } else {
                    shuttle::thread::yield_now();
                }
            }

            for h in handles {
                h.join().unwrap();
            }

            // Both slots successfully advanced through u16::MAX - 1 and u16::MAX
            assert_eq!(
                max_minus_1_admitted, CAPACITY,
                "all slots must admit u16::MAX - 1"
            );
            assert_eq!(max_admitted, CAPACITY, "all slots must admit u16::MAX");
            assert!(
                rejected_stale_or_wrapped > 0,
                "stale and wrapped requests must be rejected"
            );

            // Reserve must find no available slots because all exhausted slots are permanently retired
            assert!(
                arena.reserve().is_none(),
                "exhausted arena must reject reserve rather than wrapping"
            );
            assert!(arena.is_empty());
        },
        50,
        3,
    );
}
