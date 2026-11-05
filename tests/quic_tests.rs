use futures::channel::oneshot;
use quinn::udp::RecvMeta;
use quinn::AsyncUdpSocket;
use rust_miniss::cpu::with_io_state;
use rust_miniss::multicore::{current_core_handle, CoreMessage, MultiCoreRuntime};
use rust_miniss::quic::{MinissUdpPoller, MinissUdpSocket, QuicSocketBuffers};
use std::io::IoSliceMut;
use std::net::UdpSocket;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

#[test]
fn cross_shard_socket_drop_retires_under_full_inbox_pressure() {
    let runtime = MultiCoreRuntime::new(Some(2)).expect("two worker shards");
    let socket = Arc::new(
        MinissUdpSocket::new(
            UdpSocket::bind("127.0.0.1:0").expect("bind UDP socket"),
            QuicSocketBuffers::default(),
        )
        .expect("create miniss UDP socket"),
    );
    let (setup_tx, setup_rx) = std::sync::mpsc::channel();
    runtime
        .spawn_on(0, {
            let socket = Arc::clone(&socket);
            async move {
                let handle = current_core_handle().expect("owner shard handle");
                let mut bytes = [0_u8; 128];
                let mut bufs = [IoSliceMut::new(&mut bytes)];
                let mut meta = [RecvMeta::default()];
                let waker = std::task::Waker::noop().clone();
                let mut cx = Context::from_waker(&waker);
                let pending = socket.poll_recv(&mut cx, &mut bufs, &mut meta).is_pending();
                setup_tx.send((handle, pending)).expect("test remains live");
            }
        })
        .expect("submit pending receive setup");
    let (handle, pending) = setup_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("receive setup result");
    assert!(pending, "empty UDP socket completed receive");

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    runtime
        .spawn_on(0, async move {
            std::future::poll_fn(move |_| {
                let _ = started_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(1))
                    .expect("release blocked shard task");
                Poll::Ready(())
            })
            .await;
        })
        .expect("submit shard blocker");
    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("owner shard did not enter blocker");

    let mut ordinary_inbox_full = false;
    for from_core in 0..5000 {
        if !handle.post(CoreMessage::Ping { from_core }) {
            ordinary_inbox_full = true;
            break;
        }
    }
    drop(socket);
    release_tx.send(()).expect("release owner shard");
    assert!(ordinary_inbox_full, "ordinary inbox did not reach capacity");

    let (retired_tx, retired_rx) = std::sync::mpsc::channel();
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut submitted = false;
    while std::time::Instant::now() < deadline {
        let retired_tx = retired_tx.clone();
        if runtime
            .spawn_on(0, async move {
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
        .recv_timeout(Duration::from_secs(1))
        .expect("retirement check timed out");
    let (queued_retirements, reserved_retirements) = handle.io_retirement_counts();
    assert_eq!(
        pending_after, 0,
        "cross-shard drop left the pending QUIC receive registered; queued={queued_retirements}, reserved={reserved_retirements}"
    );

    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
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
        .spawn_on(0, {
            let socket = socket.clone();
            async move {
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
        .spawn_on(1, {
            let socket = socket.clone();
            async move {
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
        .spawn_on(0, {
            let poller = poller.clone();
            async move {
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
        .spawn_on(1, async move {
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
    runtime
        .spawn_on(0, {
            let socket = socket.clone();
            async move {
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
    drop(socket);

    let (pending_before, pending_after) = runtime.block_on(rx).expect("pending receive task");
    assert!(pending_before > 0);
    assert_eq!(pending_after, 0, "owner drop left a receive operation live");
    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .expect("shutdown workers");
}
