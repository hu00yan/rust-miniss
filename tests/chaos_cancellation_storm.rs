//! Chaos Monkey 1: "Cancellation & Drop Storms"
//!
//! Relentless adversarial cancellation tests targeting:
//! - `rust_miniss::net::AsyncTcpStream`
//! - `read_rent`, `write_rent` (raw Buffer and RentLease)
//! - `rust_miniss::timer::timeout`
//! - `rust_miniss::cpu::with_io_state`
//! - `rust_miniss::lease` shard quarantine pools

use std::net::SocketAddr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::future::{select, Either};
use futures::stream::{FuturesUnordered, StreamExt};
use futures::Future;

use rust_miniss::buffer::Buffer;
use rust_miniss::cpu::with_io_state;
use rust_miniss::lease::{
    confirm_all_terminal, drain_buffer_quarantine, drain_descriptor_quarantine,
    premature_reclaims_detected, purge_quarantine_for_test, quarantined_buffer_count,
    quarantined_descriptor_count, reclaim_buffer_quarantine, DescriptorLease, RentLease,
};
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
use rust_miniss::timer::{self, timeout};
use rust_miniss::Runtime;

/// Bounded test runner: runs `test_fn` on a separate thread with a strict 5-second deadline.
/// Guarantees that no hanging future or deadlocked driver can stall the test suite forever.
fn run_with_timeout<F>(timeout_dur: Duration, test_fn: F)
where
    F: FnOnce() + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        test_fn();
        let _ = tx.send(());
    });
    match rx.recv_timeout(timeout_dur) {
        Ok(()) => {
            handle.join().expect("test thread panicked");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("TEST TIMEOUT: test exceeded deadline of {:?}", timeout_dur);
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let res = handle.join();
            if let Err(e) = res {
                std::panic::resume_unwind(e);
            }
            panic!("Test thread terminated unexpectedly without sending completion");
        }
    }
}

/// Tracking waker for precise poll-and-drop assertions.
struct TrackWaker {
    wake_count: AtomicUsize,
    unparker: std::thread::Thread,
}

impl futures::task::ArcWake for TrackWaker {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        arc_self.wake_count.fetch_add(1, Ordering::Release);
        arc_self.unparker.unpark();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 1: Future dropped with 0 polls (unpolled drop)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_attack1_unpolled_drop_rent_buffers_and_leases() {
    run_with_timeout(Duration::from_secs(5), || {
        let runtime = Runtime::new();

        runtime.block_on(async {
            purge_quarantine_for_test();

            let listener =
                AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let addr = listener.local_addr().unwrap();

            let server = async move {
                let mut listener = listener;
                let (stream, _) = listener.accept().await.unwrap();
                stream
            };

            let client = async move { AsyncTcpStream::connect(addr).await.unwrap() };

            let (server_stream, client_stream) = futures::future::join(server, client).await;

            // Probe 1a: Unpolled drop of read_rent future with allocated buffer
            for _ in 0..100 {
                let buf = Buffer::with_capacity(1024);
                let fut = client_stream.read_rent(buf);
                drop(fut); // 0 polls
            }

            // Probe 1b: Unpolled drop of write_rent future with allocated data
            for _ in 0..100 {
                let data = Buffer::from_slice(b"unpolled-write-data-stream");
                let fut = client_stream.write_rent(data);
                drop(fut); // 0 polls
            }

            // Probe 1c: Unpolled drop of read_rent and write_rent with RentLease
            for _ in 0..100 {
                let lease = RentLease::new(Buffer::with_capacity(1024));
                let fut = client_stream.read_rent(lease);
                drop(fut); // 0 polls

                let write_lease = RentLease::new(Buffer::from_slice(b"lease-data"));
                let write_fut = client_stream.write_rent(write_lease);
                drop(write_fut); // 0 polls
            }

            // Probe 1d: Unpolled drop of timer::timeout wrapped I/O
            for _ in 0..100 {
                let fut = timeout(
                    Duration::from_millis(50),
                    client_stream.read_rent(Buffer::with_capacity(512)),
                );
                drop(fut); // 0 polls
            }

            // Probe 1e: RentLease Submitted state dropped with 0 polls -> Shard Quarantine verification
            {
                let raw = Buffer::from_slice(b"quarantine-unpolled-test");
                let lease = RentLease::new(raw).submit();
                drop(lease); // Submitted lease dropped without completion

                assert_eq!(
                    quarantined_buffer_count(),
                    1,
                    "Submitted lease drop must enter shard quarantine"
                );

                // Attempting premature reclaim before terminal CQE must fail
                // and keep the entry quarantined. The premature-attempt
                // counter belongs to the explicit observability drain: the
                // routine event-loop reclamation runs on every completion
                // boundary by design (2026-11-07 wiring) and keeps
                // unconfirmed entries silently instead of counting them.
                // See DECISION_LOG 2026-11-07.
                let initial_premature = premature_reclaims_detected();
                let reclaimed = reclaim_buffer_quarantine();
                assert_eq!(
                    reclaimed, 0,
                    "Premature reclaim before terminal completion must return 0"
                );
                assert_eq!(
                    quarantined_buffer_count(),
                    1,
                    "Buffer must remain quarantined"
                );
                let premature_drained = drain_buffer_quarantine();
                assert_eq!(
                    premature_drained.len(),
                    0,
                    "Unconfirmed entries are never released by the drain probe"
                );
                assert_eq!(
                    premature_reclaims_detected(),
                    initial_premature + 1,
                    "Observability drain must register the premature attempt"
                );
                assert_eq!(
                    quarantined_buffer_count(),
                    1,
                    "Buffer must remain quarantined after the drain probe"
                );

                // Once terminal confirmed (e.g. driver shutdown/CQE drain), buffer reclaims cleanly
                confirm_all_terminal();
                let drained = drain_buffer_quarantine();
                assert_eq!(drained.len(), 1);
                assert_eq!(drained[0].as_ref(), b"quarantine-unpolled-test");
                assert_eq!(quarantined_buffer_count(), 0);
            }

            // Probe 1f: DescriptorLease explicit quarantine lifecycle
            {
                let mut fds = [0; 2];
                // SAFETY: valid mutable buffer for pipe syscall
                let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
                assert_eq!(rc, 0);
                // SAFETY: pipe returned valid, open descriptors owned by this test
                let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
                // SAFETY: write end is valid and owned by this test
                let _write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

                let lease = DescriptorLease::new(read_fd).submit().quarantine();
                drop(lease);

                assert_eq!(
                    quarantined_descriptor_count(),
                    1,
                    "Abandoned descriptor must enter shard quarantine"
                );

                let initial_premature = premature_reclaims_detected();
                let drained_early = drain_descriptor_quarantine();
                assert_eq!(
                    drained_early.len(),
                    0,
                    "Descriptor quarantine cannot drain unconfirmed entries"
                );
                assert_eq!(
                    premature_reclaims_detected(),
                    initial_premature + 1,
                    "Premature reclaim counter must increment for descriptors"
                );

                confirm_all_terminal();
                let drained = drain_descriptor_quarantine();
                assert_eq!(drained.len(), 1);
                assert_eq!(quarantined_descriptor_count(), 0);
            }

            // Probe 1g: Post-cancellation state inspection via with_io_state
            with_io_state(|state| {
                let balance = state.io_backend.resource_balance();
                assert_eq!(
                    balance.descriptor_leases_held, 0,
                    "No descriptor leases may be held after unpolled drops: {:?}",
                    balance
                );
                assert_eq!(
                    balance.pending_ops_live, 0,
                    "No pending ops may be live after unpolled drops: {:?}",
                    balance
                );
                assert_eq!(
                    balance.descriptor_leases_acquired, balance.descriptor_leases_released,
                    "Descriptor lease acquires and releases must match: {:?}",
                    balance
                );
                assert_eq!(
                    balance.pending_ops_acquired, balance.pending_ops_released,
                    "Pending op acquires and releases must match: {:?}",
                    balance
                );
            });

            drop(server_stream);
            drop(client_stream);
        });
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 2: Future dropped after 1 poll while pending in the I/O driver
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_attack2_drop_after_one_poll_while_pending() {
    run_with_timeout(Duration::from_secs(5), || {
        let runtime = Runtime::new();

        runtime.block_on(async {
            let listener =
                AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let addr = listener.local_addr().unwrap();

            let server = async move {
                let mut listener = listener;
                let (stream, _) = listener.accept().await.unwrap();
                stream
            };

            let client = async move { AsyncTcpStream::connect(addr).await.unwrap() };

            let (server_stream, client_stream) = futures::future::join(server, client).await;

            let track = Arc::new(TrackWaker {
                wake_count: AtomicUsize::new(0),
                unparker: std::thread::current(),
            });
            let waker = futures::task::waker(track.clone());
            let mut cx = Context::from_waker(&waker);

            // ── Scenario 2a: read_rent dropped after 1 poll while in-flight ──
            {
                // Server writes NOTHING. Client read must block.
                let mut read_fut = Box::pin(client_stream.read_rent(Buffer::with_capacity(256)));

                let poll1 = read_fut.as_mut().poll(&mut cx);
                assert!(
                    poll1.is_pending(),
                    "First poll on empty socket must be Pending"
                );

                // Verify that driver registered an in-flight op
                with_io_state(|state| {
                    let balance = state.io_backend.resource_balance();
                    assert!(
                        balance.pending_ops_acquired > 0,
                        "Pending op must be admitted to backend"
                    );
                });

                // Adversarial action: DROP while pending in driver!
                drop(read_fut);

                // Verify backend retired/cancelled the op
                with_io_state(|state| {
                    let balance = state.io_backend.resource_balance();
                    assert_eq!(
                        balance.pending_ops_live, 0,
                        "Pending op must be cleanly cancelled and not live: {:?}",
                        balance
                    );
                });

                // Late arrival test: server now writes data. Does the driver handle it cleanly?
                server_stream
                    .write_rent(Buffer::from_slice(b"late-arrival-payload"))
                    .await
                    .unwrap();

                // New read should succeed and pick up the late arrival without interference
                let (n, buf) = client_stream
                    .read_rent(Buffer::with_capacity(256))
                    .await
                    .unwrap();
                assert_eq!(n, 20);
                assert_eq!(&buf[..n], b"late-arrival-payload");
            }

            // ── Scenario 2b: write_rent dropped after 1 poll while pending ──
            {
                // Fill socket buffer until write_rent returns Pending
                let mut in_flight_writes = Vec::new();
                let large_chunk = vec![0xAAu8; 128 * 1024];

                let mut blocked = false;
                for _ in 0..20 {
                    let mut write_fut =
                        Box::pin(client_stream.write_rent(Buffer::from_slice(&large_chunk)));
                    if write_fut.as_mut().poll(&mut cx).is_pending() {
                        // Successfully reached Pending state in kernel driver!
                        blocked = true;
                        // Adversarial action: DROP IT!
                        drop(write_fut);
                        break;
                    } else {
                        in_flight_writes.push(write_fut);
                    }
                }

                assert!(blocked, "Socket send buffer was filled to trigger Pending");

                // Verify state balance after cancellation
                with_io_state(|state| {
                    let balance = state.io_backend.resource_balance();
                    assert_eq!(
                        balance.pending_ops_live, 0,
                        "Live pending ops must be 0 after drop: {:?}",
                        balance
                    );
                });

                // Server drains the socket so it becomes writable again
                let drain_buf = Buffer::with_capacity(64 * 1024);
                let (read_bytes, _) = server_stream.read_rent(drain_buf).await.unwrap();
                assert!(read_bytes > 0, "Server must drain buffered bytes");

                // Fresh client write must work
                let (w_bytes, _) = client_stream
                    .write_rent(Buffer::from_slice(b"recovered-write"))
                    .await
                    .unwrap();
                assert_eq!(w_bytes, 15);
            }

            // ── Scenario 2c: read_rent with RentLease 1-poll drop ──
            {
                let lease = RentLease::new(Buffer::with_capacity(64));
                let mut lease_read = Box::pin(client_stream.read_rent(lease));
                let poll_res = lease_read.as_mut().poll(&mut cx);
                assert!(poll_res.is_pending());
                drop(lease_read); // Drop after 1 poll

                with_io_state(|state| {
                    let balance = state.io_backend.resource_balance();
                    assert_eq!(
                        balance.pending_ops_live, 0,
                        "Lease pending op must be released: {:?}",
                        balance
                    );
                });
            }

            // ── Scenario 2d: Remote peer disconnect while in-flight read is pending ──
            {
                let mut pending_read = Box::pin(client_stream.read_rent(Buffer::with_capacity(64)));
                assert!(pending_read.as_mut().poll(&mut cx).is_pending());

                // Peer drops connection while read is pending
                drop(server_stream);

                // Drop client future after peer disconnect
                drop(pending_read);

                // New read on client must immediately return EOF (0 bytes) or error without hang
                match client_stream.read_rent(Buffer::with_capacity(64)).await {
                    Ok((0, _)) => {}
                    Err(_) => {}
                    Ok((n, _)) => panic!("Unexpected bytes on disconnected socket: {}", n),
                }
            }

            drop(client_stream);
        });
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 3: Cancellation race (Waker triggered, dropped before repoll)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_attack3_cancellation_race_waker_triggered_dropped_before_repoll() {
    run_with_timeout(Duration::from_secs(5), || {
        let runtime = Runtime::new();

        runtime.block_on(async {
            for iter in 0..20 {
                let listener =
                    AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
                let addr = listener.local_addr().unwrap();

                let server = async move {
                    let mut listener = listener;
                    let (stream, _) = listener.accept().await.unwrap();
                    stream
                };

                let client = async move { AsyncTcpStream::connect(addr).await.unwrap() };

                let (server_stream, client_stream) = futures::future::join(server, client).await;

                let track = Arc::new(TrackWaker {
                    wake_count: AtomicUsize::new(0),
                    unparker: std::thread::current(),
                });
                let waker = futures::task::waker(track.clone());
                let mut cx = Context::from_waker(&waker);

                // 1. Arm a pending read
                let mut read_fut = Box::pin(client_stream.read_rent(Buffer::with_capacity(128)));
                assert!(read_fut.as_mut().poll(&mut cx).is_pending());

                // 2. Server sends data to trigger readiness / CQE
                let payload = format!("race-payload-{}", iter);
                server_stream
                    .write_rent(Buffer::from_slice(payload.as_bytes()))
                    .await
                    .unwrap();

                // 3. Drive the I/O driver to harvest completions and invoke wakers
                for _ in 0..50 {
                    with_io_state(|state| {
                        state.io_backend.flush();
                        state.io_backend.park(Duration::from_millis(5));
                        let mut completions = Vec::new();
                        if let Poll::Ready(()) =
                            state.io_backend.drain_completions_into(&mut completions)
                        {
                            for (token, res) in completions {
                                // SAFETY: single-threaded runtime context
                                if let Some(w) =
                                    // SAFETY: caller is runtime context on single owning shard
                                    unsafe {
                                        state.insert_completed_and_take_waker(token, res)
                                    }
                                {
                                    w.wake();
                                }
                            }
                        }
                    });
                    if track.wake_count.load(Ordering::Acquire) > 0 {
                        break;
                    }
                }

                // 4. Assert that the waker was triggered!
                assert!(
                    track.wake_count.load(Ordering::Acquire) > 0,
                    "Waker must be triggered by incoming data"
                );

                // 5. CRITICAL ADVERSARIAL STEP:
                // Completion is waiting in the slot, waker fired, BUT the future is DROPPED BEFORE REPOLL!
                drop(read_fut);

                // 6. Inspect with_io_state:
                // cancel_and_discard must notice that completed is Some(...), discard it,
                // and recycle the slot immediately without leak or panic.
                with_io_state(|state| {
                    let balance = state.io_backend.resource_balance();
                    assert_eq!(
                        balance.pending_ops_live, 0,
                        "Pending ops must be 0 after race drop: {:?}",
                        balance
                    );
                    assert_eq!(
                        balance.descriptor_leases_held, 0,
                        "Descriptor leases held must be 0: {:?}",
                        balance
                    );
                });

                // 7. Verify stream is still functional after the race drop:
                // Write a new message and read it back
                server_stream
                    .write_rent(Buffer::from_slice(b"fresh-data-after-race"))
                    .await
                    .unwrap();

                let (n, buf) = client_stream
                    .read_rent(Buffer::with_capacity(128))
                    .await
                    .unwrap();
                assert_eq!(n, 21);
                assert_eq!(&buf[..n], b"fresh-data-after-race");

                drop(server_stream);
                drop(client_stream);
            }
        });
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 4 & 5: Cancellation Storm (200 concurrent tasks) & Post-State Inspection
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_attack4_5_cancellation_storm_and_post_inspection() {
    run_with_timeout(Duration::from_secs(5), || {
        let runtime = Runtime::new();

        runtime.block_on(async {
            purge_quarantine_for_test();

            let listener =
                AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let addr = listener.local_addr().unwrap();

            let stop_flag = Arc::new(AtomicBool::new(false));
            let stop_server = stop_flag.clone();

            // Spawn server echo loop using FuturesUnordered for concurrent connections
            let server_future = async move {
                let mut listener = listener;
                let mut handlers = FuturesUnordered::new();

                loop {
                    let accept_fut = listener.accept();
                    futures::pin_mut!(accept_fut);

                    let next_handler = handlers.next();
                    futures::pin_mut!(next_handler);

                    match select(accept_fut, next_handler).await {
                        Either::Left((Ok((stream, _)), _)) => {
                            handlers.push(async move {
                                let stream = stream;
                                let mut buf = Buffer::with_capacity(512);
                                loop {
                                    match stream.read_rent(buf).await {
                                        Ok((0, _)) => break,
                                        Ok((n, b)) => {
                                            let echo_buf = Buffer::from_slice(&b[..n]);
                                            buf = b;
                                            if stream.write_rent(echo_buf).await.is_err() {
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                            });
                        }
                        Either::Left((Err(_), _)) => break,
                        Either::Right((Some(_), _)) => {}
                        Either::Right((None, _)) => {
                            if stop_server.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                    }

                    if stop_server.load(Ordering::Relaxed) && handlers.is_empty() {
                        break;
                    }
                }
            };

            let completed_count = Arc::new(AtomicUsize::new(0));
            let cancelled_count = Arc::new(AtomicUsize::new(0));

            // 200 concurrent client tasks
            let mut client_tasks = FuturesUnordered::new();

            for task_id in 0..200 {
                let comp = completed_count.clone();
                let canc = cancelled_count.clone();

                client_tasks.push(async move {
                    let stream = match AsyncTcpStream::connect(addr).await {
                        Ok(s) => s,
                        Err(_) => {
                            canc.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                    };

                    // Distribute timeouts: fast cancel (10-250µs), mid cancel race (500-2000µs), completion (20-40ms)
                    let timeout_dur = match task_id % 3 {
                        0 => Duration::from_micros(10 + ((task_id as u64 * 37) % 240)),
                        1 => Duration::from_micros(500 + ((task_id as u64 * 73) % 1500)),
                        _ => Duration::from_millis(20 + ((task_id as u64) % 20)),
                    };

                    let echo_exchange = async {
                        let payload = format!("storm-task-{}-payload-data", task_id);
                        let write_buf = Buffer::from_slice(payload.as_bytes());

                        let (w_len, _) = stream.write_rent(write_buf).await?;
                        let read_buf = Buffer::with_capacity(512);
                        let (r_len, ret_buf) = stream.read_rent(read_buf).await?;

                        assert_eq!(w_len, r_len);
                        assert_eq!(&ret_buf[..r_len], payload.as_bytes());

                        Ok::<(), std::io::Error>(())
                    };

                    match timeout(timeout_dur, echo_exchange).await {
                        Ok(Ok(())) => {
                            comp.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(Err(_io_err)) => {
                            canc.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(timer::TimeoutError) => {
                            canc.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }

            // Run clients and server concurrently
            {
                let clients_drive = async {
                    while client_tasks.next().await.is_some() {}
                    stop_flag.store(true, Ordering::Relaxed);
                };

                let _ = select(Box::pin(clients_drive), Box::pin(server_future)).await;
            } // Dropping the scope drops server_future, which drops AsyncTcpListener and cancels accept!

            let total_completed = completed_count.load(Ordering::Acquire);
            let total_cancelled = cancelled_count.load(Ordering::Acquire);

            println!(
                "Cancellation Storm Results: {} completed, {} cancelled (total: {})",
                total_completed,
                total_cancelled,
                total_completed + total_cancelled
            );

            assert_eq!(
                total_completed + total_cancelled,
                200,
                "All 200 tasks must account for either completion or cancellation"
            );
            assert!(
                total_cancelled > 0,
                "Adversarial timeouts must trigger at least one cancellation"
            );
            assert!(
                total_completed > 0,
                "At least some operations must complete successfully"
            );

            // ── Attack 5: Post-cancellation state inspection ──
            // Tick the runtime to flush any remaining teardown events
            for _ in 0..10 {
                let _ = timeout(
                    Duration::from_millis(1),
                    timer::sleep(Duration::from_millis(1)),
                )
                .await;
            }

            with_io_state(|state| {
                let balance = state.io_backend.resource_balance();
                assert_eq!(
                    balance.descriptor_leases_held, 0,
                    "Zero descriptor leases must remain held after storm: {:?}",
                    balance
                );
                assert_eq!(
                    balance.pending_ops_live, 0,
                    "Zero pending ops may be live after storm quiescence: {:?}",
                    balance
                );
                assert_eq!(
                    balance.descriptor_leases_acquired, balance.descriptor_leases_released,
                    "All acquired descriptor leases must be released: {:?}",
                    balance
                );
                assert_eq!(
                    balance.pending_ops_acquired, balance.pending_ops_released,
                    "All acquired ops must be released: {:?}",
                    balance
                );
            });

            // Inspect quarantine pools
            confirm_all_terminal();
            let drained_buffers = drain_buffer_quarantine();
            let drained_descriptors = drain_descriptor_quarantine();

            assert_eq!(
                quarantined_buffer_count(),
                0,
                "Buffer quarantine must drain cleanly to 0"
            );
            assert_eq!(
                quarantined_descriptor_count(),
                0,
                "Descriptor quarantine must drain cleanly to 0"
            );

            drop(drained_buffers);
            drop(drained_descriptors);
        });
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 6: Recycled buffer isolation & no data leakage
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_attack6_recycled_buffer_isolation_and_no_data_leak() {
    run_with_timeout(Duration::from_secs(5), || {
        let runtime = Runtime::new();

        runtime.block_on(async {
            let canary = b"TOP_SECRET_AUTH_TOKEN_CANARY_DO_NOT_LEAK_INTO_NEXT_REQUEST_99999";

            for iter in 0..30 {
                let listener =
                    AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
                let addr = listener.local_addr().unwrap();

                let server = async move {
                    let mut listener = listener;
                    let (stream, _) = listener.accept().await.unwrap();
                    stream
                };

                let client = async move { AsyncTcpStream::connect(addr).await.unwrap() };

                let (server_stream, client_stream) = futures::future::join(server, client).await;

                // Step 1: Poison a buffer with sensitive canary data
                let mut poisoned_buf = Buffer::with_capacity(1024);
                poisoned_buf.extend_from_slice(canary);
                assert_eq!(poisoned_buf.as_ref(), canary);

                // Step 2: Begin an operation with the poisoned buffer and cancel it mid-flight
                let track = Arc::new(TrackWaker {
                    wake_count: AtomicUsize::new(0),
                    unparker: std::thread::current(),
                });
                let waker = futures::task::waker(track.clone());
                let mut cx = Context::from_waker(&waker);

                let mut read_fut = Box::pin(client_stream.read_rent(poisoned_buf));
                // Poll 0 or 1 times (empty socket: poll 1 returns Pending) then drop immediately
                if iter % 2 == 1 {
                    assert!(read_fut.as_mut().poll(&mut cx).is_pending());
                }
                drop(read_fut); // Cancelled! The buffer is recycled back into BUFFER_POOL.

                // Step 3: Victim request rents a new buffer of the same capacity
                let victim_buf = Buffer::with_capacity(1024);

                // Server sends a clean 5-byte payload
                server_stream
                    .write_rent(Buffer::from_slice(b"HELLO"))
                    .await
                    .unwrap();

                // Victim reads using the newly rented buffer
                let (bytes_read, returned_buf) = client_stream.read_rent(victim_buf).await.unwrap();

                // Step 4: Verify absolute data isolation
                assert_eq!(bytes_read, 5);
                assert_eq!(returned_buf.len(), 5);
                assert_eq!(&returned_buf[..], b"HELLO");

                // In the accessible buffer view, NO canary bytes may ever be exposed
                assert!(
                    !returned_buf
                        .as_ref()
                        .windows(canary.len())
                        .any(|w| w == canary),
                    "Security violation: Canary leaked into recycled buffer on iteration {}",
                    iter
                );

                // Step 5: Test write direction with recycled buffer
                let victim_write_buf = Buffer::from_slice(b"PING");
                client_stream.write_rent(victim_write_buf).await.unwrap();

                let (srv_bytes, srv_buf) = server_stream
                    .read_rent(Buffer::with_capacity(128))
                    .await
                    .unwrap();
                assert_eq!(srv_bytes, 4);
                assert_eq!(&srv_buf[..srv_bytes], b"PING");

                // Ensure wire payload did not contain any residual canary bytes
                assert!(
                    !srv_buf[..srv_bytes]
                        .windows(canary.len())
                        .any(|w| w == canary),
                    "Security violation: Canary transmitted on the wire from recycled write buffer"
                );

                drop(server_stream);
                drop(client_stream);
            }
        });
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 7: Rapid sequential cancellation churn on a single AsyncTcpStream
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_attack7_rapid_sequential_cancellations_on_single_stream() {
    run_with_timeout(Duration::from_secs(5), || {
        let runtime = Runtime::new();

        runtime.block_on(async {
            let listener =
                AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let addr = listener.local_addr().unwrap();

            let server = async move {
                let mut listener = listener;
                let (stream, _) = listener.accept().await.unwrap();
                stream
            };

            let client = async move { AsyncTcpStream::connect(addr).await.unwrap() };

            let (server_stream, client_stream) = futures::future::join(server, client).await;

            // 100 consecutive rapid cancellations on the SAME stream
            for i in 0..100 {
                let timeout_dur = Duration::from_micros(10 + (i as u64 * 13 % 100));

                let read_fut = client_stream.read_rent(Buffer::with_capacity(128));
                let _ = timeout(timeout_dur, read_fut).await;

                // Also interleave with lease unsubmitted / submitted drops
                if i % 10 == 0 {
                    let lease = RentLease::new(Buffer::with_capacity(64));
                    let _ = timeout(timeout_dur, client_stream.read_rent(lease)).await;
                }
            }

            // After 100 sequential cancellations, verify stream is still functional:
            server_stream
                .write_rent(Buffer::from_slice(b"alive-after-100-cancellations"))
                .await
                .unwrap();

            let (n, buf) = client_stream
                .read_rent(Buffer::with_capacity(128))
                .await
                .unwrap();
            assert_eq!(n, 29);
            assert_eq!(&buf[..n], b"alive-after-100-cancellations");

            drop(server_stream);
            drop(client_stream);
        });
    });
}
