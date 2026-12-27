//! Pinning tests for the native `tokio::io` impls on miniss types (AGENTS.md
//! MUST #10).
//!
//! The compatibility surface under test is `src/compat.rs`: `tokio::io`
//! `AsyncRead`/`AsyncWrite` implemented **directly on
//! `rust_miniss::net::AsyncTcpStream`**, with no wrapper newtype and no
//! `tokio_util::compat` step. Every promise in that module's semantics mapping
//! tables has a named test here; the rows that say "use the miniss name
//! instead" (`timer`, `spawn_local`, `sync`, the listener, the datagram
//! socket) are pinned against those native miniss APIs.
//!
//! Every wait is bounded with `rust_miniss::timer::timeout`, so a promise that
//! is removed makes its test **fail** at the bound instead of hanging. No test
//! here is skipped by an ignore attribute, and no wait is unbounded.
//!
//! Compile-time promises (`!Send`, `Unpin`, trait surface, re-export identity of
//! the native API) are pinned with type assertions: removing the promise makes
//! this test binary fail to compile, which is a failure, not a hang.

use std::io::{IoSlice, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream};
use std::time::Duration;

use static_assertions::{assert_impl_all, assert_not_impl_any};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use rust_miniss::error::RuntimeError;
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket};
use rust_miniss::{timer, MultiCoreRuntime, Runtime};

/// Upper bound for any single wait in this file. Generous for loopback I/O and
/// small enough that a broken promise fails the suite quickly.
const BOUND: Duration = Duration::from_secs(10);

fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

/// A connected std peer plus its miniss-side stream, so a test can observe real
/// socket bytes (including EOF) from outside the shard.
fn connected_pair() -> (AsyncTcpStream, StdTcpStream) {
    let std_listener = StdTcpListener::bind(loopback()).expect("bind std listener");
    let addr = std_listener.local_addr().expect("std local_addr");
    let peer = StdTcpStream::connect(addr).expect("std connect");
    peer.set_read_timeout(Some(BOUND)).expect("read timeout");
    let (server_side, _) = std_listener.accept().expect("std accept");
    (AsyncTcpStream::from(server_side), peer)
}

// ─── Compile-time pins ──────────────────────────────────────────────────────

#[test]
fn native_stream_is_shard_local_and_speaks_tokio_io() {
    // A connected stream owns shard-affine state (descriptor lease, borrowed
    // read/write adapter, multishot arm), so it is `!Send + !Sync` by
    // construction (AGENTS.md MUST #3). Tokio's `TcpStream` is migratable; ours
    // is not, and that difference is the point of the port, not an accident.
    assert_not_impl_any!(AsyncTcpStream: Send, Sync);

    // A datagram socket carries no armed-op adaptation state, so it stays
    // `Send + Sync`. Pinned so no compatibility wrapper re-introduces an `Rc`
    // around it and silently narrows the type.
    assert_impl_all!(AsyncUdpSocket: Send, Sync);

    // The whole point: the ecosystem traits are satisfied by the miniss type
    // itself, and `Unpin` holds because every generic consumer requires it.
    fn assert_tokio_stream<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>() {}
    assert_tokio_stream::<AsyncTcpStream>();

    // The `futures::io` impls are not replaced by the addition above.
    fn assert_futures_stream<T: futures::io::AsyncRead + futures::io::AsyncWrite + Unpin>() {}
    assert_futures_stream::<AsyncTcpStream>();
}

// ─── AsyncRead / AsyncWrite on AsyncTcpStream ───────────────────────────────

#[test]
fn native_tcp_stream_roundtrip_without_compat() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener = AsyncTcpListener::bind(loopback()).expect("bind listener");
        let addr = listener.local_addr().expect("listener local_addr");
        assert_ne!(addr.port(), 0, "local_addr must report the bound port");

        let server = async {
            let (mut stream, _peer) = listener.accept().await.expect("accept");
            // `tokio::io::AsyncWrite` / `AsyncRead` on the bare miniss stream:
            // no `Compat`, no facade newtype.
            stream.write_all(b"pong").await.expect("server write");
            stream.flush().await.expect("server flush");
            let mut echoed = [0u8; 4];
            stream.read_exact(&mut echoed).await.expect("server read");
            assert_eq!(&echoed, b"ping");
        };

        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.expect("connect");
            stream.write_all(b"ping").await.expect("client write");
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).await.expect("client read");
            assert_eq!(&buf, b"pong");
        };

        timer::timeout(BOUND, async { futures::future::join(server, client).await })
            .await
            .expect("the native tokio::io roundtrip must complete within the bound");
    });
}

#[test]
fn native_tcp_stream_shutdown_sends_eof_to_the_peer() {
    let (mut stream, mut peer) = connected_pair();
    let runtime = Runtime::new();
    runtime.block_on(async {
        timer::timeout(BOUND, async {
            stream
                .write_all(b"bye")
                .await
                .expect("write before shutdown");
            stream.flush().await.expect("flush");
            stream
                .shutdown()
                .await
                .expect("poll_shutdown must map to shutdown(SHUT_WR)");
        })
        .await
        .expect("write + shutdown must complete within the bound");
    });

    // Outside the shard: the peer must see the payload and then a real EOF.
    let mut received = Vec::new();
    peer.read_to_end(&mut received)
        .expect("read to EOF must succeed once the half-close lands");
    assert_eq!(received, b"bye");
}

#[test]
fn native_tcp_stream_shutdown_write_sends_eof_but_stays_readable() {
    let (mut stream, mut peer) = connected_pair();
    let runtime = Runtime::new();
    runtime.block_on(async {
        timer::timeout(BOUND, async {
            stream
                .write_all(b"bye")
                .await
                .expect("write before shutdown");
            stream.flush().await.expect("flush");
            stream
                .shutdown_write()
                .await
                .expect("shutdown_write must complete");
        })
        .await
        .expect("write + shutdown_write must complete within the bound");
    });

    // Outside the shard: the peer sees the payload, then EOF from the FIN.
    let mut received = Vec::new();
    peer.read_to_end(&mut received)
        .expect("read to EOF after shutdown_write");
    assert_eq!(received, b"bye");

    // The half-close is one-directional: the peer can still write and the
    // miniss side can still read.
    peer.write_all(b"ack").expect("peer write after EOF");
    runtime.block_on(async {
        let mut echoed = [0u8; 3];
        timer::timeout(BOUND, stream.read_exact(&mut echoed))
            .await
            .expect("read after shutdown_write must complete within the bound")
            .expect("read after shutdown_write");
        assert_eq!(&echoed, b"ack");
    });
}

#[test]
fn native_tcp_stream_shutdown_read_reports_eof() {
    let (mut stream, mut peer) = connected_pair();
    let runtime = Runtime::new();
    runtime.block_on(async {
        timer::timeout(BOUND, async {
            peer.write_all(b"data").expect("peer write");
            stream
                .shutdown_read()
                .await
                .expect("shutdown_read must complete");
            // Divergence between platforms after `SHUT_RD`: Linux still
            // serves bytes already queued and reports EOF once drained;
            // macOS drops the queue and reports EOF immediately. Both then
            // keep reporting EOF, which is the portable contract the pin
            // asserts: loop reads until EOF and never blocks past the bound.
            #[cfg(target_os = "linux")]
            {
                let mut buf = [0u8; 4];
                stream
                    .read_exact(&mut buf)
                    .await
                    .expect("Linux: buffered bytes still readable");
                assert_eq!(&buf, b"data");
            }
            let mut buf = [0u8; 4];
            let n = stream.read(&mut buf).await.expect("read to EOF");
            assert_eq!(n, 0, "shutdown(SHUT_RD) must surface as EOF");
        })
        .await
        .expect("shutdown_read path must complete within the bound");
    });
    let _ = &mut peer;
}

#[test]
fn native_tcp_stream_shutdown_both_closes_both_directions() {
    let (mut stream, mut peer) = connected_pair();
    let runtime = Runtime::new();
    runtime.block_on(async {
        timer::timeout(BOUND, async {
            stream
                .write_all(b"bye")
                .await
                .expect("write before shutdown");
            stream.flush().await.expect("flush");
            stream
                .shutdown_both()
                .await
                .expect("shutdown_both must complete");
            let mut buf = [0u8; 4];
            let n = stream
                .read(&mut buf)
                .await
                .expect("read after shutdown_both");
            assert_eq!(n, 0, "shutdown(SHUT_RDWR) must surface as EOF locally");
        })
        .await
        .expect("shutdown_both path must complete within the bound");
    });

    let mut received = Vec::new();
    peer.read_to_end(&mut received)
        .expect("peer must see EOF after shutdown_both");
    assert_eq!(received, b"bye");
}

#[test]
fn native_tcp_stream_reports_vectored_writes() {
    let (mut stream, mut peer) = connected_pair();
    assert!(
        tokio::io::AsyncWrite::is_write_vectored(&stream),
        "AsyncTcpStream implements writev, so the tokio impl must report it"
    );

    let runtime = Runtime::new();
    let written = runtime.block_on(async {
        let written = timer::timeout(
            BOUND,
            stream.write_vectored(&[IoSlice::new(b"head"), IoSlice::new(b"body")]),
        )
        .await
        .expect("a vectored write must complete within the bound")
        .expect("write_vectored");
        timer::timeout(BOUND, stream.flush())
            .await
            .expect("flush must complete within the bound")
            .expect("flush");
        written
    });

    // A single call may report a partial write; the pin is that both slices are
    // considered, in order, and that the reported count matches the bytes the
    // peer actually receives.
    assert!(written > 0, "a 8-byte loopback write must make progress");
    let mut received = vec![0u8; written];
    peer.read_exact(&mut received).expect("peer read");
    assert_eq!(&received[..], &b"headbody"[..written]);
}

// ─── Listener: the native async fn, not a wrapper ──────────────────────────

#[test]
fn native_tcp_listener_accept_returns_a_connected_stream() {
    let runtime = Runtime::new();
    let mut listener = AsyncTcpListener::bind(loopback()).expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    assert_ne!(addr.port(), 0, "local_addr must report the bound port");

    let mut client = StdTcpStream::connect(addr).expect("std connect");
    client.set_read_timeout(Some(BOUND)).expect("read timeout");
    let client_addr = client.local_addr().expect("client local_addr");
    std::io::Write::write_all(&mut client, b"hi").expect("std client write");

    runtime.block_on(async {
        let (mut stream, peer) = timer::timeout(BOUND, listener.accept())
            .await
            .expect("accept must complete within the bound")
            .expect("accept");

        // `accept` reports the peer address when the completion decodes it, and
        // `None` on the completions that do not (io_uring multishot accept).
        // When it is reported it must be the connecting socket.
        if let Some(peer) = peer {
            assert_eq!(peer, client_addr, "accept must report the peer address");
        }

        let mut buf = [0u8; 2];
        timer::timeout(BOUND, stream.read_exact(&mut buf))
            .await
            .expect("read on the accepted stream must complete within the bound")
            .expect("accepted-stream read");
        assert_eq!(&buf, b"hi");

        // The accepted stream is a plain `AsyncTcpStream`: tokio traits apply.
        timer::timeout(BOUND, stream.write_all(b"ok"))
            .await
            .expect("write must complete within the bound")
            .expect("accepted-stream write");
        timer::timeout(BOUND, stream.flush())
            .await
            .expect("flush must complete within the bound")
            .expect("flush");
    });

    let mut echoed = [0u8; 2];
    client.read_exact(&mut echoed).expect("std peer read");
    assert_eq!(&echoed, b"ok");
}

/// `AsyncTcpListener::from_std` adopts a caller-built listening socket as-is:
/// it issues no bind/listen, sets non-blocking mode, and the adopted listener
/// accepts a real loopback connection through the same readiness path.
///
/// Pin for the `from_std` row in the semantics mapping (MUST #10); it is also
/// the constructor the fatal-accept pin (`grpc_engine_matrix::
/// fatal_accept_error_on_one_shard_stops_the_siblings`) uses to build the
/// socket that fails.
#[test]
fn tcp_listener_from_std_adopts_a_bound_socket() {
    let runtime = Runtime::new();
    let std_listener = StdTcpListener::bind("127.0.0.1:0").expect("std bind");
    let mut listener = AsyncTcpListener::from_std(std_listener).expect("from_std");
    let addr = listener.local_addr().expect("local_addr");
    assert_ne!(addr.port(), 0, "local_addr must report the adopted port");

    let mut client = StdTcpStream::connect(addr).expect("std connect");
    client.set_read_timeout(Some(BOUND)).expect("read timeout");
    std::io::Write::write_all(&mut client, b"hi").expect("std client write");

    runtime.block_on(async {
        let (mut stream, _peer) = timer::timeout(BOUND, listener.accept())
            .await
            .expect("accept on an adopted listener must complete within the bound")
            .expect("adopted accept");
        let mut buf = [0u8; 2];
        timer::timeout(BOUND, stream.read_exact(&mut buf))
            .await
            .expect("read on the accepted stream must complete within the bound")
            .expect("accepted-stream read");
        assert_eq!(&buf, b"hi");
        timer::timeout(BOUND, stream.write_all(b"ok"))
            .await
            .expect("write must complete within the bound")
            .expect("accepted-stream write");
    });

    let mut echoed = [0u8; 2];
    client.read_exact(&mut echoed).expect("std peer read");
    assert_eq!(&echoed, b"ok");
}

// ─── Datagram socket: native async fn, already `Send + Sync` ───────────────

#[test]
fn native_udp_socket_roundtrip() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let server = AsyncUdpSocket::bind(loopback()).expect("bind server");
        let client = AsyncUdpSocket::bind(loopback()).expect("bind client");
        let server_addr = server.local_addr().expect("server local_addr");
        let client_addr = client.local_addr().expect("client local_addr");

        let receiver = async {
            let mut buf = [0u8; 64];
            let (n, from) = timer::timeout(BOUND, server.recv_from(&mut buf))
                .await
                .expect("recv_from must complete within the bound")
                .expect("recv_from");
            assert_eq!(&buf[..n], b"datagram");
            assert_eq!(from, client_addr);
        };
        let sender = async {
            let sent = timer::timeout(BOUND, client.send_to(b"datagram", server_addr))
                .await
                .expect("send_to must complete within the bound")
                .expect("send_to");
            assert_eq!(sent, b"datagram".len());
        };

        timer::timeout(BOUND, async {
            futures::future::join(receiver, sender).await
        })
        .await
        .expect("the datagram roundtrip must complete within the bound");
    });
}

#[test]
fn native_udp_socket_truncates_a_long_datagram() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let server = AsyncUdpSocket::bind(loopback()).expect("bind server");
        let client = AsyncUdpSocket::bind(loopback()).expect("bind client");
        let server_addr = server.local_addr().expect("server local_addr");

        let sender = async {
            client
                .send_to(b"01234567", server_addr)
                .await
                .expect("first datagram");
            client
                .send_to(b"ok", server_addr)
                .await
                .expect("second datagram");
        };
        let receiver = async {
            let mut small = [0u8; 4];
            let (n, _from) = timer::timeout(BOUND, server.recv_from(&mut small))
                .await
                .expect("recv_from must complete within the bound")
                .expect("recv_from");
            assert_eq!(n, 4, "a short buffer truncates the datagram");
            assert_eq!(&small, b"0123");
            // Truncation is discard, not deferral: the tail of the first
            // datagram is gone and the next receive starts at the next
            // datagram boundary (`recvfrom(2)` framing).
            let mut next = [0u8; 64];
            let (n, _from) = timer::timeout(BOUND, server.recv_from(&mut next))
                .await
                .expect("second recv must complete within the bound")
                .expect("second recv");
            assert_eq!(&next[..n], b"ok", "the truncated tail must be discarded");
        };

        timer::timeout(BOUND, async {
            futures::future::join(sender, receiver).await
        })
        .await
        .expect("a truncated receive must still complete within the bound");
    });
}

// ─── Time: miniss names, no tokio re-export namespace ──────────────────────

#[test]
fn native_timer_sleep_completes_under_a_bounded_deadline() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timer::timeout(BOUND, timer::sleep(Duration::from_millis(1)))
            .await
            .expect("timer::sleep must resolve on the miniss timer wheel");
    });
}

#[test]
fn native_timer_timeout_reports_elapsed() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let outcome = timer::timeout(Duration::ZERO, std::future::pending::<()>()).await;
        assert!(
            matches!(outcome, Err(timer::TimeoutError)),
            "a zero deadline against a pending future must report TimeoutError"
        );
    });
}

#[test]
fn native_timer_interval_ticks() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut interval = timer::Interval::new(Duration::from_millis(1));
        timer::timeout(BOUND, interval.tick())
            .await
            .expect("the first tick must resolve");
        timer::timeout(BOUND, interval.tick())
            .await
            .expect("the second tick must resolve one period later");
    });
}

// ─── Sync: the shard-local module under its own name ───────────────────────

#[test]
fn native_sync_oneshot_resolves_under_a_bounded_deadline() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let (tx, rx) = rust_miniss::sync::oneshot::channel::<u8>();
        tx.send(42).expect("send");
        let value = timer::timeout(BOUND, rx)
            .await
            .expect("the oneshot must resolve within the bound")
            .expect("receive");
        assert_eq!(value, 42);
    });
}

// ─── Task: on-core spawn, no cross-core shipping ───────────────────────────

#[test]
fn native_spawn_local_runs_on_a_worker_shard() {
    let runtime = MultiCoreRuntime::new(Some(1)).expect("runtime");
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = runtime.clone();
    runtime
        .start_on(0, move || async move {
            let shard_thread = std::thread::current().id();
            let sender = tx;
            handle
                .spawn_local(async move {
                    // `!Send` state is legal here and nowhere else: the future
                    // is built and polled on the shard that admitted it.
                    let local = std::rc::Rc::new(7_u8);
                    sender
                        .send((*local, shard_thread, std::thread::current().id()))
                        .expect("report from the spawned task");
                })
                .expect("spawn_local on a worker shard must be admitted");
        })
        .expect("start_on");

    let (value, shard_thread, task_thread) = rx
        .recv_timeout(BOUND)
        .expect("the spawned task must run within the bound");
    assert_eq!(value, 7);
    assert_eq!(
        task_thread, shard_thread,
        "the spawned future must be polled on the admitting shard"
    );
    runtime.shutdown().expect("shutdown");
}

#[test]
fn native_spawn_local_rejects_a_non_worker_thread() {
    let runtime = MultiCoreRuntime::new(Some(1)).expect("runtime");
    let result = runtime.spawn_local(async {});
    assert!(
        matches!(result, Err(RuntimeError::TaskFailed(_))),
        "spawn_local outside a worker shard must fail fast, never wait: {result:?}"
    );
    runtime.shutdown().expect("shutdown");
}

#[test]
fn native_tcp_listener_bind_async_serves_echo() {
    let runtime = MultiCoreRuntime::new(Some(1)).expect("runtime");
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = runtime.clone();
    runtime
        .start_on(0, move || async move {
            // Async bind on the worker shard: socket+bind+listen as one
            // backend op (Op::SocketBindListener), descriptor born in the
            // completion and wrapped directly.
            let mut listener = timer::timeout(BOUND, AsyncTcpListener::bind_async(loopback()))
                .await
                .expect("bind_async path must complete within the bound")
                .expect("bind_async must succeed");
            let addr = listener.local_addr().expect("listener local_addr");
            let peer_handle = handle.clone();
            peer_handle
                .spawn_local(async move {
                    // Give the kernel a moment is NOT used: connect's
                    // completion is bounded by the same timer below.
                    let mut peer = timer::timeout(BOUND, AsyncTcpStream::connect(addr))
                        .await
                        .expect("connect must complete within the bound")
                        .expect("connect must succeed");
                    peer.write_all(b"ping").await.expect("peer write");
                    peer.flush().await.expect("peer flush");
                    let mut buf = [0u8; 4];
                    let n = timer::timeout(BOUND, peer.read(&mut buf))
                        .await
                        .expect("peer read must complete within the bound")
                        .expect("peer read must succeed");
                    assert_eq!(&buf[..n], b"ping", "echo must round-trip verbatim");
                })
                .expect("spawn_local peer must be admitted on the worker shard");
            let (mut stream, _) = timer::timeout(BOUND, listener.accept())
                .await
                .expect("accept must complete within the bound")
                .expect("accept must succeed");
            let mut buf = [0u8; 4];
            let n = timer::timeout(BOUND, stream.read(&mut buf))
                .await
                .expect("server read must complete within the bound")
                .expect("server read must succeed");
            assert_eq!(&buf[..n], b"ping");
            stream.write_all(b"ping").await.expect("echo write");
            stream.flush().await.expect("echo flush");
            tx.send(()).expect("report echo completion");
        })
        .expect("start_on");
    rx.recv_timeout(BOUND)
        .expect("echo round-trip must complete within the bound");
    runtime.shutdown().expect("shutdown");
}
