//! Chaos Monkey 4: "UDP & QUIC Adversarial Attacks"
//!
//! Relentless network fault, fuzzing, and storm tests targeting:
//! 1. UDP Cancellation Storm (`test_udp_cancellation_storm`):
//!    Spawn 100 concurrent tasks performing `recv_from_rent` and `send_to_rent` across
//!    local loopback UDP sockets, cancelling them randomly with `timer::timeout` at
//!    10µs to 20ms intervals while datagrams are in flight.
//!    Verify zero buffer leaks, zero quarantined buffer leaks, and that subsequent UDP
//!    operations on the same sockets continue normally.
//! 2. UDP Oversized Datagram Blast (`test_udp_oversized_datagram_blast`):
//!    Send datagrams exceeding 65,507 bytes (IPv4 UDP max payload) and test OS EMSGSIZE handling.
//!    Verify that `send_to_rent` returns EMSGSIZE safely, caller's buffer is properly returned
//!    or recovered, zero panics occur, and the socket remains usable.
//! 3. UDP Port Unreachable / ICMP Storm (`test_udp_icmp_unreachable_storm`):
//!    Blast UDP datagrams to a closed loopback port to trigger asynchronous ICMP Port
//!    Unreachable packets. Then perform `recv_from_rent` / `send_to_rent`.
//!    Verify that asynchronous ICMP errors do not crash the socket or corrupt the I/O driver
//!    slot table.
//! 4. QUIC Malformed Packet & Garbage Flood (`test_quic_malformed_packet_flood`):
//!    Start a QUIC acceptor/server endpoint. Blast thousands of random garbage UDP packets,
//!    truncated Initial headers, invalid version numbers, and corrupt CRYPTO frames directly
//!    to the QUIC UDP port. Verify the server does not panic or deadlock and cleanly discards
//!    invalid datagrams. Immediately follow up with a legitimate QUIC client connection to
//!    prove the endpoint remains fully operational.
//! 5. QUIC Handshake Abort Storm (`test_quic_handshake_abort_storm`):
//!    Initiate 50 rapid QUIC handshakes and abruptly abort them mid-handshake (kill client
//!    socket, send truncated CRYPTO frames). Verify clean teardown, no task leakage in
//!    `TaskArena`, and no memory leaks.

#[path = "common/quiescent.rs"]
mod quiescent;

use futures::future::join_all;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rust_miniss::buffer::Buffer;
use rust_miniss::cpu::with_io_state;
use rust_miniss::lease::{
    purge_quarantine_for_test, quarantined_buffer_count, quarantined_descriptor_count,
};
use rust_miniss::net::AsyncUdpSocket;
use rust_miniss::quic::shutdown::QuicEndpointGuard;
use rust_miniss::quic::{MinissQuicRuntime, QuicAcceptor, QuicLimits};
use rust_miniss::timer::{self, timeout};
use rust_miniss::Runtime;

// Serialize QUIC tests using real loopback sockets so sibling tests don't collide.
static QUIC_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Bounded test runner: runs `test_fn` on a separate thread with a strict deadline.
/// Guarantees that no hanging future or deadlocked driver can stall the test suite.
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

fn certs() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("rcgen");
    (
        cert.cert.into(),
        PrivateKeyDer::Pkcs8(cert.key_pair.serialize_der().into()),
    )
}

fn server_config(
    cert: &CertificateDer<'static>,
    key: &PrivateKeyDer<'static>,
) -> quinn::ServerConfig {
    let mut crypto = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .expect("TLS 1.3")
    .with_no_client_auth()
    .with_single_cert(vec![cert.clone()], key.clone_key())
    .expect("server cert");
    crypto.alpn_protocols = vec![b"chaos/1".to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(crypto).expect("quic server crypto"),
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_millis(200).try_into().expect("idle")));
    config.transport = Arc::new(transport);
    config
}

fn client_config(cert: &CertificateDer<'static>) -> quinn::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).expect("valid certificate");
    let mut crypto = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .expect("TLS 1.3")
    .with_root_certificates(roots)
    .with_no_client_auth();
    crypto.alpn_protocols = vec![b"chaos/1".to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(crypto).expect("quic crypto"),
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_millis(200).try_into().expect("idle")));
    config.transport_config(Arc::new(transport));
    config
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 1: UDP Cancellation Storm
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_udp_cancellation_storm() {
    run_with_timeout(Duration::from_secs(10), || {
        let runtime = Runtime::new();
        runtime.block_on(async {
            purge_quarantine_for_test();

            // Set up 50 pairs of loopback UDP sockets (100 sockets total).
            let mut pairs = Vec::with_capacity(50);
            for _ in 0..50 {
                let sender =
                    AsyncUdpSocket::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
                let receiver =
                    AsyncUdpSocket::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
                pairs.push((Arc::new(sender), Arc::new(receiver)));
            }

            // Spawn 100 concurrent tasks performing recv_from_rent and send_to_rent.
            // Cancel them randomly using timer::timeout at 10µs to 20ms intervals.
            let mut tasks: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>> =
                Vec::with_capacity(100);
            for i in 0..100 {
                let pair_idx = i / 2;
                let (sender, receiver) = (
                    Arc::clone(&pairs[pair_idx].0),
                    Arc::clone(&pairs[pair_idx].1),
                );
                let receiver_addr = receiver.local_addr().unwrap();

                // Generate pseudo-random interval between 10µs and 20,000µs (20ms).
                let micros = 10 + (i * 389 + 17) % 20_000;
                let cancel_dur = Duration::from_micros(micros as u64);

                if i % 2 == 0 {
                    // Receiver task: rent receive with randomized timeout
                    tasks.push(Box::pin(async move {
                        for iter in 0..3 {
                            let iter_dur = cancel_dur + Duration::from_micros((iter * 47) % 500);
                            let buf = Buffer::with_capacity(1024);
                            let _ = timeout(iter_dur, receiver.recv_from_rent(buf)).await;
                        }
                    }));
                } else {
                    // Sender task: rent send with randomized timeout
                    tasks.push(Box::pin(async move {
                        for iter in 0..3 {
                            let iter_dur = cancel_dur + Duration::from_micros((iter * 53) % 500);
                            let payload = format!("storm-datagram-{i}-{iter}");
                            let buf = Buffer::from_slice(payload.as_bytes());
                            let _ =
                                timeout(iter_dur, sender.send_to_rent(buf, receiver_addr)).await;
                        }
                    }));
                }
            }

            // Run the cancellation storm to completion.
            join_all(tasks).await;

            // Post-inspection:
            // 1. Zero buffer leaks and zero quarantined buffer leaks.
            assert_eq!(
                quarantined_buffer_count(),
                0,
                "quarantined buffer count must be zero after cancellation storm"
            );
            assert_eq!(
                quarantined_descriptor_count(),
                0,
                "quarantined descriptor count must be zero after cancellation storm"
            );

            // 2. I/O backend pending operation count must be 0.
            with_io_state(|state| {
                assert_eq!(
                    state.io_backend.pending_operation_count(),
                    0,
                    "all cancelled UDP operations must be deregistered/retired"
                );
            });

            // 3. Drain any lingering datagrams in OS socket queues.
            for (_, receiver) in &pairs {
                let mut drain_buf = [0u8; 1024];
                while let Ok(Ok(_)) =
                    timeout(Duration::from_millis(5), receiver.recv_from(&mut drain_buf)).await
                {
                }
            }

            // 4. Verify that subsequent UDP operations on the same sockets continue normally.
            for (sender, receiver) in &pairs {
                let receiver_addr = receiver.local_addr().unwrap();
                let sender_addr = sender.local_addr().unwrap();

                // Send rent: verify returned buffer is the exact same allocation
                let probe = b"post-storm-probe-payload";
                let owned_buf = Buffer::from_slice(probe);
                let orig_ptr = owned_buf.as_ref().as_ptr();

                let (sent, returned) = sender
                    .send_to_rent(owned_buf, receiver_addr)
                    .await
                    .expect("subsequent send_to_rent on reused socket failed");
                assert_eq!(sent, probe.len());
                assert_eq!(
                    returned.as_ref().as_ptr(),
                    orig_ptr,
                    "send_to_rent must return the exact same allocation"
                );

                // Receive rent
                let recv_buf = Buffer::with_capacity(1024);
                let (received_bytes, from_addr, received_buf) = receiver
                    .recv_from_rent(recv_buf)
                    .await
                    .expect("subsequent recv_from_rent on reused socket failed");
                assert_eq!(received_bytes, probe.len());
                assert_eq!(&received_buf[..received_bytes], probe);
                assert_eq!(from_addr, sender_addr);

                // Reverse ping: receiver sends, sender receives
                let reverse_probe = b"reverse-ping-after-storm";
                let (rev_sent, _) = receiver
                    .send_to_rent(Buffer::from_slice(reverse_probe), sender_addr)
                    .await
                    .expect("reverse send failed");
                assert_eq!(rev_sent, reverse_probe.len());

                let (rev_recv, rev_from, rev_buf) = sender
                    .recv_from_rent(Buffer::with_capacity(1024))
                    .await
                    .expect("reverse recv failed");
                assert_eq!(rev_recv, reverse_probe.len());
                assert_eq!(&rev_buf[..rev_recv], reverse_probe);
                assert_eq!(rev_from, receiver_addr);
            }
        });
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 2: UDP Oversized Datagram Blast
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_udp_oversized_datagram_blast() {
    run_with_timeout(Duration::from_secs(10), || {
        let runtime = Runtime::new();
        runtime.block_on(async {
            purge_quarantine_for_test();

            let sender =
                AsyncUdpSocket::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let receiver =
                AsyncUdpSocket::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let receiver_addr = receiver.local_addr().unwrap();

            // IPv4 UDP maximum payload is 65,507 bytes (65,535 - 20 IP header - 8 UDP header).
            // Datagrams exceeding 65,507 bytes trigger OS EMSGSIZE.
            let oversized_sizes = [65_508, 65_536, 70_000, 100_000, 131_072];

            for size in oversized_sizes {
                let oversized_buf = Buffer::from(vec![0xAA; size]);
                let res = sender.send_to_rent(oversized_buf, receiver_addr).await;

                assert!(
                    res.is_err(),
                    "send_to_rent with {size} bytes must fail with EMSGSIZE, got: {:?}",
                    res.as_ref().map(|(n, _)| *n)
                );
                let err = res.err().unwrap();
                assert_eq!(
                    err.raw_os_error(),
                    Some(libc::EMSGSIZE),
                    "expected EMSGSIZE ({}) for {size} bytes, got: {:?}",
                    libc::EMSGSIZE,
                    err
                );
            }

            // Blast 50 oversized datagrams in rapid succession.
            for i in 0..50 {
                let size = 65_508 + i * 150;
                let buf = Buffer::from(vec![0xBB; size]);
                let res = sender.send_to_rent(buf, receiver_addr).await;
                assert!(res.is_err(), "blast packet {i} must return error");
                assert_eq!(res.err().unwrap().raw_os_error(), Some(libc::EMSGSIZE));
            }

            // Also test oversized datagram via borrowed slice API (send_to).
            let large_slice = vec![0xEE; 80_000];
            let res = sender.send_to(&large_slice, receiver_addr).await;
            assert!(res.is_err(), "send_to with oversized slice must fail");
            assert_eq!(res.err().unwrap().raw_os_error(), Some(libc::EMSGSIZE));

            // Post-inspection: zero leaks, driver clean.
            assert_eq!(quarantined_buffer_count(), 0);
            assert_eq!(quarantined_descriptor_count(), 0);
            with_io_state(|state| {
                assert_eq!(
                    state.io_backend.pending_operation_count(),
                    0,
                    "slot table must have 0 pending operations after oversized blast"
                );
            });

            // Verify the socket remains completely usable for subsequent normal operations.
            let valid_payload = b"normal datagram following EMSGSIZE blast";
            let valid_buf = Buffer::from_slice(valid_payload);
            let orig_ptr = valid_buf.as_ref().as_ptr();

            let (sent, returned) = sender
                .send_to_rent(valid_buf, receiver_addr)
                .await
                .expect("socket must remain usable for normal send_to_rent");
            assert_eq!(sent, valid_payload.len());
            assert_eq!(returned.as_ref().as_ptr(), orig_ptr);

            let (recv_n, from, out_buf) = receiver
                .recv_from_rent(Buffer::with_capacity(1024))
                .await
                .expect("receiver must cleanly receive valid datagram");
            assert_eq!(recv_n, valid_payload.len());
            assert_eq!(&out_buf[..recv_n], valid_payload);
            assert_eq!(from, sender.local_addr().unwrap());
        });
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 3: UDP Port Unreachable / ICMP Storm
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_udp_icmp_unreachable_storm() {
    run_with_timeout(Duration::from_secs(10), || {
        let runtime = Runtime::new();
        runtime.block_on(async {
            purge_quarantine_for_test();

            // Locate a closed/unbound port on loopback.
            let tmp_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let closed_addr = tmp_sock.local_addr().unwrap();
            drop(tmp_sock); // Socket is dropped, port is now guaranteed closed.

            let attacker =
                AsyncUdpSocket::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let valid_peer =
                AsyncUdpSocket::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let valid_peer_addr = valid_peer.local_addr().unwrap();
            let attacker_addr = attacker.local_addr().unwrap();

            // Blast 100 datagrams to the closed port to trigger ICMP Port Unreachable packets.
            for i in 0..100 {
                let payload = format!("icmp-unreachable-blast-{i}");
                let _ = attacker.send_to(payload.as_bytes(), closed_addr).await;
            }

            // Yield briefly to let the kernel loopback network stack deliver ICMP packets.
            timer::sleep(Duration::from_millis(50)).await;

            // Perform recv_from_rent and send_to_rent with the valid peer.
            // On some platforms, asynchronous ICMP error delivery may surface as
            // ECONNREFUSED or ECONNRESET on subsequent UDP calls.
            // Verify that the socket handles these cleanly without crashing or corrupting
            // the I/O driver slot table.
            let test_msg = b"healthy payload after icmp blast";
            let mut sent_ok = false;
            let mut attempts = 0;

            while !sent_ok && attempts < 5 {
                attempts += 1;
                let cur_buf = Buffer::from_slice(test_msg);
                match attacker.send_to_rent(cur_buf, valid_peer_addr).await {
                    Ok((n, _returned)) => {
                        assert_eq!(n, test_msg.len());
                        sent_ok = true;
                    }
                    Err(e) => {
                        // Allow ECONNREFUSED / ECONNRESET if delivered asynchronously by OS
                        let code = e.raw_os_error();
                        assert!(
                            code == Some(libc::ECONNREFUSED) || code == Some(libc::ECONNRESET),
                            "unexpected send error after ICMP storm: {e:?}"
                        );
                    }
                }
            }
            assert!(
                sent_ok,
                "failed to send datagram to valid peer after ICMP storm"
            );

            // Receive at valid peer
            let r_buf = Buffer::with_capacity(1024);
            let (n, from, out) = valid_peer
                .recv_from_rent(r_buf)
                .await
                .expect("valid peer recv failed");
            assert_eq!(n, test_msg.len());
            assert_eq!(&out[..n], test_msg);
            assert_eq!(from, attacker_addr);

            // Valid peer replies to attacker
            let reply_msg = b"valid peer reply";
            let (sent_n, _) = valid_peer
                .send_to_rent(Buffer::from_slice(reply_msg), attacker_addr)
                .await
                .expect("valid peer reply send failed");
            assert_eq!(sent_n, reply_msg.len());

            // Attacker receives reply
            let mut recv_ok = false;
            let mut recv_attempts = 0;

            while !recv_ok && recv_attempts < 5 {
                recv_attempts += 1;
                let cur_a_buf = Buffer::with_capacity(1024);
                match attacker.recv_from_rent(cur_a_buf).await {
                    Ok((rn, from, rout)) => {
                        assert_eq!(rn, reply_msg.len());
                        assert_eq!(&rout[..rn], reply_msg);
                        assert_eq!(from, valid_peer_addr);
                        recv_ok = true;
                    }
                    Err(e) => {
                        let code = e.raw_os_error();
                        assert!(
                            code == Some(libc::ECONNREFUSED) || code == Some(libc::ECONNRESET),
                            "unexpected recv error after ICMP storm: {e:?}"
                        );
                    }
                }
            }
            assert!(recv_ok, "attacker failed to receive reply after ICMP storm");

            // Post-inspection: slot table not corrupted, zero leaks
            assert_eq!(quarantined_buffer_count(), 0);
            assert_eq!(quarantined_descriptor_count(), 0);
            with_io_state(|state| {
                assert_eq!(
                    state.io_backend.pending_operation_count(),
                    0,
                    "I/O driver pending operations must be zero after ICMP storm"
                );
            });
        });
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 4: QUIC Malformed Packet & Garbage Flood
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_quic_malformed_packet_flood() {
    let _lock = QUIC_TEST_LOCK.lock();
    run_with_timeout(Duration::from_secs(10), || {
        let guard_runtime = quiescent::QuiescenceGuard::start(Some(1));
        let runtime = Arc::clone(guard_runtime.runtime());
        let (cert, key) = certs();

        let app = Runtime::new();
        app.block_on(async {
            let quic_runtime: Arc<dyn quinn::Runtime> =
                Arc::new(MinissQuicRuntime::new(Arc::clone(&runtime)));

            let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind server");
            let server_endpoint = quinn::Endpoint::new(
                Default::default(),
                Some(server_config(&cert, &key)),
                server_socket,
                Arc::clone(&quic_runtime),
            )
            .expect("server endpoint");
            let server_addr = server_endpoint.local_addr().expect("server addr");

            let guard = QuicEndpointGuard::new(
                server_endpoint.clone(),
                Arc::clone(&runtime),
                Duration::from_secs(2),
            );

            // Spawn server accept task on shard 0
            let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
            let (accepted_conn_tx, accepted_conn_rx) = futures::channel::oneshot::channel();

            runtime
                .start_on(0, {
                    let endpoint = guard.endpoint().clone();
                    let limits = Arc::new(QuicLimits {
                        max_connections: 100,
                        use_retry: false,
                    });
                    move || async move {
                        let mut acceptor = QuicAcceptor::new(endpoint, limits);
                        let _ = ready_tx.send(());

                        // Server loop: accept connections and echo one stream
                        if let Some(conn) = acceptor.next_connection().await {
                            let _ = accepted_conn_tx.send(());
                            if let Ok((mut send_stream, mut recv_stream)) = conn.accept_bi().await {
                                if let Ok(data) = recv_stream.read_to_end(1024).await {
                                    let mut buf = Vec::from(b"ECHO:".as_slice());
                                    buf.extend_from_slice(&data);
                                    let _ = send_stream.write_all(&buf).await;
                                    let _ = send_stream.finish();
                                }
                            }
                            // Keep connection alive until client closes it
                            let _ = conn.closed().await;
                        }
                    }
                })
                .expect("spawn server task");

            ready_rx.await.expect("server ready");

            // Attack Phase: Blast 3,000 malformed, garbage, and corrupt QUIC datagrams.
            let attacker_socket =
                std::net::UdpSocket::bind("127.0.0.1:0").expect("attacker socket");

            let mut rng_seed: u64 = 0x12345678_deadbeef;
            let mut next_rand = || {
                rng_seed = rng_seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                rng_seed
            };

            for i in 0..3000 {
                let packet: Vec<u8> = match i % 6 {
                    // Category 1: Pure random garbage with varying sizes (0 to 1400 bytes)
                    0 => {
                        let len = (next_rand() % 1400) as usize;
                        (0..len).map(|_| (next_rand() & 0xFF) as u8).collect()
                    }
                    // Category 2: Truncated Initial headers (1 to 15 bytes)
                    1 => {
                        let len = 1 + (next_rand() % 15) as usize;
                        let mut p = vec![0xC0]; // Long header form, Initial
                        p.extend((1..len).map(|_| (next_rand() & 0xFF) as u8));
                        p
                    }
                    // Category 3: Invalid version numbers (version 0, reserved, garbage)
                    2 => {
                        let mut p = vec![0xC0];
                        let ver: [u8; 4] = match i % 3 {
                            0 => [0x00, 0x00, 0x00, 0x00], // Version negotiation
                            1 => [0x1a, 0x2a, 0x3a, 0x4a], // Reserved version
                            _ => [0xde, 0xad, 0xbe, 0xef], // Nonexistent version
                        };
                        p.extend_from_slice(&ver);
                        p.extend([0x08, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]); // DCID
                        p.extend([0x00]); // SCID len 0
                        p.extend([0x00]); // Token len 0
                        p.extend((0..50).map(|_| (next_rand() & 0xFF) as u8));
                        p
                    }
                    // Category 4: Corrupt CRYPTO frames in an otherwise syntactically valid Initial
                    3 => {
                        let mut p = vec![0xC0, 0x00, 0x00, 0x00, 0x01]; // Long, v1
                        p.extend([0x08, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]); // DCID
                        p.extend([0x08, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x00]); // SCID
                        p.extend([0x00]); // Token length 0
                        p.extend([0x44, 0x00]); // Length varint (1024 bytes)
                                                // CRYPTO frame header with corrupt length exceeding packet
                        p.extend([0x06, 0x00, 0x4F, 0xFF]);
                        // Pad to 1200 bytes (RFC 9000 min Initial size) with corrupt bytes
                        while p.len() < 1200 {
                            p.push((next_rand() & 0xFF) as u8);
                        }
                        p
                    }
                    // Category 5: Short header packets with unassociated DCID
                    4 => {
                        let mut p = vec![0x40]; // 1-RTT short header
                        p.extend([0xAA, 0xBB, 0xCC, 0xDD, 0xEE]); // Random DCID
                        p.extend((0..64).map(|_| (next_rand() & 0xFF) as u8));
                        p
                    }
                    // Category 6: Retry / Handshake packet with corrupted auth tag
                    _ => {
                        let mut p = vec![0xF0, 0x00, 0x00, 0x00, 0x01]; // Retry
                        p.extend([0x04, 0x01, 0x02, 0x03, 0x04]); // DCID
                        p.extend([0x04, 0x05, 0x06, 0x07, 0x08]); // SCID
                        p.extend([0xDE, 0xAD, 0xBE, 0xEF]); // Corrupted Retry Token
                        p
                    }
                };

                let _ = attacker_socket.send_to(&packet, server_addr);
            }

            // Brief yield so the server endpoint event loop processes and discards all datagrams.
            timer::sleep(Duration::from_millis(100)).await;

            // Follow-up Phase: Connect legitimate QUIC client to prove the endpoint remains operational.
            let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("client socket");
            let mut client = quinn::Endpoint::new(
                Default::default(),
                None,
                client_socket,
                Arc::clone(&quic_runtime),
            )
            .expect("client endpoint");
            client.set_default_client_config(client_config(&cert));

            let conn = timeout(
                Duration::from_secs(3),
                client
                    .connect(server_addr, "localhost")
                    .expect("client connect"),
            )
            .await
            .expect("connect timed out")
            .expect("legitimate connection failed after garbage flood");

            // Open bidirectional stream and verify echo
            let (mut send, mut recv) = conn.open_bi().await.expect("open bi stream");
            send.write_all(b"PING").await.expect("write ping");
            send.finish().expect("finish send");

            let reply = recv.read_to_end(1024).await.expect("read echo reply");
            assert_eq!(
                reply, b"ECHO:PING",
                "expected valid echo reply from server, got: {:?}",
                reply
            );

            // Wait for server accept loop to register the connection
            let _ = timeout(Duration::from_secs(2), accepted_conn_rx).await;

            // Clean teardown
            conn.close(0u32.into(), b"done");
            client.close(0u32.into(), b"done");

            let drained = guard.drained().await;
            assert!(drained.is_ok(), "server guard drain failed: {drained:?}");
        });

        guard_runtime.finish_quiescent("quic malformed flood test");
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 5: QUIC Handshake Abort Storm
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_quic_handshake_abort_storm() {
    let _lock = QUIC_TEST_LOCK.lock();
    run_with_timeout(Duration::from_secs(10), || {
        let guard_runtime = quiescent::QuiescenceGuard::start(Some(1));
        let runtime = Arc::clone(guard_runtime.runtime());
        let (cert, key) = certs();

        let app = Runtime::new();
        app.block_on(async {
            let quic_runtime: Arc<dyn quinn::Runtime> =
                Arc::new(MinissQuicRuntime::new(Arc::clone(&runtime)));

            let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind server");
            let server_endpoint = quinn::Endpoint::new(
                Default::default(),
                Some(server_config(&cert, &key)),
                server_socket,
                Arc::clone(&quic_runtime),
            )
            .expect("server endpoint");
            let server_addr = server_endpoint.local_addr().expect("server addr");

            let guard = QuicEndpointGuard::new(
                server_endpoint.clone(),
                Arc::clone(&runtime),
                Duration::from_secs(4),
            );

            // Track acceptor statistics
            let (counters_tx, counters_rx) = futures::channel::oneshot::channel();

            runtime
                .start_on(0, {
                    let endpoint = guard.endpoint().clone();
                    let limits = Arc::new(QuicLimits {
                        max_connections: 100,
                        use_retry: false,
                    });
                    move || async move {
                        let mut acceptor = QuicAcceptor::new(endpoint, limits);
                        // Acceptor runs until endpoint is drained/closed.
                        while acceptor.next_connection().await.is_some() {}
                        acceptor.stats_tick();
                        acceptor.reclaim_closed();
                        let _ = counters_tx.send(acceptor.counters());
                    }
                })
                .expect("spawn acceptor task");

            // Dedicated client endpoint for Method A
            let client_sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("client socket");
            let mut client = quinn::Endpoint::new(
                Default::default(),
                None,
                client_sock,
                Arc::clone(&quic_runtime),
            )
            .expect("client endpoint");
            client.set_default_client_config(client_config(&cert));

            // Attack: Initiate 50 rapid QUIC handshakes and abruptly abort them mid-handshake.
            for i in 0..50 {
                if i % 2 == 0 {
                    // Method A: Quinn client initiates connect and immediately drops or cancels connecting future
                    let connecting = client.connect(server_addr, "localhost").expect("connect");
                    if i % 4 == 0 {
                        drop(connecting);
                    } else {
                        let _ = timeout(Duration::from_micros(100), connecting).await;
                    }
                } else {
                    // Method B: Raw UDP client sends a truncated Initial header/CRYPTO frame then abruptly drops
                    let raw_sock =
                        std::net::UdpSocket::bind("127.0.0.1:0").expect("raw udp socket");

                    let mut initial_pkt = vec![0xC0, 0x00, 0x00, 0x00, 0x01]; // Long, v1
                    initial_pkt.extend([0x08, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57]); // DCID
                    initial_pkt.extend([0x08, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67]); // SCID
                    initial_pkt.extend([0x00]); // Token len 0
                    initial_pkt.extend([0x44, 0x00]); // Length 1024
                                                      // Truncated CRYPTO frame header with partial payload
                    initial_pkt.extend([0x06, 0x00, 0x10]);
                    initial_pkt.extend([0xDE, 0xAD]); // Incomplete payload
                    while initial_pkt.len() < 1200 {
                        initial_pkt.push(0x00);
                    }

                    let _ = raw_sock.send_to(&initial_pkt, server_addr);
                    drop(raw_sock);
                }
            }

            // Clean teardown of client endpoint
            client.close(0u32.into(), b"done");
            let _ = timeout(Duration::from_secs(3), client.wait_idle()).await;

            // Yield briefly to allow the server endpoint to observe the aborted handshakes.
            timer::sleep(Duration::from_millis(300)).await;

            // Drain the server endpoint.
            let drained = guard.drained().await;
            assert!(drained.is_ok(), "guard drain failed: {drained:?}");

            // Verify acceptor counters: active slots must have returned to 0.
            let counters = timeout(Duration::from_secs(2), counters_rx)
                .await
                .expect("counters delivery timed out")
                .expect("counters delivered");
            assert_eq!(
                counters.active, 0,
                "active connection count must be 0 after abort storm, got: {}",
                counters.active
            );
        });

        // Verifies:
        // 1. Clean worker teardown.
        // 2. task_arena_len == 0 on all cores (zero TaskArena task leaks).
        // 3. pending_operations == 0.
        // 4. resources.is_balanced_and_empty() (zero descriptor or buffer leaks).
        // 5. No open fd growth beyond baseline.
        guard_runtime.finish_quiescent("quic handshake abort storm");
    });
}
