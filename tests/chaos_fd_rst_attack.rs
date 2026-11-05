//! Adversarial network fault and rapid connection teardown tests.
//!
//! Attack targets:
//! 1. SO_LINGER(0) RST Attack:
//!    Server initiates `read_rent` on an accepted connection. Client connects,
//!    optionally sends bytes, and immediately aborts the connection via `SO_LINGER(0)`
//!    (forcing kernel TCP RST). Server must cleanly receive ECONNRESET or appropriate
//!    error without panicking, without leaking descriptor leases, and without corrupting
//!    the backend slot table.
//! 2. Rapid FD Number Recycling Loop:
//!    Client connects and immediately closes hundreds of times in a tight loop while
//!    the server accepts and schedules `read_rent`. Verify that the OS kernel reuses
//!    file descriptor numbers, and that `DescriptorLease` / `DescriptorQuarantined`
//!    isolates in-flight operations to prevent descriptor aliasing or cross-talk.
//! 3. Half-close / shutdown(Write) race:
//!    Client calls `shutdown(Shutdown::Write)` while server is in the middle of
//!    `read_rent` and `write_rent`. Verify clean EOF handling in `read_rent_lease`.
//! 4. Mid-flight socket drop:
//!    Drop the `AsyncTcpStream` while `write_rent` / `read_rent` is actively in-flight.
//!    Verify that the underlying FD is safely quarantined/managed and not prematurely
//!    closed or corrupted while in flight.

use futures::future;
use rust_miniss::buffer::Buffer;
use rust_miniss::cpu::with_io_state;
use rust_miniss::lease::{
    confirm_all_terminal, premature_reclaims_detected, purge_quarantine_for_test,
    quarantined_descriptor_count, reclaim_descriptor_quarantine, DescriptorLease, RentLease,
};
use rust_miniss::net::AsyncTcpListener;
use rust_miniss::timer::timeout;
use rust_miniss::Runtime;
use socket2::Socket;
use std::collections::HashSet;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::task::Context;
use std::time::Duration;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Queries whether the given raw file descriptor is still open in this process.
fn fd_is_open(raw_fd: RawFd) -> bool {
    // SAFETY: F_GETFD is a non-mutating query on descriptor table state.
    unsafe { libc::fcntl(raw_fd, libc::F_GETFD) != -1 }
}

/// Helper to connect a standard TCP client and set SO_LINGER(0) for forced RST abort.
fn connect_with_linger_zero(addr: SocketAddr) -> std::io::Result<TcpStream> {
    let client = TcpStream::connect(addr)?;
    let sock = Socket::from(client);
    sock.set_linger(Some(Duration::ZERO))?;
    let client: TcpStream = sock.into();
    Ok(client)
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 1: SO_LINGER(0) RST Attack
// ─────────────────────────────────────────────────────────────────────────────

/// Attack 1A: Client sends 4 bytes and immediately aborts via SO_LINGER(0).
/// Server initiates `read_rent`. Server must cleanly receive ECONNRESET
/// (or the 4 bytes followed by ECONNRESET on next read) without panicking,
/// leaking leases, or corrupting the slot table.
#[test]
fn test_so_linger_rst_after_data() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let (tx, rx) = std::sync::mpsc::channel();

            let client_handle = std::thread::spawn(move || {
                let mut client = connect_with_linger_zero(addr).expect("client connect");
                let _ = client.write_all(b"PING");
                let _ = client.flush();
                // Wait for server to accept
                rx.recv().expect("wait for server accept");
                // Dropping client with linger(0) forces kernel TCP RST
                drop(client);
            });

            let (stream, _) = listener.accept().await.expect("accept");
            tx.send(()).expect("notify client of accept");

            let buf = Buffer::with_capacity(64);
            let first_read = stream.read_rent(buf).await;

            match first_read {
                Ok((n, returned_buf)) => {
                    // Received bytes before RST arrived; subsequent read must see ECONNRESET or EOF.
                    assert!(n > 0, "expected non-zero bytes if read succeeded");
                    assert_eq!(&returned_buf[..n], b"PING");

                    let buf2 = Buffer::with_capacity(64);
                    let second_read = stream.read_rent(buf2).await;
                    match second_read {
                        Err(err) => {
                            let os_err = err.raw_os_error();
                            assert!(
                                os_err == Some(libc::ECONNRESET)
                                    || err.kind() == std::io::ErrorKind::ConnectionReset,
                                "expected ECONNRESET, got: {err:?}"
                            );
                        }
                        Ok((0, _)) => {
                            // EOF on some platforms depending on socket buffer state
                        }
                        Ok((n, _)) => panic!("unexpected data on aborted socket: {n} bytes"),
                    }
                }
                Err(err) => {
                    let os_err = err.raw_os_error();
                    assert!(
                        os_err == Some(libc::ECONNRESET)
                            || err.kind() == std::io::ErrorKind::ConnectionReset,
                        "expected ECONNRESET, got: {err:?}"
                    );
                }
            }

            drop(stream);
            client_handle.join().expect("join client thread");

            // Audit: ensure zero leaked descriptors, slots, or backend balances
            with_io_state(|state| {
                assert_eq!(
                    state.io_backend.pending_operation_count(),
                    0,
                    "no pending ops after RST"
                );
                assert_eq!(
                    state.io_backend.retained_descriptor_count(),
                    0,
                    "no retained descriptors after RST"
                );
                assert!(
                    state.io_backend.resource_balance().is_balanced_and_empty(),
                    "resource balance must be empty"
                );
            });
            assert_eq!(quarantined_descriptor_count(), 0);

            // Verify slot table health: listener accepts another clean connection
            let check_client = std::thread::spawn(move || {
                let mut client = TcpStream::connect(addr).expect("connect subsequent");
                client.write_all(b"HEALTHY").expect("write subsequent");
                let mut reply = [0u8; 2];
                client.read_exact(&mut reply).expect("read subsequent");
                assert_eq!(&reply, b"OK");
            });

            let (stream, _) = listener.accept().await.expect("accept subsequent");
            let (n, buf) = stream
                .read_rent(Buffer::with_capacity(64))
                .await
                .expect("read subsequent");
            assert_eq!(&buf[..n], b"HEALTHY");
            let (wn, _) = stream
                .write_rent(Buffer::from_slice(b"OK"))
                .await
                .expect("write subsequent");
            assert_eq!(wn, 2);
            drop(stream);

            check_client.join().expect("join check_client thread");
        })
        .await
        .expect("test_so_linger_rst_after_data timed out");
    });
}

/// Attack 1B: Client connects and aborts immediately via SO_LINGER(0) with NO data sent.
/// Server initiates `read_rent` and must receive ECONNRESET without panic.
#[test]
fn test_so_linger_rst_immediate() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let (tx, rx) = std::sync::mpsc::channel();

            let client_handle = std::thread::spawn(move || {
                let client = connect_with_linger_zero(addr).expect("client connect");
                // Wait for server to accept connection before aborting
                rx.recv().expect("wait for server accept");
                // Immediately drop with linger(0) -> instant RST on accepted stream
                drop(client);
            });

            let (stream, _) = listener.accept().await.expect("accept");
            tx.send(()).expect("notify client of accept");

            let buf = Buffer::with_capacity(64);
            let res = stream.read_rent(buf).await;
            let err = res.expect_err("read_rent must fail on immediate RST");
            let os_err = err.raw_os_error();
            assert!(
                os_err == Some(libc::ECONNRESET)
                    || err.kind() == std::io::ErrorKind::ConnectionReset,
                "expected ECONNRESET, got: {err:?}"
            );
            drop(stream);

            client_handle.join().expect("join client handle");

            with_io_state(|state| {
                assert_eq!(state.io_backend.pending_operation_count(), 0);
                assert_eq!(state.io_backend.retained_descriptor_count(), 0);
                assert!(state.io_backend.resource_balance().is_balanced_and_empty());
            });
            assert_eq!(quarantined_descriptor_count(), 0);
        })
        .await
        .expect("test_so_linger_rst_immediate timed out");
    });
}

/// Attack 1C: Rapid RST Flood.
/// 100 consecutive clients connect and immediately abort via SO_LINGER(0).
/// Server accepts all, handles RST, and verifies zero leaks and uncorrupted slot table.
#[test]
fn test_so_linger_rst_flood() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            const FLOOD_COUNT: usize = 100;

            for i in 0..FLOOD_COUNT {
                let client = connect_with_linger_zero(addr).expect("connect");
                let (stream, _) = listener.accept().await.expect("accept");

                // Immediately RST from client
                drop(client);

                let buf = Buffer::with_capacity(32);
                let res = stream.read_rent(buf).await;
                // res can be ECONNRESET or Ok(0) EOF depending on kernel RST arrival
                if let Err(err) = res {
                    let os_err = err.raw_os_error();
                    assert!(
                        os_err == Some(libc::ECONNRESET)
                            || err.kind() == std::io::ErrorKind::ConnectionReset,
                        "iteration {i}: expected ECONNRESET, got {err:?}"
                    );
                }

                drop(stream);
            }

            with_io_state(|state| {
                assert_eq!(
                    state.io_backend.pending_operation_count(),
                    0,
                    "zero pending ops after flood"
                );
                assert_eq!(
                    state.io_backend.retained_descriptor_count(),
                    0,
                    "zero retained descriptors after flood"
                );
                assert!(
                    state.io_backend.resource_balance().is_balanced_and_empty(),
                    "ledger balanced after flood"
                );
            });
            assert_eq!(quarantined_descriptor_count(), 0);

            // Abort before accept flood: clients connect and abort with SO_LINGER(0)
            // BEFORE server calls accept(). Server's accept() loop must discard embryonic
            // RST sockets and cleanly accept subsequent valid connections.
            for _ in 0..20 {
                let client = connect_with_linger_zero(addr).expect("connect linger zero");
                drop(client);
            }

            // Final check: listener still functions normally
            let (stream, _) = {
                let mut client = TcpStream::connect(addr).expect("connect probe");
                let (server_stream, _) = listener.accept().await.expect("accept probe");
                client.write_all(b"PING").expect("write probe");
                let (n, buf) = server_stream
                    .read_rent(Buffer::with_capacity(32))
                    .await
                    .expect("read probe");
                assert_eq!(&buf[..n], b"PING");
                (server_stream, client)
            };
            drop(stream);
        })
        .await
        .expect("test_so_linger_rst_flood timed out");
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 2: Rapid FD Number Recycling Loop
// ─────────────────────────────────────────────────────────────────────────────

/// Attack 2A: 500 connections connect, exchange tagged payload, and immediately close.
/// The OS kernel rapidly reuses the exact same integer file descriptor number.
/// Verify that no descriptor aliasing or cross-talk occurs across recycled FDs.
#[test]
fn test_rapid_fd_recycling_clean_teardown() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            const ITERATIONS: usize = 500;
            let mut distinct_server_fds = HashSet::new();

            for i in 0..ITERATIONS {
                let mut client = TcpStream::connect(addr).expect("client connect");
                let (stream, _) = listener.accept().await.expect("server accept");

                let raw_fd = stream.as_raw_fd();
                distinct_server_fds.insert(raw_fd);

                // Send iteration-specific tagged payload
                let payload = format!("FD-REUSE-{i}");
                client.write_all(payload.as_bytes()).expect("client write");

                let buf = Buffer::with_capacity(64);
                let (n, returned_buf) = stream.read_rent(buf).await.expect("server read");
                assert_eq!(
                    &returned_buf[..n],
                    payload.as_bytes(),
                    "cross-talk detected at iteration {i}: payload mismatch"
                );

                // Reply back
                let reply_payload = format!("ACK-{i}");
                let (wn, _) = stream
                    .write_rent(Buffer::from_slice(reply_payload.as_bytes()))
                    .await
                    .expect("server write");
                assert_eq!(wn, reply_payload.len());

                let mut client_reply = vec![0u8; reply_payload.len()];
                client
                    .read_exact(&mut client_reply)
                    .expect("client read exact");
                assert_eq!(&client_reply, reply_payload.as_bytes());

                drop(stream);
                drop(client);
            }

            // Verify that the kernel DID aggressively recycle integer FD numbers:
            // 500 iterations should only use a tiny fraction of 500 distinct FDs.
            assert!(
                distinct_server_fds.len() < 25,
                "OS kernel did not recycle FDs: observed {} distinct FDs across {} connections",
                distinct_server_fds.len(),
                ITERATIONS
            );

            with_io_state(|state| {
                assert_eq!(state.io_backend.pending_operation_count(), 0);
                assert_eq!(state.io_backend.retained_descriptor_count(), 0);
                assert!(state.io_backend.resource_balance().is_balanced_and_empty());
            });
            assert_eq!(quarantined_descriptor_count(), 0);
        })
        .await
        .expect("test_rapid_fd_recycling_clean_teardown timed out");
    });
}

/// Attack 2B: In-flight Abandonment & Rapid FD Recycling.
/// Connection A connects, server submits `read_rent` (which goes in-flight because
/// Client A sends no data). Server then immediately ABANDONS / DROPS Connection A
/// mid-flight. Connection B immediately connects and the OS kernel allocates the
/// exact same integer FD number. Client B sends unique data.
/// Verify that Connection B receives its own data with zero interference from A.
#[test]
fn test_rapid_fd_recycling_midflight_abandonment() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            const ITERATIONS: usize = 200;
            let mut reused_fd_count = 0;

            for i in 0..ITERATIONS {
                // 1. Client A connects
                let client_a = TcpStream::connect(addr).expect("client A connect");
                let (stream_a, _) = listener.accept().await.expect("accept A");
                let fd_a = stream_a.as_raw_fd();
                let stream_a = Rc::new(stream_a);
                let stream_a_clone = stream_a.clone();

                // 2. Server schedules read_rent on stream_a; client_a sends nothing, so it stays in flight
                let mut read_fut_a =
                    Box::pin(
                        async move { stream_a_clone.read_rent(Buffer::with_capacity(64)).await },
                    );
                let waker = futures::task::noop_waker();
                let mut cx = Context::from_waker(&waker);

                // Polling once submits Op::ReadRent into the backend
                assert!(
                    read_fut_a.as_mut().poll(&mut cx).is_pending(),
                    "read_rent should be pending while client_a is silent"
                );

                // 3. Mid-flight drop of both the future and the stream!
                drop(read_fut_a);
                drop(stream_a);
                drop(client_a);

                // 4. Immediately connect Client B
                let mut client_b = TcpStream::connect(addr).expect("client B connect");
                let (stream_b, _) = listener.accept().await.expect("accept B");
                let fd_b = stream_b.as_raw_fd();

                if fd_a == fd_b {
                    reused_fd_count += 1;
                }

                // 5. Client B sends tagged data
                let tag = format!("CLIENT-B-DATA-{i}");
                client_b.write_all(tag.as_bytes()).expect("client B write");

                // 6. Server reads from stream_b
                let buf = Buffer::with_capacity(64);
                let (n, returned_buf) = stream_b.read_rent(buf).await.expect("server read B");
                assert_eq!(
                    &returned_buf[..n],
                    tag.as_bytes(),
                    "stale event or aliasing detected on recycled FD {fd_b}"
                );

                drop(stream_b);
                drop(client_b);
            }

            // Verify kernel reused FDs extensively
            assert!(
                reused_fd_count > 0,
                "expected at least one exact FD number reuse, saw: {reused_fd_count}"
            );

            with_io_state(|state| {
                assert_eq!(state.io_backend.pending_operation_count(), 0);
                assert_eq!(state.io_backend.retained_descriptor_count(), 0);
                assert!(state.io_backend.resource_balance().is_balanced_and_empty());
            });
            assert_eq!(quarantined_descriptor_count(), 0);
        })
        .await
        .expect("test_rapid_fd_recycling_midflight_abandonment timed out");
    });
}

/// Attack 2C: Explicit `DescriptorQuarantined` isolation against FD reuse hijacking.
/// When a lease is quarantined, the underlying OS file descriptor MUST remain open,
/// preventing the OS kernel from issuing that integer FD to fresh `pipe(2)` or `socket(2)` calls.
#[test]
fn test_descriptor_quarantine_prevents_fd_aliasing() {
    purge_quarantine_for_test();

    let pipe_pair = {
        let mut fds = [0; 2];
        // SAFETY: fds points to two writable RawFd slots for pipe(2).
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0);
        (
            // SAFETY: pipe(2) returned two valid, exclusively owned descriptors.
            unsafe { OwnedFd::from_raw_fd(fds[0]) },
            // SAFETY: pipe(2) returned two valid, exclusively owned descriptors.
            unsafe { OwnedFd::from_raw_fd(fds[1]) },
        )
    };

    let raw_read_fd = pipe_pair.0.as_raw_fd();
    let lease = DescriptorLease::new(pipe_pair.0).submit().quarantine();
    drop(lease); // Quarantined

    assert_eq!(quarantined_descriptor_count(), 1);
    assert!(
        fd_is_open(raw_read_fd),
        "quarantined descriptor must stay open"
    );

    // Premature reclaim is rejected:
    assert_eq!(reclaim_descriptor_quarantine(), 0);
    assert!(premature_reclaims_detected() > 0);

    // Attempt to hijack raw_read_fd by creating 128 new pipes
    let mut observed_hijack = false;
    for _ in 0..128 {
        let mut fds = [0; 2];
        // SAFETY: fds points to two writable RawFd slots for probe pipe(2).
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc == 0 {
            if fds[0] == raw_read_fd || fds[1] == raw_read_fd {
                observed_hijack = true;
            }
            // SAFETY: probe descriptors are exclusively owned and closed once.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
        }
    }
    assert!(
        !observed_hijack,
        "kernel was able to reissue quarantined FD {raw_read_fd}!"
    );

    // Legitimate terminal confirmation frees the descriptor
    confirm_all_terminal();
    assert_eq!(reclaim_descriptor_quarantine(), 1);
    assert!(
        !fd_is_open(raw_read_fd),
        "descriptor must be closed after terminal reclaim"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 3: Half-close / shutdown(Write) race
// ─────────────────────────────────────────────────────────────────────────────

/// Attack 3A: Client calls `shutdown(Shutdown::Write)` while server is waiting in `read_rent_lease`.
/// Verify clean EOF handling (`n == 0`), buffer retention, and linear lease state transition.
#[test]
fn test_half_close_shutdown_write_clean_eof() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let client_handle = std::thread::spawn(move || {
                let client = TcpStream::connect(addr).expect("client connect");
                // Half-close write end (sends TCP FIN)
                client
                    .shutdown(Shutdown::Write)
                    .expect("shutdown client write");
                // Keep client alive until server observes EOF
                drop(client);
            });

            let (stream, _) = listener.accept().await.expect("accept");

            let lease = RentLease::new(Buffer::with_capacity(128));
            let (n, buf, returned_lease) = stream
                .read_rent_lease(lease)
                .await
                .expect("read_rent_lease");

            assert_eq!(n, 0, "EOF must yield 0 bytes read");
            assert_eq!(buf.len(), 0);
            assert!(
                returned_lease.is_completed(),
                "lease must be marked completed"
            );

            // Subsequent read on half-closed socket must consistently return 0 (EOF)
            let second_lease = RentLease::new(buf);
            let (n2, _, returned2) = stream
                .read_rent_lease(second_lease)
                .await
                .expect("second read");
            assert_eq!(n2, 0);
            assert!(returned2.is_completed());

            drop(stream);
            client_handle.join().expect("join client handle");

            with_io_state(|state| {
                assert_eq!(state.io_backend.pending_operation_count(), 0);
                assert_eq!(state.io_backend.retained_descriptor_count(), 0);
                assert!(state.io_backend.resource_balance().is_balanced_and_empty());
            });
            assert_eq!(quarantined_descriptor_count(), 0);
        })
        .await
        .expect("test_half_close_shutdown_write_clean_eof timed out");
    });
}

/// Attack 3B: Bidirectional TCP Half-close:
/// Client calls `shutdown(Shutdown::Write)`. Server observes EOF, but Server is
/// still able to write response data back to the Client! Client reads the response cleanly.
#[test]
fn test_half_close_bidirectional_server_reply() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let client_handle = std::thread::spawn(move || {
                let mut client = TcpStream::connect(addr).expect("client connect");

                // Client half-closes write
                client.shutdown(Shutdown::Write).expect("shutdown write");

                // Client reads server's reply
                let mut reply = Vec::new();
                client.read_to_end(&mut reply).expect("client read_to_end");
                assert_eq!(&reply, b"SERVER-RESPONSE-AFTER-CLIENT-FIN");
            });

            let (stream, _) = listener.accept().await.expect("accept");

            let lease = RentLease::new(Buffer::with_capacity(64));
            let (n, _, _) = stream.read_rent_lease(lease).await.expect("read EOF");
            assert_eq!(n, 0, "expected EOF from client FIN");

            // Server can still write back to client after client half-closed!
            let reply_msg = b"SERVER-RESPONSE-AFTER-CLIENT-FIN";
            let (wn, _) = stream
                .write_rent(Buffer::from_slice(reply_msg))
                .await
                .expect("server write_rent");
            assert_eq!(wn, reply_msg.len());

            drop(stream);
            client_handle.join().expect("join client handle");

            with_io_state(|state| {
                assert_eq!(state.io_backend.pending_operation_count(), 0);
                assert_eq!(state.io_backend.retained_descriptor_count(), 0);
                assert!(state.io_backend.resource_balance().is_balanced_and_empty());
            });
        })
        .await
        .expect("test_half_close_bidirectional_server_reply timed out");
    });
}

/// Attack 3C: Concurrent `read_rent_lease` and `write_rent` on the server while client shuts down write.
#[test]
fn test_half_close_race_concurrent_read_write() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let client_handle = std::thread::spawn(move || {
                let mut client = TcpStream::connect(addr).expect("client connect");

                // Read server's payload first
                let mut buf = [0u8; 18];
                client.read_exact(&mut buf).expect("client read_exact");
                assert_eq!(&buf, b"CONCURRENT-PAYLOAD");

                // Then half-close write
                client.shutdown(Shutdown::Write).expect("shutdown write");
                drop(client);
            });

            let (stream, _) = listener.accept().await.expect("accept");
            let stream = Rc::new(stream);

            let stream_read = stream.clone();
            let read_task = async move {
                let lease = RentLease::new(Buffer::with_capacity(64));
                let (n, _, returned) = stream_read
                    .read_rent_lease(lease)
                    .await
                    .expect("read_rent_lease");
                assert_eq!(n, 0, "expected EOF");
                assert!(returned.is_completed());
            };

            let stream_write = stream.clone();
            let write_task = async move {
                let (wn, _) = stream_write
                    .write_rent(Buffer::from_slice(b"CONCURRENT-PAYLOAD"))
                    .await
                    .expect("write_rent");
                assert_eq!(wn, 18);
            };

            future::join(read_task, write_task).await;
            drop(stream);
            client_handle.join().expect("join client handle");

            with_io_state(|state| {
                assert_eq!(state.io_backend.pending_operation_count(), 0);
                assert_eq!(state.io_backend.retained_descriptor_count(), 0);
                assert!(state.io_backend.resource_balance().is_balanced_and_empty());
            });
        })
        .await
        .expect("test_half_close_race_concurrent_read_write timed out");
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 4: Mid-flight socket drop
// ─────────────────────────────────────────────────────────────────────────────

/// Attack 4A: Fill the socket send buffer until `write_rent` blocks (EAGAIN/WouldBlock),
/// queuing an in-flight operation in the backend. Then drop `AsyncTcpStream` and the
/// future mid-flight. Verify that the operation is safely cancelled and descriptor
/// ownership is cleanly relinquished without leaking.
#[test]
fn test_midflight_write_rent_socket_drop() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            // Client connects but NEVER reads, causing server send buffer to fill up
            let client = TcpStream::connect(addr).expect("client connect");
            let sock = Socket::from(client);
            let _ = sock.set_recv_buffer_size(4096);
            let client: TcpStream = sock.into();

            let (stream, _) = listener.accept().await.expect("accept");

            // Wrap stream in Rc so we can initiate write_rent
            let stream = Rc::new(stream);
            let mut pending_fut = None;

            // Fill the socket send buffer using write_rent itself until it returns Pending
            for _ in 0..100 {
                let s = stream.clone();
                let mut fut = Box::pin(async move {
                    let buf = Buffer::from_slice(&vec![b'W'; 128 * 1024]);
                    s.write_rent(buf).await
                });
                let waker = futures::task::noop_waker();
                let mut cx = Context::from_waker(&waker);

                if fut.as_mut().poll(&mut cx).is_pending() {
                    pending_fut = Some(fut);
                    break;
                }
            }

            let pinned =
                pending_fut.expect("write_rent must become pending when send buffer fills");

            // Verify backend has an operation pending
            with_io_state(|state| {
                assert!(
                    state.io_backend.pending_operation_count() > 0,
                    "operation must be pending in backend"
                );
            });

            // Mid-flight drop: drop the in-flight future AND the AsyncTcpStream
            drop(pinned);
            drop(stream);

            // Cancellation must have reclaimed the slot
            with_io_state(|state| {
                assert_eq!(
                    state.io_backend.pending_operation_count(),
                    0,
                    "cancelled write must not remain pending"
                );
                assert_eq!(
                    state.io_backend.retained_descriptor_count(),
                    0,
                    "retained descriptors must be 0 after drop"
                );
                assert!(
                    state.io_backend.resource_balance().is_balanced_and_empty(),
                    "ledger must be balanced after midflight write drop"
                );
            });

            drop(client);
        })
        .await
        .expect("test_midflight_write_rent_socket_drop timed out");
    });
}

/// Attack 4B: Drop `AsyncTcpStream` while `read_rent` is actively in-flight waiting for data.
/// Verify clean cancellation, zero leaked slots, and no descriptor leaks.
#[test]
fn test_midflight_read_rent_socket_drop() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, async {
            purge_quarantine_for_test();

            let mut listener = AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let client = TcpStream::connect(addr).expect("client connect");
            let (stream, _) = listener.accept().await.expect("accept");
            let _raw_fd = stream.as_raw_fd();

            let stream = Rc::new(stream);
            let stream_clone = stream.clone();

            let mut fut =
                Box::pin(async move { stream_clone.read_rent(Buffer::with_capacity(64)).await });

            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);

            // First poll arms the read operation in the backend
            assert!(
                fut.as_mut().poll(&mut cx).is_pending(),
                "read must be pending when client sends no data"
            );

            with_io_state(|state| {
                assert!(state.io_backend.pending_operation_count() > 0);
            });

            // Drop future and stream mid-flight
            drop(fut);
            drop(stream);

            with_io_state(|state| {
                assert_eq!(state.io_backend.pending_operation_count(), 0);
                assert_eq!(state.io_backend.retained_descriptor_count(), 0);
                assert!(state.io_backend.resource_balance().is_balanced_and_empty());
            });

            drop(client);
        })
        .await
        .expect("test_midflight_read_rent_socket_drop timed out");
    });
}
