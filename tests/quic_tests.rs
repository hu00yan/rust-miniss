use futures::channel::oneshot;
use quinn::udp::RecvMeta;
use quinn::{AsyncUdpSocket, UdpPoller};
use rust_miniss::cpu::with_io_state;
use rust_miniss::multicore::{current_core_handle, CoreMessage, MultiCoreRuntime, TaskRecipe};
use rust_miniss::quic::{MinissUdpPoller, MinissUdpSocket, QuicSocketBuffers};
use rust_miniss::waker::{TaskId, TaskKey};
use std::io::IoSliceMut;
use std::net::UdpSocket;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

/// Normal bound applied to every bounded wait in this file. One second is
/// generous for a healthy two-shard runtime and tight enough that a broken
/// retirement path fails the test instead of hanging it.
const RETIRE_BOUND: Duration = Duration::from_secs(1);

/// Cross-shard I/O retirement under ordinary-inbox pressure.
///
/// The original scenario saturated the owner shard's ordinary inbox with
/// `CoreMessage::Ping`; that shape retired together with task-delivery
/// adoption, and `CoreMessage::StartTask` recipes are the current equivalent
/// pressure form: the bounded inbox is filled with the same task-start
/// deliveries that production `start_on` traffic carries.
///
/// Chain under test: a pending QUIC receive is registered on the owner shard,
/// the owner thread is blocked, a foreign thread saturates the ordinary inbox
/// and then drops the last socket `Arc`. The retirement must still complete
/// through the unified owner mailbox — the receive reserved one slot credit
/// there at registration, so ordinary posts stop one short of capacity — and
/// the retirement ledger must clear to zero once the owner processes the
/// queued token.
#[test]
fn cross_shard_socket_drop_retires_while_owner_inbox_is_saturated_with_recipes() {
    let runtime = MultiCoreRuntime::new(Some(2)).expect("two worker shards");
    let socket = Arc::new(
        MinissUdpSocket::new(
            UdpSocket::bind("127.0.0.1:0").expect("bind UDP socket"),
            QuicSocketBuffers::default(),
        )
        .expect("create miniss UDP socket"),
    );

    // Register a pending receive on the owner shard. The setup task returns
    // its Arc clone through the channel so that, after the handshake, this
    // thread holds every remaining reference and the later drop is provably
    // the last one.
    let (setup_tx, setup_rx) = std::sync::mpsc::channel();
    runtime
        .start_on(0, {
            let socket = Arc::clone(&socket);
            move || async move {
                let handle = current_core_handle().expect("owner shard handle");
                let mut bytes = [0_u8; 128];
                let mut bufs = [IoSliceMut::new(&mut bytes)];
                let mut meta = [RecvMeta::default()];
                let waker = std::task::Waker::noop().clone();
                let mut cx = Context::from_waker(&waker);
                let pending = socket.poll_recv(&mut cx, &mut bufs, &mut meta).is_pending();
                setup_tx
                    .send((handle, pending, socket))
                    .expect("test remains live");
            }
        })
        .expect("submit pending receive setup");
    let (handle, pending, registered_socket) = setup_rx
        .recv_timeout(RETIRE_BOUND)
        .expect("receive setup result");
    assert!(pending, "empty UDP socket completed receive");
    drop(socket);
    assert_eq!(
        Arc::strong_count(&registered_socket),
        1,
        "worker shard must hold no socket reference after the setup handshake"
    );

    // Occupy the owner shard so the ordinary inbox can be saturated from this
    // (foreign) thread without being drained mid-fill.
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    runtime
        .start_on(0, move || async move {
            std::future::poll_fn(move |_| {
                let _ = started_tx.send(());
                release_rx
                    .recv_timeout(RETIRE_BOUND)
                    .expect("release blocked shard task");
                Poll::Ready(())
            })
            .await;
        })
        .expect("submit shard blocker");
    started_rx
        .recv_timeout(RETIRE_BOUND)
        .expect("owner shard did not enter blocker");

    // Saturate the ordinary inbox with StartTask deliveries. The task ids are
    // payload, not identity: they carry runtime generation 0, which
    // `allocate_runtime_generation` can never mint (it starts at 1 and
    // asserts non-zero), so no payload id can alias a live task slot. The
    // messages that fit before saturation are processed at drain time only to
    // be rejected by the owner's slot-collision defence and discarded — no
    // task runs, no side effect. The no-op recipe below would complete on its
    // first poll even if a payload id were ever admitted.
    let mut ordinary_inbox_full = false;
    for payload_slot in 1_u16..=5000 {
        let id = TaskId::from_key(TaskKey::new(0, 0, payload_slot, 1));
        let factory: TaskRecipe = Box::new(|| Box::pin(std::future::ready(())));
        if !handle.post(CoreMessage::StartTask { id, factory }) {
            ordinary_inbox_full = true;
            break;
        }
    }
    assert!(ordinary_inbox_full, "ordinary inbox did not reach capacity");

    // Drop the last socket Arc from a foreign thread while the ordinary inbox
    // is saturated. The token uses the slot credit reserved at registration
    // and stays queued on the unified owner mailbox until the owner is freed to
    // process it.
    drop(registered_socket);
    assert_eq!(
        handle.io_retirement_counts(),
        (1, 1),
        "cross-shard drop must queue exactly one reserved token on the unified \
         owner mailbox while the owner is blocked"
    );

    release_tx.send(()).expect("release owner shard");

    // Bounded retirement probe: submission retries while the inbox is still
    // saturated; the probe then parks/drains the owner backend until the
    // pending receive's operation is gone (10 x 10ms bound).
    let (retired_tx, retired_rx) = std::sync::mpsc::channel();
    let deadline = std::time::Instant::now() + RETIRE_BOUND;
    let mut submitted = false;
    while std::time::Instant::now() < deadline {
        let retired_tx = retired_tx.clone();
        if runtime
            .start_on(0, move || async move {
                let mut pending = usize::MAX;
                for _ in 0..10 {
                    with_io_state(|state| {
                        state.io_backend.park(Duration::from_millis(10));
                        let _ = state.io_backend.drain_completions();
                        pending = state.io_backend.pending_operation_count();
                    });
                    if pending == 0 {
                        break;
                    }
                }
                let _ = retired_tx.send(pending);
            })
            .is_ok()
        {
            submitted = true;
            break;
        }
        std::thread::yield_now();
    }
    assert!(submitted, "could not submit bounded retirement check");
    let pending_after = retired_rx
        .recv_timeout(RETIRE_BOUND)
        .expect("retirement check timed out");
    assert_eq!(
        pending_after, 0,
        "cross-shard drop left the pending QUIC receive registered"
    );
    assert_eq!(
        handle.io_retirement_counts(),
        (0, 0),
        "retirement ledger did not clear once the queued token was processed"
    );

    runtime
        .shutdown_with_timeout(RETIRE_BOUND)
        .expect("shutdown workers");
    runtime.join().expect("join workers");
}

#[test]
fn udp_socket_and_poller_reject_foreign_shards() {
    let runtime = MultiCoreRuntime::new(Some(2)).expect("two worker shards");
    let socket = Arc::new(
        MinissUdpSocket::new(
            UdpSocket::bind("127.0.0.1:0").expect("bind UDP socket"),
            QuicSocketBuffers::default(),
        )
        .expect("create miniss UDP socket"),
    );
    let poller = Arc::new(MinissUdpPoller::new(socket.clone()));

    let (socket_first_tx, socket_first_rx) = oneshot::channel();
    runtime
        .start_on(0, {
            let socket = socket.clone();
            move || async move {
                let _ = socket_first_tx.send(socket.ensure_owner());
            }
        })
        .expect("admit socket owner task");
    assert!(runtime
        .block_on(socket_first_rx)
        .expect("socket owner task")
        .is_ok());

    let (socket_foreign_tx, socket_foreign_rx) = oneshot::channel();
    runtime
        .start_on(1, {
            let socket = socket.clone();
            move || async move {
                let _ = socket_foreign_tx.send(socket.ensure_owner());
            }
        })
        .expect("admit foreign socket task");
    let socket_error = runtime
        .block_on(socket_foreign_rx)
        .expect("foreign socket task")
        .expect_err("foreign shard acquired socket ownership");
    assert!(socket_error.to_string().contains("owned by shard 0"));

    let (poller_first_tx, poller_first_rx) = oneshot::channel();
    runtime
        .start_on(0, {
            let poller = poller.clone();
            move || async move {
                let _ = poller_first_tx.send(poller.ensure_owner());
            }
        })
        .expect("admit poller owner task");
    assert!(runtime
        .block_on(poller_first_rx)
        .expect("poller owner task")
        .is_ok());

    let (poller_foreign_tx, poller_foreign_rx) = oneshot::channel();
    runtime
        .start_on(1, move || async move {
            let _ = poller_foreign_tx.send(poller.ensure_owner());
        })
        .expect("admit foreign poller task");
    let poller_error = runtime
        .block_on(poller_foreign_rx)
        .expect("foreign poller task")
        .expect_err("foreign shard acquired poller ownership");
    assert!(poller_error.to_string().contains("owned by shard 0"));

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .expect("shutdown workers");
}

#[test]
fn dropping_owner_socket_drains_pending_receive() {
    let runtime = MultiCoreRuntime::new(Some(1)).expect("worker shard");
    let socket = Arc::new(
        MinissUdpSocket::new(
            UdpSocket::bind("127.0.0.1:0").expect("bind UDP socket"),
            QuicSocketBuffers::default(),
        )
        .expect("create miniss UDP socket"),
    );
    let (tx, rx) = oneshot::channel();
    // The task owns the *sole* `Arc`: the last drop is always on the owner
    // shard, so this pins the owner-drop path deterministically. (Finding
    // #41: an earlier clone + outer `drop(socket)` on the libtest thread raced
    // the worker's drop; a foreign last drop retires asynchronously and the
    // task's non-yielding park+drain window cannot observe it.)
    runtime
        .start_on(0, {
            move || async move {
                let mut bytes = [0u8; 128];
                let mut bufs = [IoSliceMut::new(&mut bytes)];
                let mut meta = [RecvMeta::default()];
                let waker = std::task::Waker::noop().clone();
                let mut cx = Context::from_waker(&waker);
                let result = socket.poll_recv(&mut cx, &mut bufs, &mut meta);
                assert!(result.is_pending(), "empty UDP socket completed receive");
                let pending_before =
                    with_io_state(|state| state.io_backend.pending_operation_count());
                assert!(
                    pending_before > 0,
                    "receive did not retain a backend operation"
                );

                drop(socket);
                let mut pending_after = pending_before;
                for _ in 0..10 {
                    with_io_state(|state| {
                        state.io_backend.park(Duration::from_millis(10));
                        let _ = state.io_backend.drain_completions();
                        pending_after = state.io_backend.pending_operation_count();
                    });
                    if pending_after == 0 {
                        break;
                    }
                }
                let _ = tx.send((pending_before, pending_after));
            }
        })
        .expect("admit pending receive task");

    let (pending_before, pending_after) = runtime.block_on(rx).expect("pending receive task");
    assert!(pending_before > 0);
    assert_eq!(pending_after, 0, "owner drop left a receive operation live");
    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .expect("shutdown workers");
}

/// A fresh QUIC poller on a writable UDP socket is `Ready` on the very first
/// `poll_writable`, with no readiness round trip.
///
/// Mechanism pin for finding 2026-12-13 (`quinn_and_h3_quinn_run_on_miniss`
/// open flake). Quinn calls `poll_writable` before every transmit and, on
/// `Pending`, buffers the datagram for the next event-loop turn; yet in the
/// same poll it wakes the application with `Connected`. The Linux poller used
/// to arm a `ReadinessArm` before looking at the socket at all, and a freshly
/// armed arm cannot complete inside the same call (its CQE is only consumed by
/// the event loop's next drain), so the handshake-completing flight after
/// `Connected` was deferred behind a readiness round trip. An application that
/// calls `Endpoint::rebind` as soon as `connect()` resolves (the quinn_h3
/// test) could then move that in-flight handshake packet to a new source port;
/// the peer, still handshaking, discards packets from an unexpected remote
/// address (quinn-proto `handle_packet`), and the handshake stalls until the
/// test's bound expires.
///
/// Before the fix this assertion fails on the first run (the first
/// `poll_writable` returns `Pending`); after it, `Ready`.
#[test]
fn first_poll_writable_on_a_writable_socket_is_ready() {
    let runtime = MultiCoreRuntime::new(Some(1)).expect("worker shard");
    let (writable_tx, writable_rx) = oneshot::channel();
    runtime
        .start_on(0, move || async move {
            let socket = Arc::new(
                MinissUdpSocket::new(
                    UdpSocket::bind("127.0.0.1:0").expect("bind UDP socket"),
                    QuicSocketBuffers::default(),
                )
                .expect("create miniss UDP socket"),
            );
            let mut poller = Box::pin(MinissUdpPoller::new(socket));
            let waker = std::task::Waker::noop().clone();
            let mut cx = Context::from_waker(&waker);
            let first = poller.as_mut().poll_writable(&mut cx);
            let _ = writable_tx.send(first.is_ready());
        })
        .expect("admit writable probe");
    let ready = runtime
        .block_on(writable_rx)
        .expect("writable probe result");
    assert!(
        ready,
        "a writable UDP socket must be Ready on the first poll_writable — a \
         Pending here defers quinn's handshake-completing transmit behind a \
         readiness round trip (finding 2026-12-13)"
    );
    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .expect("shutdown worker");
    runtime.join().expect("join worker");
}
