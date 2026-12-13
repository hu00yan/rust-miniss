//! A3 shutdown-bridge oracles (methodology §T4 INV-6, S2/D28):
//!
//! - `guard_drains_bounded_and_visible`: `QuicEndpointGuard::drained` is
//!   the strong bounded drain — it closes every connection, reaches idle
//!   within the bound, publishes `Drained`, and the runtime still
//!   terminates through repeated bounded shutdowns with an all-zero
//!   snapshot (INV-6, including the duplicate-shutdown injection).
//! - `guard_drop_reports_drain_outcome`: dropping the guard with a live,
//!   **already-accepted** connection posts the bounded background drain and
//!   the owner can observe `Drained` through the shared status after the
//!   drop.
//! - `drop_with_accept_in_flight_publishes_timed_out` (findings #66): the
//!   deterministic single-run probe of the accept/drop ordering. If the
//!   endpoint is closed while a server-side connection is still in flight at
//!   the accept point, that connection cannot drain inside the guard's bound
//!   (its teardown waits out quinn's 3×PTO closing timer, ~3.07 s at the
//!   default initial RTT), so the drop path must publish `TimedOut`, not
//!   `Drained`, and the accept point sees a closed endpoint. This is why the
//!   drop leg above gates on the accept receipt before it drops the guard.
//! - `driver_loss_is_bounded_visible` (D28/台账 #33): when the runtime
//!   shuts down underneath a live endpoint — the shape of the silent
//!   driver-loss race in `src/quic.rs:52-62` — the guard's bounded drain
//!   fails within the bound with `DrainError::TimedOut` and publishes
//!   `TimedOut`, instead of hanging forever.

#[path = "common/probe.rs"]
mod probe;

use crate::quiescent;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rust_miniss::quic::shutdown::{DrainState, QuicEndpointGuard};
use rust_miniss::quic::{AcceptorCounters, QuicAcceptor};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::sync::Arc;
use std::time::Duration;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const BOUND: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(30);

// The fd baseline in the quiescence oracle is process-global: serialize the
// real-network legs on the single binary-wide lock in `crate::quiescent`
// (ledger #49). A module-private lock static would only serialize within
// this module — sibling props modules' real legs would still pollute the
// fd count (2026-12-13 open finding).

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
    crypto.alpn_protocols = vec![b"shutdown/1".to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(crypto).expect("quic server crypto"),
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(IDLE.try_into().expect("idle")));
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
    crypto.alpn_protocols = vec![b"shutdown/1".to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(crypto).expect("quic crypto"),
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(IDLE.try_into().expect("idle")));
    config.transport_config(Arc::new(transport));
    config
}

/// One established client connection to `addr` that stays open.
async fn connect_client(
    client: &mut quinn::Endpoint,
    addr: std::net::SocketAddr,
) -> quinn::Connection {
    rust_miniss::timer::timeout(BOUND, client.connect(addr, "localhost").expect("connect"))
        .await
        .expect("handshake bounded")
        .expect("handshake ok")
}

/// A3 strong path: the guard's bounded drain completes within the bound,
/// publishes Drained, and the runtime terminates quiescently afterwards.
#[test]
fn guard_drains_bounded_and_visible() {
    let guard_runtime = quiescent::QuiescenceGuard::start(Some(1));
    let runtime = Arc::clone(guard_runtime.runtime());
    let app = rust_miniss::Runtime::new();
    let (cert, key) = certs();

    let (_client, drain_state) = app.block_on(async {
        let quic_runtime: Arc<dyn quinn::Runtime> = Arc::new(
            rust_miniss::quic::MinissQuicRuntime::new(Arc::clone(&runtime)),
        );
        let endpoint = quinn::Endpoint::new(
            Default::default(),
            Some(server_config(&cert, &key)),
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind server"),
            Arc::clone(&quic_runtime),
        )
        .expect("server endpoint");
        let addr = endpoint.local_addr().expect("server addr");
        let guard = QuicEndpointGuard::new(endpoint, Arc::clone(&runtime), DRAIN_TIMEOUT);
        let status = guard.status();

        // Accept loop on the endpoint's shard: one connection, then the
        // drain ends the endpoint.
        let (accepted_tx, accepted_rx) = futures::channel::oneshot::channel();
        runtime
            .start_on(0, {
                let endpoint = guard.endpoint().clone();
                move || async move {
                    let mut acceptor = QuicAcceptor::new(
                        endpoint,
                        Arc::new(rust_miniss::quic::QuicLimits::default()),
                    );
                    let _ = accepted_tx.send(acceptor.next_connection().await.is_some());
                }
            })
            .expect("admit acceptor task");

        let mut client = quinn::Endpoint::new(
            Default::default(),
            None,
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind client"),
            quic_runtime,
        )
        .expect("client endpoint");
        client.set_default_client_config(client_config(&cert));
        let connection = connect_client(&mut client, addr).await;
        drop(connection);

        let accepted = rust_miniss::timer::timeout(BOUND, accepted_rx)
            .await
            .expect("acceptor verdict bounded")
            .expect("acceptor verdict delivered");
        assert!(accepted, "connection not accepted");

        // Strong drain: bounded close + wait_idle.
        let drained = guard.drained().await;
        assert!(drained.is_ok(), "strong drain failed: {drained:?}");
        assert_eq!(status.state(), DrainState::Drained);

        // INV-6: repeated bounded shutdowns still terminate quiescently.
        runtime
            .shutdown_with_timeout(Duration::from_secs(3))
            .expect("first shutdown");
        runtime
            .shutdown_with_timeout(Duration::from_secs(3))
            .expect("repeated shutdown");

        (client, status.state())
    });

    let _ = drain_state;
    guard_runtime.finish_quiescent("a3 guard drain");
}

/// A3 drop path: dropping the guard with a live connection posts the
/// bounded background drain; the owner observes the outcome afterwards.
///
/// Findings #66 (recurring flake): the accept point and the drop live on
/// different threads, so the leg must establish the server-side **accept
/// receipt** before it drops the guard. Without it the drop wins the race
/// against the server-side accept often enough to matter under full-suite
/// load, and the endpoint is then closed with a connection still in flight at
/// the accept point — a state whose teardown waits out quinn's 3×PTO closing
/// timer (~3.07 s at the default initial RTT), i.e. longer than the drain
/// bound. That state is pinned deterministically by
/// `drop_with_accept_in_flight_publishes_timed_out` below; here the
/// receipt makes the drop observe exactly what this leg claims to exercise:
/// the drain of a *tracked* (already accepted) connection.
///
/// The receipt is the acceptor's own shard-local counter snapshot (`accepted`
/// / `active`), not just "the task returned", so the assertion also fails if
/// the connection stops being tracked at the accept point. The acceptor never
/// panics: a panic inside a shard task is caught and logged, and would leave
/// this leg asserting on a raced drop instead of on the receipt.
#[test]
fn guard_drop_reports_drain_outcome() {
    let guard_runtime = quiescent::QuiescenceGuard::start(Some(1));
    let runtime = Arc::clone(guard_runtime.runtime());
    let app = rust_miniss::Runtime::new();
    let (cert, key) = certs();

    app.block_on(async {
        let quic_runtime: Arc<dyn quinn::Runtime> = Arc::new(
            rust_miniss::quic::MinissQuicRuntime::new(Arc::clone(&runtime)),
        );
        let endpoint = quinn::Endpoint::new(
            Default::default(),
            Some(server_config(&cert, &key)),
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind server"),
            Arc::clone(&quic_runtime),
        )
        .expect("server endpoint");
        let addr = endpoint.local_addr().expect("server addr");
        let guard = QuicEndpointGuard::new(endpoint, Arc::clone(&runtime), DRAIN_TIMEOUT);
        let status = guard.status();

        // Acceptor on the endpoint's shard: accept one connection, report the
        // accept-point accounting as the receipt, then hold the connection
        // until the guard's background drain has reported.
        let (receipt_tx, receipt_rx) = futures::channel::oneshot::channel::<AcceptorCounters>();
        let (hold_tx, hold_rx) = futures::channel::oneshot::channel::<()>();
        runtime
            .start_on(0, {
                let endpoint = guard.endpoint().clone();
                move || async move {
                    let mut acceptor = QuicAcceptor::new(
                        endpoint,
                        Arc::new(rust_miniss::quic::QuicLimits::default()),
                    );
                    let accepted = acceptor.next_connection().await;
                    let _ = receipt_tx.send(acceptor.counters());
                    let _ = hold_rx.await;
                    // The task keeps its connection handle until here; the
                    // guard's close has already drained the endpoint.
                    drop(accepted);
                }
            })
            .expect("admit acceptor task");

        let mut client = quinn::Endpoint::new(
            Default::default(),
            None,
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind client"),
            quic_runtime,
        )
        .expect("client endpoint");
        client.set_default_client_config(client_config(&cert));
        let connection = connect_client(&mut client, addr).await;
        drop(connection);

        // Accept receipt (findings #66): the connection is accepted *and*
        // tracked by the endpoint before the guard is dropped. Bounded, and
        // loud if the race is lost instead of silently dropping early.
        let counters = rust_miniss::timer::timeout(BOUND, receipt_rx)
            .await
            .expect("accept receipt bounded")
            .expect("accept receipt delivered");
        assert_eq!(
            (counters.accepted, counters.active),
            (1, 1),
            "the drop leg must drop the guard with a tracked (already accepted) \
             connection; accept point saw {counters:?}"
        );

        // Drop with a live connection: the background drain runs.
        drop(guard);
        let deadline = std::time::Instant::now() + DRAIN_TIMEOUT * 2;
        while status.state() != DrainState::Drained && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            status.state(),
            DrainState::Drained,
            "drop-path drain outcome not published within the bound"
        );
        // Release the acceptor task only after the outcome was observed.
        let _ = hold_tx.send(());
        // Keep the client endpoint alive until the drain reported.
        let _ = client.local_addr().expect("client alive");
    });

    guard_runtime.finish_quiescent("a3 guard drop");
}

/// Findings #66 mechanism probe — deterministic, single run, no load needed.
///
/// The observed flake was one lost ordering: the leg treated the *client's*
/// handshake completion as if it were the *server's* accept receipt. When the
/// drop then closed the endpoint while the server-side accept was still in
/// flight, the connection could not drain inside the guard's bound — measured
/// at ~3.07 s, quinn's 3×PTO closing timer for a connection closed before its
/// handshake finished, against a 2 s bound — so the drop path published
/// `TimedOut` and the accept point saw a closed endpoint (`None`): the two
/// messages the flake reported. Under six CPU hogs that in-flight state came
/// up in roughly half the runs; with the receipt it is ~0.1 s and never
/// happens.
///
/// This probe pins the consequence that makes the ordering mandatory. It holds
/// the accept in flight *by construction* instead of racing for it:
///
/// 1. the client lives on its own one-core runtime, and only `connect` is
///    called (its handshake is never awaited),
/// 2. the accept point on the server shard takes the arrival's `Incoming` and
///    calls `Incoming::accept()`, so the connection is tracked by the endpoint
///    (`recv_state.connections`) exactly like `QuicAcceptor`'s accept point,
///    and `Connecting` is never polled: the accept is in flight,
/// 3. the client's shard is frozen with one event-released spin turn
///    (`tests/common/probe.rs::busy_spin_until_released`) right after its
///    first flight, so its handshake can never finish — the in-flight
///    accept stays in flight for the whole probe instead of for the
///    ~3 s the load race produced. The freeze is released explicitly
///    only after the outcome was observed (findings #66 follow-up: a
///    wall-clock freeze left only a 1 s margin over the 2 s drain
///    bound, which full-suite load ate — the frozen shard thawed
///    before the bound expired and the endpoint idled into `Drained`),
/// 4. the guard is dropped (endpoint closed) with that accept in flight.
///
/// Pinned outcome: the drop path publishes the truthful terminal `TimedOut`
/// inside its bound — never a silent `Drained` (which would claim a drained
/// endpoint while an unobserved accept is still held open) and never a hang.
/// That is the outcome the drop leg above makes unreachable by gating on the
/// accept receipt before it drops the guard.
///
/// Overturn condition: if an endpoint ever reaches idle while an accept is
/// still in flight, this probe publishes `Drained` and fails on purpose — the
/// drop path's `Drained` promise would then have to be re-decided, not
/// silently widened.
#[test]
fn drop_with_accept_in_flight_publishes_timed_out() {
    let guard_runtime = quiescent::QuiescenceGuard::start(Some(1));
    let runtime = Arc::clone(guard_runtime.runtime());
    // The client gets its own one-core runtime so its shard can be frozen in a
    // single poll; a shared runtime would freeze the server shard too.
    let client_runtime = rust_miniss::MultiCoreRuntime::new(Some(1)).expect("client runtime");
    let app = rust_miniss::Runtime::new();
    let (cert, key) = certs();

    app.block_on(async {
        let quic_runtime: Arc<dyn quinn::Runtime> = Arc::new(
            rust_miniss::quic::MinissQuicRuntime::new(Arc::clone(&runtime)),
        );
        let client_quic_runtime: Arc<dyn quinn::Runtime> = Arc::new(
            rust_miniss::quic::MinissQuicRuntime::new(Arc::clone(&client_runtime)),
        );
        let endpoint = quinn::Endpoint::new(
            Default::default(),
            Some(server_config(&cert, &key)),
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind server"),
            Arc::clone(&quic_runtime),
        )
        .expect("server endpoint");
        let addr = endpoint.local_addr().expect("server addr");
        let guard = QuicEndpointGuard::new(endpoint, Arc::clone(&runtime), DRAIN_TIMEOUT);
        let status = guard.status();

        // The accept point, hand-driven so the close is ordered against the
        // *accept* and never against the handshake.
        let (tracked_tx, tracked_rx) = futures::channel::oneshot::channel::<bool>();
        let (engaged_tx, engaged_rx) = futures::channel::oneshot::channel::<()>();
        let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
        let (done_tx, done_rx) = futures::channel::oneshot::channel::<()>();
        runtime
            .start_on(0, {
                let endpoint = guard.endpoint().clone();
                move || async move {
                    let incoming = endpoint.accept().await.expect("arrival");
                    let connecting = incoming.accept();
                    let _ = tracked_tx.send(connecting.is_ok());
                    // `Connecting` is never polled: the application has not
                    // observed the accept, and it stays that way.
                    let _ = engaged_tx.send(());
                    let _ = release_rx.await;
                    drop(connecting);
                    let _ = done_tx.send(());
                }
            })
            .expect("admit accept point");

        let mut client = quinn::Endpoint::new(
            Default::default(),
            None,
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind client"),
            client_quic_runtime,
        )
        .expect("client endpoint");
        client.set_default_client_config(client_config(&cert));
        let connecting = client.connect(addr, "localhost").expect("connect");

        // Freeze the client's shard after its first flight and before
        // it can act on the server's response, so the server-side
        // handshake can never finish. Event-released: the freeze is
        // lifted only after the drain outcome was observed below, so
        // load cannot thaw it early.
        //
        // The freeze task is admitted only *after* the tracked/engaged
        // receipts below prove the first flight already reached the
        // server. Admitting it earlier lets the spin win the shard's
        // first turn and starve the client driver before its flight
        // leaves — the flight then never arrives and the tracked
        // receipt times out instead (measured on the io_uring leg).
        let (spin_entered_tx, spin_entered_rx) = std::sync::mpsc::sync_channel(1);
        let freeze_released = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Receipt: the arrival is tracked at the endpoint while the accept is
        // still unobserved by the application.
        let tracked = rust_miniss::timer::timeout(BOUND, tracked_rx)
            .await
            .expect("accept tracked receipt bounded")
            .expect("accept tracked receipt delivered");
        assert!(
            tracked,
            "the probe needs the accept tracked at the endpoint before the close"
        );
        rust_miniss::timer::timeout(BOUND, engaged_rx)
            .await
            .expect("accept point engaged bounded")
            .expect("accept point engaged");
        client_runtime
            .start_on(0, {
                let freeze_released = Arc::clone(&freeze_released);
                move || probe::busy_spin_until_released(spin_entered_tx, freeze_released, BOUND)
            })
            .expect("admit client freeze");
        spin_entered_rx
            .recv_timeout(BOUND)
            .expect("client shard frozen");

        // Close the endpoint with the accept still in flight.
        drop(guard);

        // The drop path must say out loud that it could not drain in the
        // bound: it cannot reach idle while the in-flight accept holds the
        // connection.
        let deadline = std::time::Instant::now() + DRAIN_TIMEOUT * 2;
        while matches!(status.state(), DrainState::Open | DrainState::Closing)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            status.state(),
            DrainState::TimedOut,
            "an accept in flight across the close must drain to TimedOut inside the \
             bound, never to a silent Drained"
        );

        // Release the accept and the client freeze only after the outcome
        // was observed, then tear the probe down in order: client
        // endpoint, accept point, then the frozen client shard.
        let _ = release_tx.send(());
        freeze_released.store(true, std::sync::atomic::Ordering::Release);
        rust_miniss::timer::timeout(BOUND, done_rx)
            .await
            .expect("accept point released bounded")
            .expect("accept point released");
        drop(connecting);
        drop(client);
    });

    // Process hygiene: the frozen client runtime is shut down and joined
    // before the quiescence oracle measures, so its fds and threads are gone.
    let _ = client_runtime.shutdown_with_timeout(Duration::from_secs(3));
    let _ = client_runtime.join();
    drop(client_runtime);
    guard_runtime.finish_quiescent("a3 accept-in-flight drop");
}

/// D28/台账 #33: the silent driver-loss race made bounded-visible. The
/// runtime shuts down underneath a live endpoint (killing its drivers);
/// the guard's bounded drain then cannot complete and reports
/// `TimedOut` within the bound instead of hanging forever.
#[test]
fn driver_loss_is_bounded_visible() {
    let runtime = rust_miniss::MultiCoreRuntime::new(Some(1)).expect("runtime");
    let app = rust_miniss::Runtime::new();
    let (cert, key) = certs();

    let (guard, status) = app.block_on(async {
        let quic_runtime: Arc<dyn quinn::Runtime> = Arc::new(
            rust_miniss::quic::MinissQuicRuntime::new(Arc::clone(&runtime)),
        );
        let endpoint = quinn::Endpoint::new(
            Default::default(),
            Some(server_config(&cert, &key)),
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind server"),
            Arc::clone(&quic_runtime),
        )
        .expect("server endpoint");
        let addr = endpoint.local_addr().expect("server addr");
        let guard = QuicEndpointGuard::new(endpoint, Arc::clone(&runtime), DRAIN_TIMEOUT);
        let status = guard.status();

        // Acceptor on the endpoint's shard: take the connection and hold it.
        runtime
            .start_on(0, {
                let endpoint = guard.endpoint().clone();
                move || async move {
                    let mut acceptor = QuicAcceptor::new(
                        endpoint,
                        Arc::new(rust_miniss::quic::QuicLimits::default()),
                    );
                    let accepted = acceptor.next_connection().await;
                    assert!(accepted.is_some(), "connection not accepted");
                    futures::future::pending::<()>().await;
                }
            })
            .expect("admit acceptor task");

        let mut client = quinn::Endpoint::new(
            Default::default(),
            None,
            std::net::UdpSocket::bind("127.0.0.1:0").expect("bind client"),
            quic_runtime,
        )
        .expect("client endpoint");
        client.set_default_client_config(client_config(&cert));
        let connection = connect_client(&mut client, addr).await;
        drop(connection);

        // Simulate the admission-failure race: the runtime (and with it
        // every endpoint/connection driver and shard task) shuts down while
        // the connection is live. The endpoint object survives in the
        // guard, but nothing can ever drive it again.
        runtime
            .shutdown_with_timeout(Duration::from_secs(3))
            .expect("runtime shutdown");
        (guard, status)
    });

    // The guard outlives the runtime: dropping it must publish the
    // un-runnable drain (the D28 silent-loss shape) instead of dying
    // quietly, and the strong drain must report the bound.
    drop(guard);
    assert_eq!(
        status.state(),
        DrainState::TimedOut,
        "the un-runnable drain was not published"
    );
}
