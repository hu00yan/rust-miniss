//! Chaos harness, gRPC layer: hostile peers against `MinissGrpcServer`
//! (`src/grpc.rs`) — unary plus all three streaming flavors, the
//! `ShardConcurrencyLimitLayer`, and the server drain/lifecycle surface.
//!
//! Run with `just chaos` (Tier 3, serial). Without `MINISS_CHAOS=1` every test
//! prints why and returns, so `just test-regular` stays silent and fast.
//!
//! | Test | Hostile behaviour | Oracle |
//! | --- | --- | --- |
//! | `grpc_unary_rst_aborts_mid_handler_keep_server_live` | 32 unary RPCs reset while the handler is running | server still echoes; ledger + fd quiescent |
//! | `grpc_all_streaming_flavors_aborted_mid_stream` | one aborted stream per flavor (unary/server/client/bidi) | server survives each; healthy echo after |
//! | `grpc_malformed_frames_terminate_without_hanging` | lying length prefix, compressed frame without encoding, empty unary body, missing content-type, DATA before HEADERS | every attack terminates bounded; server alive |
//! | `grpc_concurrency_limit_bounds_and_recovers` | 40 unary RPCs from 4 connections against `limit=4` | all complete; observed peak ≤ 4; limit returns to 0 in-flight |
//! | `grpc_reset_while_permit_held_releases_the_permit` | RST_STREAM while the handler holds the only permit | the next RPC is served (a leaked permit would starve it forever) |
//! | `grpc_shutdown_storm_with_handlers_in_flight` | drain with 8 handlers mid-flight and a 300 ms drain window | drain bounded, clients see teardown, ledger zero |
//! | `grpc_handle_drop_racing_shutdown_is_idempotent` | handle dropped + shutdown from two threads while the runtime stops | no panic, bounded, ledger zero |
//! | `grpc_foreign_thread_permit_drop_witness` | permit-holding service handle dropped on a foreign thread | witness pin for the registered S6/MUST #9 defect, with the observable evidence |
//! | `grpc_client_errors_are_typed_and_bounded` | connect to a closed port / a peer that answers garbage | typed `MinissGrpcClientError` within a bound (UX evidence) |
//! | `grpc_unary_perf_smoke_makes_progress` | 200 unary RPCs on one connection | catastrophe floor only (±40% instrument) |

#[path = "common/chaos.rs"]
mod chaos;
#[path = "common/quiescent.rs"]
mod quiescent;

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chaos::h2::{
    data, frame, grpc_call, grpc_headers, grpc_message, headers, hpack_literal, rst_stream,
    window_update, H2Wire,
};
use chaos::{
    assert_progress_floor, chaos_enabled, loopback_any, ChaosGrpcServer, InstrumentedEcho,
    PerfSmoke, BOUND, SHUTDOWN_BOUND,
};
use quiescent::QuiescenceGuard;

use rust_miniss::grpc::{DefaultEcho, MinissGrpcClientError, MinissGrpcTransport};
use rust_miniss::MultiCoreRuntime;

/// Bound for one healthy RPC.
const RPC_BOUND: Duration = Duration::from_secs(10);

/// Assert the response DATA carries `message` and the stream ended.
fn assert_echo(data: &[u8], finished: bool, message: &str, context: &str) {
    assert!(finished, "{context}: response stream did not end");
    assert!(
        chaos::h2::contains(data, message.as_bytes()),
        "{context}: response DATA does not carry {message:?} ({} bytes)",
        data.len()
    );
}

/// One healthy unary RPC over a fresh connection.
fn healthy_unary(addr: SocketAddr, message: &str, context: &str) {
    let (data, finished) = grpc_call(addr, "/echo.Echo/Echo", message, RPC_BOUND)
        .unwrap_or_else(|error| panic!("{context}: RPC failed: {error}"));
    assert_echo(&data, finished, message, context);
}

fn authority(addr: SocketAddr) -> String {
    addr.to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Unary aborts mid-handler
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn grpc_unary_rst_aborts_mid_handler_keep_server_live() {
    if !chaos_enabled("grpc_unary_rst_aborts_mid_handler_keep_server_live") {
        return;
    }
    // 50 ms in-handler delay so the RST lands while the handler is running,
    // not after it already answered.
    let service = InstrumentedEcho::new(Duration::from_millis(50));
    let server = ChaosGrpcServer::start(1, Duration::from_millis(500), None, service.clone());
    let addr = server.addr();
    let authority = authority(addr);

    for _ in 0..32 {
        let mut wire = H2Wire::connect_rst(addr, RPC_BOUND).expect("attacker connect");
        wire.handshake().expect("preface");
        wire.write_all(&headers(
            1,
            &grpc_headers("/echo.Echo/Echo", &authority),
            false,
        ))
        .expect("headers");
        wire.write_all(&data(
            1,
            &grpc_message(&chaos::h2::echo_proto("abandoned-unary")),
            true,
        ))
        .expect("body");
        // The handler may or may not have started; either way the stream is
        // reset while the server owns state for it.
        wire.write_all(&rst_stream(1, chaos::h2::CANCEL))
            .expect("rst");
        wire.abort();
    }

    // Wait (bounded) until the aborted handlers have been dropped: a leaked
    // handler would leave `inflight` above zero and is the S6/#50 shape.
    let deadline = Instant::now() + RPC_BOUND;
    while service.inflight() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        service.inflight(),
        0,
        "aborted unary handlers are still in flight after {RPC_BOUND:?} — \
         the per-request future was not dropped"
    );

    healthy_unary(addr, "after-unary-storm", "after unary RST storm");
    server.finish_quiescent("grpc unary rst storm");
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. All four RPC flavors aborted mid-stream
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn grpc_all_streaming_flavors_aborted_mid_stream() {
    if !chaos_enabled("grpc_all_streaming_flavors_aborted_mid_stream") {
        return;
    }
    let server = ChaosGrpcServer::start(1, Duration::from_millis(500), None, DefaultEcho);
    let addr = server.addr();
    let authority = authority(addr);

    // Unary: body sent, then reset before reading the answer.
    // Server-streaming: reset after the first response frame (mid-stream).
    // Client-streaming: reset while the server still awaits more messages.
    // Bidi: reset after one exchanged message.
    let flavors = [
        "/echo.Echo/Echo",
        "/echo.Echo/EchoExpand",
        "/echo.Echo/EchoCollect",
        "/echo.Echo/EchoChat",
    ];
    for path in flavors {
        for _ in 0..4 {
            let mut wire = H2Wire::connect_rst(addr, RPC_BOUND).expect("attacker connect");
            wire.handshake().expect("preface");
            wire.write_all(&headers(1, &grpc_headers(path, &authority), false))
                .expect("headers");
            wire.write_all(&data(
                1,
                &grpc_message(&chaos::h2::echo_proto("aborted-mid-stream")),
                false,
            ))
            .expect("partial body");
            // Mid-stream: at least one server frame for the streaming flavors,
            // then reset. Bounded, so a silent server fails this scenario
            // through the assertion below instead of hanging.
            let _ = wire.next_frame(Duration::from_millis(250));
            wire.write_all(&rst_stream(1, chaos::h2::CANCEL))
                .expect("rst");
            // Some flavors need a trailing END_STREAM to look half-closed.
            let _ = wire.write_all(&data(1, b"", true));
            wire.abort();
        }
        healthy_unary(addr, "after-flavor-aborts", path);
    }

    server.finish_quiescent("grpc streaming aborts");
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Malformed gRPC/h2 traffic
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn grpc_malformed_frames_terminate_without_hanging() {
    if !chaos_enabled("grpc_malformed_frames_terminate_without_hanging") {
        return;
    }
    let server = ChaosGrpcServer::start(1, Duration::from_millis(500), None, DefaultEcho);
    let addr = server.addr();
    let authority = authority(addr);

    // (a) A gRPC frame whose declared message length is ~2 GiB, with four real
    //     bytes behind it. The server must bound its read, not preallocate.
    let mut lying = H2Wire::connect_rst(addr, RPC_BOUND).expect("connect");
    lying.handshake().expect("preface");
    lying
        .write_all(&headers(
            1,
            &grpc_headers("/echo.Echo/Echo", &authority),
            false,
        ))
        .expect("headers");
    lying
        .write_all(&data(1, &[0x00, 0x7f, 0xff, 0xff, 0xff, b'x'], true))
        .expect("lying length");
    lying.abort();

    // (b) Compressed flag set with no `grpc-encoding` header.
    let mut compressed = H2Wire::connect_rst(addr, RPC_BOUND).expect("connect");
    compressed.handshake().expect("preface");
    compressed
        .write_all(&headers(
            1,
            &grpc_headers("/echo.Echo/Echo", &authority),
            false,
        ))
        .expect("headers");
    let mut body = vec![0x01];
    body.extend_from_slice(&(chaos::h2::echo_proto("x").len() as u32).to_be_bytes());
    body.extend_from_slice(&chaos::h2::echo_proto("x"));
    compressed
        .write_all(&data(1, &body, true))
        .expect("compressed");
    compressed.abort();

    // (c) Unary call with END_STREAM and no message at all.
    let mut empty = H2Wire::connect(addr, RPC_BOUND).expect("connect");
    empty.handshake().expect("preface");
    empty
        .write_all(&headers(
            1,
            &grpc_headers("/echo.Echo/Echo", &authority),
            true,
        ))
        .expect("headers+end_stream");
    let (_, finished) = empty
        .read_stream_data(1, Duration::from_secs(2))
        .expect("empty unary read");
    assert!(
        finished,
        "an empty unary body must still terminate the stream"
    );
    drop(empty);

    // (d) Headers without `content-type: application/grpc`.
    let mut wrong_type = H2Wire::connect_rst(addr, RPC_BOUND).expect("connect");
    wrong_type.handshake().expect("preface");
    let block = hpack_literal(&[
        (":method", "POST"),
        (":scheme", "http"),
        (":path", "/echo.Echo/Echo"),
        (":authority", &authority),
        ("content-type", "application/json"),
    ]);
    wrong_type
        .write_all(&headers(1, &block, false))
        .expect("headers");
    wrong_type
        .write_all(&data(1, b"{\"message\":\"json\"}", true))
        .expect("json body");
    wrong_type.abort();

    // (e) DATA before HEADERS (protocol error), unknown method, zero window.
    let mut disorder = H2Wire::connect_rst(addr, RPC_BOUND).expect("connect");
    disorder.handshake().expect("preface");
    disorder
        .write_all(&data(1, b"before-headers", false))
        .expect("data first");
    disorder
        .write_all(&headers(
            3,
            &grpc_headers("/echo.Echo/NoSuchMethod", &authority),
            true,
        ))
        .expect("unknown method");
    disorder
        .write_all(&window_update(3, 0))
        .expect("zero window");
    disorder
        .write_all(&frame(0x1f, 0, 2, b"unknown type"))
        .expect("junk type");
    disorder.abort();

    healthy_unary(addr, "after-malformed", "after malformed gRPC traffic");
    server.finish_quiescent("grpc malformed traffic");
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Concurrency limit: bounds the flood and recovers
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn grpc_concurrency_limit_bounds_and_recovers() {
    if !chaos_enabled("grpc_concurrency_limit_bounds_and_recovers") {
        return;
    }
    const LIMIT: usize = 4;
    const CONNECTIONS: usize = 4;
    const PER_CONNECTION: usize = 10;
    let service = InstrumentedEcho::new(Duration::from_millis(20));
    let server =
        ChaosGrpcServer::start(1, Duration::from_millis(500), Some(LIMIT), service.clone());
    let addr = server.addr();

    // Four hostile clients, each pipelining 10 RPCs on its own connection.
    // With `limit = 4` on one shard, at most four handlers may run at once and
    // every RPC must still be answered (backpressure, not drop).
    let mut clients = Vec::new();
    for client in 0..CONNECTIONS {
        clients.push(std::thread::spawn(move || {
            let mut wire = H2Wire::connect(addr, RPC_BOUND).expect("client connect");
            wire.handshake().expect("preface");
            let authority = addr.to_string();
            for request in 0..PER_CONNECTION {
                let stream_id = 1 + 2 * request as u32;
                wire.write_all(&headers(
                    stream_id,
                    &grpc_headers("/echo.Echo/Echo", &authority),
                    false,
                ))
                .expect("headers");
                wire.write_all(&data(
                    stream_id,
                    &grpc_message(&chaos::h2::echo_proto(&format!("c{client}-r{request}"))),
                    true,
                ))
                .expect("body");
                let (body, finished) = wire
                    .read_stream_data(stream_id, RPC_BOUND)
                    .unwrap_or_else(|error| panic!("client {client} request {request}: {error}"));
                assert!(finished, "client {client} request {request}: no END_STREAM");
                assert!(
                    chaos::h2::contains(&body, format!("c{client}-r{request}").as_bytes()),
                    "client {client} request {request}: wrong echo"
                );
            }
        }));
    }
    for (index, client) in clients.into_iter().enumerate() {
        client
            .join()
            .unwrap_or_else(|_| panic!("client {index} panicked"));
    }

    assert_eq!(
        service.completed(),
        CONNECTIONS * PER_CONNECTION,
        "every RPC must be answered exactly once"
    );
    assert!(
        service.peak() <= LIMIT,
        "observed {} concurrent handlers with a per-shard limit of {LIMIT} — the limiter did not \
         bound the flood",
        service.peak()
    );
    assert_eq!(
        service.inflight(),
        0,
        "the limiter did not recover: handlers still in flight after every RPC completed"
    );

    server.finish_quiescent("grpc concurrency flood");
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. Stream reset while the only permit is held
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn grpc_reset_while_permit_held_releases_the_permit() {
    if !chaos_enabled("grpc_reset_while_permit_held_releases_the_permit") {
        return;
    }
    // limit = 1 and a long handler: if the reset path fails to release the
    // shard permit, the *next* RPC can never be admitted and this test fails
    // (bounded) instead of hanging.
    let service = InstrumentedEcho::new(Duration::from_millis(300));
    let server = ChaosGrpcServer::start(1, Duration::from_millis(500), Some(1), service.clone());
    let addr = server.addr();
    let authority = authority(addr);

    let mut victim = H2Wire::connect_rst(addr, RPC_BOUND).expect("victim connect");
    victim.handshake().expect("preface");
    victim
        .write_all(&headers(
            1,
            &grpc_headers("/echo.Echo/Echo", &authority),
            false,
        ))
        .expect("headers");
    victim
        .write_all(&data(
            1,
            &grpc_message(&chaos::h2::echo_proto("permit-holder")),
            true,
        ))
        .expect("body");

    // Deterministic: wait until the handler owns the single permit.
    let deadline = Instant::now() + RPC_BOUND;
    while service.entered() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        service.entered() > 0,
        "the victim RPC never reached the handler"
    );

    victim
        .write_all(&rst_stream(1, chaos::h2::CANCEL))
        .expect("rst");
    victim.abort();

    // The handler future must be dropped on the shard, which releases the
    // permit. The follow-up RPC is the observable: with a leaked permit it
    // would block behind limit = 1 forever.
    let started = Instant::now();
    healthy_unary(addr, "after-permit-reset", "RPC after permit-holding reset");
    let elapsed = started.elapsed();
    assert!(
        elapsed < RPC_BOUND,
        "the follow-up RPC took {elapsed:?}: the aborted request's concurrency permit was not \
         released"
    );
    assert_eq!(
        service.inflight(),
        0,
        "handlers still in flight after the reset storm"
    );

    server.finish_quiescent("grpc permit release");
}

// ─────────────────────────────────────────────────────────────────────────────
// 6. Shutdown storm with handlers in flight
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn grpc_shutdown_storm_with_handlers_in_flight() {
    if !chaos_enabled("grpc_shutdown_storm_with_handlers_in_flight") {
        return;
    }
    // Drain window (300 ms) is shorter than the handler delay (2 s): the
    // connection drain must expire, close the connection and let the server
    // stop — it may not wait for the handler.
    let service = InstrumentedEcho::new(Duration::from_secs(2));
    let drain = Duration::from_millis(300);
    let server = ChaosGrpcServer::start(1, drain, None, service.clone());
    let addr = server.addr();
    let authority = authority(addr);

    let mut clients = Vec::new();
    for _ in 0..8 {
        let authority = authority.clone();
        clients.push(std::thread::spawn(move || {
            let mut wire = H2Wire::connect(addr, RPC_BOUND).expect("client connect");
            wire.handshake().expect("preface");
            wire.write_all(&headers(
                1,
                &grpc_headers("/echo.Echo/Echo", &authority),
                false,
            ))
            .expect("headers");
            wire.write_all(&data(
                1,
                &grpc_message(&chaos::h2::echo_proto("in-flight-at-shutdown")),
                true,
            ))
            .expect("body");
            // Bounded wait for teardown: a closed stream, a RST or a timeout.
            let _ = wire.read_stream_data(1, Duration::from_secs(5));
            wire.abort();
        }));
    }
    // Wait until every client is inside the handler (or the bound expires).
    let deadline = Instant::now() + RPC_BOUND;
    while service.inflight() < 8 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    let started = Instant::now();
    let drained = server.handle().shutdown_with_timeout(BOUND);
    let elapsed = started.elapsed();
    assert!(drained, "the server did not drain within {BOUND:?}");
    assert!(
        elapsed < BOUND,
        "drain stretched to {elapsed:?} with a {drain:?} drain window"
    );

    for (index, client) in clients.into_iter().enumerate() {
        client
            .join()
            .unwrap_or_else(|_| panic!("client {index} panicked during drain"));
    }

    // The ledger oracle: every connection, Hyper child, permit and descriptor
    // from the aborted drain must be reclaimed.
    server.finish_quiescent("grpc shutdown storm");
}

// ─────────────────────────────────────────────────────────────────────────────
// 7. Handle drop racing shutdown
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn grpc_handle_drop_racing_shutdown_is_idempotent() {
    if !chaos_enabled("grpc_handle_drop_racing_shutdown_is_idempotent") {
        return;
    }
    let server = ChaosGrpcServer::start(2, Duration::from_millis(200), None, DefaultEcho);
    let addr = server.addr();

    // Live traffic while two control-plane threads race the stop signal.
    let mut clients = Vec::new();
    for client in 0..4 {
        clients.push(std::thread::spawn(move || {
            for request in 0..5 {
                let message = format!("race-{client}-{request}");
                let _ = grpc_call(addr, "/echo.Echo/Echo", &message, Duration::from_secs(5));
            }
        }));
    }

    std::thread::sleep(Duration::from_millis(50));
    let runtime = server.runtime().clone();
    let stopper = std::thread::spawn(move || {
        // Concurrent stop + runtime shutdown: both are documented as
        // non-blocking / bounded, so neither may deadlock or panic.
        runtime.shutdown_with_timeout(Duration::from_millis(300))
    });
    let started = Instant::now();
    let drained = server.handle().shutdown_with_timeout(BOUND);
    let elapsed = started.elapsed();
    assert!(
        drained,
        "a racing shutdown must still report drained within {BOUND:?}"
    );
    assert!(elapsed < BOUND, "racing shutdown stretched to {elapsed:?}");
    stopper
        .join()
        .expect("the concurrent runtime shutdown must not panic")
        .expect("the concurrent runtime shutdown must be bounded");

    for (index, client) in clients.into_iter().enumerate() {
        client
            .join()
            .unwrap_or_else(|_| panic!("client {index} panicked"));
    }

    // Dropping the handle after a completed drain is a no-op (`shutdown()` on
    // an already-closed broadcast); `finish_quiescent` drops it as part of the
    // oracle path.
    server.finish_quiescent("grpc handle race");
}

// ─────────────────────────────────────────────────────────────────────────────
// 8. Witness pin: foreign-thread drop of a permit-holding handle
// ─────────────────────────────────────────────────────────────────────────────

/// Minimal `tower::Service` for the permit witness: it never completes work,
/// so only the limiter's own state matters.
#[derive(Clone, Copy)]
struct NullService;

impl tower_service::Service<&'static str> for NullService {
    type Response = &'static str;
    type Error = std::convert::Infallible;
    type Future = std::future::Ready<Result<&'static str, std::convert::Infallible>>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: &'static str) -> Self::Future {
        std::future::ready(Ok(request))
    }
}

/// Affine-release pin for the shard-affine cleanup defect (S6 / MUST #9,
/// findings #68): a permit-holding `ShardConcurrencyLimit` dropped on a foreign
/// thread must route its release back to the owning shard.
///
/// History: this scenario was first written as a *witness* asserting the
/// defective observation (`current() == 1` after the foreign drop). The affine
/// release landed (`CoreMessage::OwnerRelease`), so the oracle is flipped to the
/// post-fix truth — and stays as the regression pin, because nothing else makes
/// "the release took the cross-thread route" observable:
///
/// - `current() == 0` — the slot is back on the owning shard (not just
///   "eventually free": the shard task waits for the routed release before it
///   reads, so a skipped route fails, it does not hang);
/// - `routed_releases() == 1` — the release is *accounted* as routed, so a
///   future regression that releases in place from the wrong thread, or drops
///   the accounting, fails here too.
///
/// `unrouted_shard_permit_releases()` is the other half of the MUST #9
/// contract: it stays 0 on the dropping thread, because a route existed.
#[test]
fn grpc_foreign_thread_permit_drop_witness() {
    if !chaos_enabled("grpc_foreign_thread_permit_drop_witness") {
        return;
    }
    use tower_layer::Layer;
    use tower_service::Service;

    let guard = QuiescenceGuard::start(Some(1));
    let runtime = guard.runtime().clone();
    let (tx, rx) = mpsc::channel();
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_on_shard = dropped.clone();
    let (result_tx, result_rx) = mpsc::channel();

    runtime
        .start_on(0, move || async move {
            // Created on the owning shard, like `MinissGrpcServer`'s per-core
            // factory does.
            let layer = rust_miniss::grpc::ShardConcurrencyLimitLayer::new(1);
            let mut service = layer.layer(NullService);
            // Acquire the only permit.
            let acquired = futures::future::poll_fn(|cx| service.poll_ready(cx)).await;
            assert_eq!(acquired, Ok(()), "the first permit must be available");
            assert_eq!(layer.current(), 1, "the permit must be held on the shard");

            // Hand the permit-holding service to a foreign thread and drop it
            // there — the user-level shape of a guard escaping its shard.
            if tx.send(service).is_err() {
                return;
            }
            // Wait for the foreign drop to have happened, then let the message
            // loop run one turn so the routed release is processed. Bounded, so
            // a lost route fails the scenario instead of hanging it.
            while !dropped_on_shard.load(Ordering::Acquire) {
                rust_miniss::timer::sleep(Duration::from_millis(5)).await;
            }
            // Bounded, and shorter than the test thread's own bound, so a lost
            // route reports the assertion below instead of a bare recv timeout.
            let deadline = Instant::now() + Duration::from_secs(2);
            while layer.current() != 0 && Instant::now() < deadline {
                rust_miniss::timer::sleep(Duration::from_millis(5)).await;
            }
            let _ = result_tx.send((layer.current(), layer.routed_releases()));
        })
        .expect("witness task admission");

    let service = rx
        .recv_timeout(BOUND)
        .expect("the shard must hand out the permit-holding service");
    // The foreign-thread drop: the permit's release must now route home.
    drop(service);
    let unrouted_before = rust_miniss::grpc::unrouted_shard_permit_releases();
    dropped.store(true, Ordering::Release);

    let (current, routed) = result_rx
        .recv_timeout(BOUND)
        .expect("the shard must report the post-drop permit count");
    eprintln!(
        "[chaos-witness] foreign-thread permit drop: current() == {current}, \
         routed_releases() == {routed} (post-fix truth: 0 and 1)"
    );
    assert_eq!(
        current, 0,
        "the foreign-thread permit drop did not reach the owning shard: the slot is still \
         occupied (MUST #9 / findings #68). The release must be owner-routed, never skipped."
    );
    assert_eq!(
        routed, 1,
        "the release happened but was not accounted as an owner-routed release — the MUST #9 \
         observability half is missing (routed_releases() must count it exactly once)"
    );
    assert_eq!(
        rust_miniss::grpc::unrouted_shard_permit_releases(),
        unrouted_before,
        "a route existed (the shard's bounded inbox), so the unroutable counter must not move"
    );

    runtime
        .shutdown_with_timeout(SHUTDOWN_BOUND)
        .expect("witness runtime shutdown");
    guard.finish_quiescent("grpc foreign permit drop witness");
}

// ─────────────────────────────────────────────────────────────────────────────
// 9. UX: typed, bounded client errors
// ─────────────────────────────────────────────────────────────────────────────

/// Run `make` on shard 0 of `runtime` and return its result (bounded wait).
fn on_shard<T, F, Fut>(runtime: &Arc<MultiCoreRuntime>, make: F) -> T
where
    F: FnOnce(Arc<MultiCoreRuntime>) -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
    T: Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let shard_runtime = runtime.clone();
    runtime
        .start_on(0, move || async move {
            let result = make(shard_runtime).await;
            let _ = tx.send(result);
        })
        .expect("client task admission");
    rx.recv_timeout(BOUND)
        .expect("the client task must report within the bound")
}

#[test]
fn grpc_client_errors_are_typed_and_bounded() {
    if !chaos_enabled("grpc_client_errors_are_typed_and_bounded") {
        return;
    }
    let guard = QuiescenceGuard::start(Some(1));
    let runtime = guard.runtime().clone();

    // (a) A closed port: typed `Connect` error carrying the address, not a
    // timeout or a hang.
    let closed = {
        let listener = std::net::TcpListener::bind(loopback_any()).expect("probe listener");
        listener.local_addr().expect("probe addr")
    };
    let outcome = on_shard(&runtime, move |runtime| async move {
        let started = Instant::now();
        let result = MinissGrpcTransport::connect(&runtime, closed).await;
        (result.err(), started.elapsed())
    });
    let (error, elapsed) = outcome;
    match error {
        Some(MinissGrpcClientError::Connect { addr, source }) => {
            assert_eq!(addr, closed, "the error must name the address it dialed");
            eprintln!("[chaos-ux] connect to a closed port: {source} in {elapsed:?}");
        }
        other => panic!("expected a typed Connect error, got {other:?}"),
    }
    assert!(elapsed < RPC_BOUND, "connect error took {elapsed:?}");

    // (b) A peer that completes the TCP handshake and then answers garbage: the
    // connection must now fail **at connect** with a typed error naming the
    // address and the cause (findings #69 / UX-2). Before the fix this same
    // peer produced `connect -> Ok` and then a nameless `Cancelled` on the
    // first RPC.
    let garbage_listener = std::net::TcpListener::bind(loopback_any()).expect("garbage listener");
    let garbage_addr = garbage_listener.local_addr().expect("garbage addr");
    let garbage = std::thread::spawn(move || {
        use std::io::Write;
        if let Ok((mut stream, _)) = garbage_listener.accept() {
            let _ = stream.write_all(b"NOT-HTTP/2\r\n\r\nthis is not a protocol\r\n");
            let _ = stream.flush();
            // Hold the socket briefly so the client has to decide on the
            // garbage rather than on an EOF.
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    let timeout = Duration::from_secs(2);
    let (connect_error, elapsed) = on_shard(&runtime, move |runtime| async move {
        let started = Instant::now();
        let result =
            MinissGrpcTransport::connect_with_timeout(&runtime, garbage_addr, timeout).await;
        (result.err(), started.elapsed())
    });
    eprintln!(
        "[chaos-ux] garbage peer: connect -> {:?} ({elapsed:?}) — post-fix truth is a typed \
         Handshake error naming the address and the cause (docs/review/ux-findings.md UX-2)",
        connect_error.as_ref().map(|error| error.to_string())
    );
    assert!(
        elapsed < RPC_BOUND,
        "the garbage-peer connect took {elapsed:?}"
    );
    match connect_error {
        Some(MinissGrpcClientError::Handshake { addr, cause }) => {
            assert_eq!(
                addr, garbage_addr,
                "the handshake error must name the address it dialed"
            );
            let cause = cause.to_string();
            assert!(
                cause.contains("SETTINGS") || cause.contains("preface"),
                "the handshake error must name the concrete cause, got: {cause}"
            );
        }
        other => panic!(
            "a peer that never speaks HTTP/2 must fail at connect with a typed Handshake \
             error (findings #69), got {other:?}"
        ),
    }
    garbage.join().expect("garbage peer thread");

    runtime
        .shutdown_with_timeout(SHUTDOWN_BOUND)
        .expect("ux runtime shutdown");
    guard.finish_quiescent("grpc ux errors");
}

// ─────────────────────────────────────────────────────────────────────────────
// 10. Perf smoke (catastrophe floor only)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn grpc_unary_perf_smoke_makes_progress() {
    if !chaos_enabled("grpc_unary_perf_smoke_makes_progress") {
        return;
    }
    let server = ChaosGrpcServer::start(1, Duration::from_millis(500), None, DefaultEcho);
    let addr = server.addr();
    let authority = authority(addr);

    healthy_unary(addr, "warm-up", "warm-up");

    let mut wire = H2Wire::connect(addr, RPC_BOUND).expect("connect");
    wire.handshake().expect("preface");
    let smoke = PerfSmoke::start("grpc unary RPCs", 200);
    for round in 0..200u32 {
        let stream_id = 1 + 2 * round;
        let message = format!("perf-{round}");
        wire.write_all(&headers(
            stream_id,
            &grpc_headers("/echo.Echo/Echo", &authority),
            false,
        ))
        .expect("headers");
        wire.write_all(&data(
            stream_id,
            &grpc_message(&chaos::h2::echo_proto(&message)),
            true,
        ))
        .expect("body");
        let (body, finished) = wire
            .read_stream_data(stream_id, RPC_BOUND)
            .unwrap_or_else(|error| panic!("round {round}: {error}"));
        assert!(finished, "round {round}: no END_STREAM");
        assert!(
            chaos::h2::contains(&body, message.as_bytes()),
            "round {round}: wrong echo"
        );
    }
    let per_second = smoke.finish();
    assert_progress_floor("grpc unary", per_second, 30.0);

    drop(wire);
    server.finish_quiescent("grpc perf smoke");
}

/// Assembly guard: the gRPC wire helper must be bounded against a dead port.
#[test]
fn grpc_wire_helper_is_bounded_on_a_closed_port() {
    if !chaos_enabled("grpc_wire_helper_is_bounded_on_a_closed_port") {
        return;
    }
    let addr = chaos::closed_port();
    let error = grpc_call(addr, "/echo.Echo/Echo", "x", Duration::from_millis(500))
        .expect_err("a closed port must refuse the connection");
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
        ),
        "unexpected connect error kind: {error:?}"
    );
}
