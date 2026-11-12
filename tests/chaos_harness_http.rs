//! Chaos harness, HTTP layer: hostile peers against the
//! `examples/http_hyper_h2_echo.rs` shape (`hyper` h2c server driven by
//! `src/hyper_rt.rs` on a thread-per-core runtime).
//!
//! Run with `just chaos` (Tier 3, serial). Without `MINISS_CHAOS=1` every test
//! prints why and returns, so `just test-regular` stays silent and fast.
//!
//! The raw wire client in `common/chaos_h2.rs` is what makes this a hostile
//! *user-space program* rather than a polite protocol test: it sends a
//! truncated preface, an unpadded garbage header block, a HEADERS+DATA pair
//! followed by RST_STREAM, a DATA frame with a lying length prefix, and it
//! aborts with `SO_LINGER(0)` RST at chosen instants.
//!
//! | Test | Hostile behaviour | Oracle |
//! | --- | --- | --- |
//! | `http_rst_storm_mid_stream_keeps_server_live` | 48 streams reset mid-response, sockets aborted with RST | a fresh GET still returns the echo body; ledger + fd quiescent |
//! | `http_connection_flood_without_preface_is_absorbed` | 100 connects, 0–3 preface bytes, RST | server survives; descriptors reclaimed |
//! | `http_slow_loris_partial_preface_is_bounded` | 16 half-open h2 handshakes held, then trickled | healthy GET while they are held; teardown bounded |
//! | `http_malformed_frames_do_not_kill_the_shard` | invalid frame type/length/stream, garbage HPACK, DATA on stream 0 | no panic; healthy GET after |
//! | `http_aborted_request_flood_does_not_leak` | 120 requests over 20 connections, each aborted at a random point | ledger + fd quiescent |
//! | `http_shutdown_mid_response_is_bounded_and_quiescent` | runtime killed while a response is in flight | graceful phase inside its window, escalated teardown bounded, ledger zero |
//! | `http_keepalive_perf_smoke_makes_progress` | 200 sequential GETs on one connection | catastrophe floor only (±40% instrument) |

#[path = "common/chaos.rs"]
mod chaos;
#[path = "common/quiescent.rs"]
mod quiescent;

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use chaos::h2::{
    data, frame, goaway, grpc_headers, grpc_message, headers, hpack_literal, http_get, rst_stream,
    window_update, H2Wire, PREFACE, PROTOCOL_ERROR, REFUSED_STREAM,
};
use chaos::{
    assert_progress_floor, chaos_enabled, open_fd_count, ChaosHttpServer, PerfSmoke, HTTP_ECHO_BODY,
};

/// Bound for one healthy request.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

fn assert_echo_body(body: &[u8], context: &str) {
    assert!(
        chaos::h2::contains(body, HTTP_ECHO_BODY),
        "{context}: response DATA does not carry the echo body ({} bytes: {:?})",
        body.len(),
        String::from_utf8_lossy(&body[..body.len().min(64)])
    );
}

/// One healthy GET on a fresh connection; the server answers with
/// [`HTTP_ECHO_BODY`] and END_STREAM.
fn healthy_get(addr: SocketAddr, context: &str) {
    let (body, finished) = http_get(addr, "/health", REQUEST_BOUND)
        .unwrap_or_else(|error| panic!("{context}: GET failed: {error}"));
    assert!(
        finished,
        "{context}: server did not end the response stream"
    );
    assert_echo_body(&body, context);
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. RST storm mid-stream
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn http_rst_storm_mid_stream_keeps_server_live() {
    if !chaos_enabled("http_rst_storm_mid_stream_keeps_server_live") {
        return;
    }
    let server = ChaosHttpServer::start(1).expect("h2c echo server");
    let addr = server.addr();

    for stream_round in 0..48u32 {
        // Every third attacker aborts before the preface is complete; the rest
        // get a real request in flight and then reset the stream *and* the
        // socket, so the server sees RST_STREAM (application) and RST (TCP).
        let mut wire = H2Wire::connect_rst(addr, REQUEST_BOUND).expect("attacker connect");
        if stream_round % 3 == 0 {
            wire.partial_preface(9).expect("partial preface");
        } else {
            wire.handshake().expect("preface");
            let authority = addr.to_string();
            // A plain POST (the echo service ignores method/path): the point is
            // that a real response is in flight when the reset lands.
            let block = hpack_literal(&[
                (":method", "POST"),
                (":scheme", "http"),
                (":path", "/echo"),
                (":authority", &authority),
                ("content-type", "text/plain"),
            ]);
            wire.write_all(&headers(1, &block, false)).expect("headers");
            wire.write_all(&data(1, b"aborted-body", false))
                .expect("body");
            // Read at least one frame so the server is provably mid-response,
            // then reset. `next_frame` is bounded, so a server that never
            // answers cannot hang the attacker.
            let _ = wire.next_frame(REQUEST_BOUND);
            wire.write_all(&rst_stream(1, chaos::h2::CANCEL))
                .expect("rst_stream");
        }
        wire.abort();
    }

    healthy_get(addr, "after RST storm");
    server.kill_and_finish_quiescent("http rst storm", Duration::from_millis(500));
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Connection flood
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn http_connection_flood_without_preface_is_absorbed() {
    if !chaos_enabled("http_connection_flood_without_preface_is_absorbed") {
        return;
    }
    let server = ChaosHttpServer::start(1).expect("h2c echo server");
    let addr = server.addr();
    let before = open_fd_count();

    for round in 0..100u32 {
        let mut wire = H2Wire::connect_rst(addr, REQUEST_BOUND).expect("attacker connect");
        match round % 4 {
            0 => {} // connect and abort: no bytes at all
            1 => wire.partial_preface(1).expect("1 preface byte"),
            2 => wire.partial_preface(12).expect("half preface"),
            _ => {
                wire.partial_preface(23)
                    .expect("all but the last preface byte");
            }
        }
        wire.abort();
    }

    healthy_get(addr, "after connection flood");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut after = open_fd_count();
    while after > before + 8 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        after = open_fd_count();
    }
    assert!(
        after <= before + 8,
        "connection flood leaked descriptors: {before} -> {after}"
    );
    server.kill_and_finish_quiescent("http connection flood", Duration::from_millis(500));
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Slow-loris / half-open handshakes
// ─────────────────────────────────────────────────────────────────────────────

/// Affine-lifecycle pin for the server-side handshake deadline (findings #70).
///
/// History: this scenario was first written as an *observation* — 16 connections
/// parked mid-preface stayed accepted forever because keep-alive only applies
/// after the handshake and nothing bounded the handshake itself. The deadline
/// landed (`crate::hyper_rt::handshake_deadline_expired` in the accept path), so
/// the oracle is now the post-fix truth and stays as the regression pin:
///
/// - every mid-handshake connection is **evicted** within
///   `deadline + slack` (a server that lost the deadline leaves them open, which
///   the socket read below observes as "still open" and fails on);
/// - a healthy request is served both *while* they are parked and after the
///   eviction, so the deadline costs other clients nothing;
/// - the ledger/fd oracle still reports zero afterwards.
#[test]
fn http_slow_loris_partial_preface_is_bounded() {
    if !chaos_enabled("http_slow_loris_partial_preface_is_bounded") {
        return;
    }
    // A short explicit deadline: the production default is
    // `DEFAULT_HTTP2_HANDSHAKE_DEADLINE` (asserted finite below), and the
    // mechanism is identical — waiting out the production window would add
    // seconds to every chaos run for no extra evidence.
    let handshake_deadline = Duration::from_millis(800);
    assert!(
        rust_miniss::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE <= Duration::from_secs(10)
            && !rust_miniss::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE.is_zero(),
        "the production handshake deadline must be a finite, non-zero bound \
         (findings #70): {:?}",
        rust_miniss::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE
    );
    let server = ChaosHttpServer::start_with_handshake_deadline(1, handshake_deadline)
        .expect("h2c echo server");
    let addr = server.addr();

    // 16 connections that stop in the middle of the HTTP/2 client preface.
    let mut loris = Vec::new();
    for _ in 0..16 {
        let mut wire = H2Wire::connect(addr, REQUEST_BOUND).expect("loris connect");
        wire.partial_preface(11).expect("partial preface");
        loris.push(wire);
    }

    // Liveness while every loris connection is parked mid-handshake.
    healthy_get(addr, "while 16 loris handshakes are parked");

    // Trickle: one more preface byte each, still incomplete.
    for wire in &mut loris {
        wire.write_all(&PREFACE[11..12]).expect("trickle");
    }
    healthy_get(addr, "while 16 loris handshakes trickle");

    // The eviction: every unfinished handshake must be closed by the deadline.
    // `next_frame` is bounded and reports EOF, so a server that keeps them open
    // fails here instead of hanging.
    let slack = Duration::from_secs(3);
    let started = Instant::now();
    let mut evicted = 0usize;
    for wire in &mut loris {
        // `peer_closed` distinguishes "the server closed me" from "nothing
        // arrived yet" — the two answers this pin exists to separate.
        match wire.peer_closed(handshake_deadline + slack) {
            Ok(true) => evicted += 1,
            Ok(false) => {}
            Err(error) => panic!("loris socket failed before the deadline: {error}"),
        }
    }
    eprintln!(
        "[chaos-observation] http slow-loris: {evicted}/16 unfinished h2 handshakes evicted \
         after {:?} (handshake deadline {handshake_deadline:?}; findings #70)",
        started.elapsed()
    );
    assert_eq!(
        evicted,
        16,
        "the server-side handshake deadline did not evict every unfinished handshake within \
         {:?} — a half-open h2 handshake must not live forever (findings #70)",
        handshake_deadline + slack
    );

    for wire in loris {
        wire.abort();
    }
    healthy_get(addr, "after loris teardown");
    server.kill_and_finish_quiescent("http slow loris", Duration::from_millis(500));
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Malformed traffic
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn http_malformed_frames_do_not_kill_the_shard() {
    if !chaos_enabled("http_malformed_frames_do_not_kill_the_shard") {
        return;
    }
    let server = ChaosHttpServer::start(1).expect("h2c echo server");
    let addr = server.addr();

    // (a) A well-formed preface followed by frames no h2 implementation may
    //     accept: unknown frame type, DATA on stream 0, HEADERS with a garbage
    //     HPACK block, WINDOW_UPDATE on an idle stream, GOAWAY with junk.
    let authority = addr.to_string();
    let mut wire = H2Wire::connect_rst(addr, REQUEST_BOUND).expect("connect");
    wire.handshake().expect("preface");
    wire.write_all(&frame(0x2a, 0, 1, b"unknown frame type"))
        .expect("junk type");
    wire.write_all(&data(0, b"DATA on stream 0", false))
        .expect("junk stream");
    let garbage_hpack = hpack_literal(&[(":method", "GET"), (":path", "")]);
    let mut corrupt = garbage_hpack.clone();
    // Truncate the block: the declared value length overruns the frame.
    corrupt.pop();
    wire.write_all(&headers(1, &corrupt, true))
        .expect("corrupt hpack");
    wire.write_all(&window_update(3, 0))
        .expect("zero window update");
    wire.write_all(&window_update(0, 1 << 30))
        .expect("huge window update");
    wire.write_all(&goaway(0, PROTOCOL_ERROR)).expect("goaway");
    let _ = wire.next_frame(Duration::from_millis(500));
    wire.abort();

    // (b) A DATA frame that claims 16 MiB but delivers 8 bytes, then a RST.
    //     A server that trusts the length prefix would either allocate it or
    //     wait forever; a correct one holds at most its read buffer.
    let mut liar = H2Wire::connect_rst(addr, REQUEST_BOUND).expect("connect");
    liar.handshake().expect("preface");
    liar.write_all(&headers(1, &grpc_headers("/echo", &authority), false))
        .expect("headers");
    let mut lying = vec![0x00, 0x01, 0x00, 0x00]; // 24-bit length = 0x010000 = 65536
    lying.push(0x00);
    lying.extend_from_slice(b"short");
    liar.write_all(&lying).expect("lying length");
    liar.write_all(&rst_stream(1, REFUSED_STREAM)).expect("rst");
    drop(liar);

    // (c) A gRPC request whose message is garbage protobuf: the server must
    //     answer with a gRPC status (or close the stream), never spin.
    let mut bad_proto = H2Wire::connect(addr, REQUEST_BOUND).expect("connect");
    bad_proto.handshake().expect("preface");
    bad_proto
        .write_all(&headers(1, &grpc_headers("/echo", &authority), false))
        .expect("headers");
    bad_proto
        .write_all(&data(1, &grpc_message(&[0xff, 0xff, 0xff, 0xff]), true))
        .expect("bad protobuf");
    let _ = bad_proto.read_stream_data(1, Duration::from_millis(500));
    drop(bad_proto);

    healthy_get(addr, "after malformed traffic");
    server.kill_and_finish_quiescent("http malformed traffic", Duration::from_millis(500));
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. Aborted request flood
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn http_aborted_request_flood_does_not_leak() {
    if !chaos_enabled("http_aborted_request_flood_does_not_leak") {
        return;
    }
    let server = ChaosHttpServer::start(1).expect("h2c echo server");
    let addr = server.addr();
    let before = open_fd_count();
    let authority = addr.to_string();

    // 20 connections x 6 pipelined streams, each aborted at a different point
    // in its life (before headers, after headers, after a partial body, after
    // the response started).
    for connection in 0..20u32 {
        let mut wire = H2Wire::connect_rst(addr, REQUEST_BOUND).expect("connect");
        wire.handshake().expect("preface");
        for request in 0..6u32 {
            let stream_id = 1 + 2 * (request * 2 + connection % 2);
            let block = grpc_headers("/echo", &authority);
            match (connection + request) % 4 {
                0 => { /* declared stream, nothing sent: no frame at all */ }
                1 => wire
                    .write_all(&headers(stream_id, &block, false))
                    .expect("headers"),
                2 => {
                    wire.write_all(&headers(stream_id, &block, false))
                        .expect("headers");
                    wire.write_all(&data(stream_id, b"\x00\x00", false))
                        .expect("partial grpc frame");
                }
                _ => {
                    wire.write_all(&headers(stream_id, &block, true))
                        .expect("headers");
                }
            }
            let _ = wire.next_frame(Duration::from_millis(20));
        }
        wire.write_all(&rst_stream(1, chaos::h2::CANCEL))
            .expect("rst");
        wire.abort();
    }

    healthy_get(addr, "after aborted request flood");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut after = open_fd_count();
    while after > before + 8 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        after = open_fd_count();
    }
    assert!(
        after <= before + 8,
        "aborted request flood leaked descriptors: {before} -> {after}"
    );
    server.kill_and_finish_quiescent("http aborted flood", Duration::from_millis(500));
}

// ─────────────────────────────────────────────────────────────────────────────
// 6. Kill the server mid-response
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn http_shutdown_mid_response_is_bounded_and_quiescent() {
    if !chaos_enabled("http_shutdown_mid_response_is_bounded_and_quiescent") {
        return;
    }
    let server = ChaosHttpServer::start(1).expect("h2c echo server");
    let addr = server.addr();

    // A request is in flight and the client is *not* reading: the connection
    // task owns a response the peer never drains.
    let mut slow_client = H2Wire::connect(addr, REQUEST_BOUND).expect("connect");
    slow_client.handshake().expect("preface");
    slow_client
        .write_all(&headers(
            1,
            &grpc_headers("/echo", &addr.to_string()),
            false,
        ))
        .expect("headers");
    slow_client
        .write_all(&data(1, b"never-read-response", false))
        .expect("body");
    // Let the server reach the write.
    std::thread::sleep(Duration::from_millis(100));

    // The h2c example has no graceful handle: killing the runtime *is* the
    // mid-request kill. The graceful window is deliberately short; escalation
    // must do the rest, and the ledger must end at zero.
    let graceful_window = Duration::from_millis(500);
    let elapsed = server.kill_and_finish_quiescent("http shutdown mid-response", graceful_window);
    assert!(
        elapsed < graceful_window * 4,
        "graceful phase stretched to {elapsed:?} for a {graceful_window:?} window"
    );

    // The client observes teardown as EOF/reset, never a hang. (The server is
    // already shut down; this read is bounded by the wire timeout.)
    let _ = slow_client.read_stream_data(1, Duration::from_secs(2));
}

// ─────────────────────────────────────────────────────────────────────────────
// 7. Perf smoke (catastrophe floor only)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn http_keepalive_perf_smoke_makes_progress() {
    if !chaos_enabled("http_keepalive_perf_smoke_makes_progress") {
        return;
    }
    let server = ChaosHttpServer::start(1).expect("h2c echo server");
    let addr = server.addr();
    let authority = addr.to_string();

    healthy_get(addr, "warm-up");

    // 200 sequential GETs on one connection: this is the keep-alive shape a
    // load generator uses, and it is where a per-request regression would
    // show up first.
    let mut wire = H2Wire::connect(addr, REQUEST_BOUND).expect("connect");
    wire.handshake().expect("preface");
    let smoke = PerfSmoke::start("http h2c keep-alive GETs", 200);
    for round in 0..200u32 {
        let stream_id = 1 + 2 * round;
        wire.write_all(&headers(
            stream_id,
            &hpack_literal(&[
                (":method", "GET"),
                (":scheme", "http"),
                (":path", "/perf"),
                (":authority", &authority),
            ]),
            true,
        ))
        .unwrap_or_else(|error| panic!("round {round} headers: {error}"));
        let (body, finished) = wire
            .read_stream_data(stream_id, REQUEST_BOUND)
            .unwrap_or_else(|error| panic!("round {round} read: {error}"));
        assert!(finished, "round {round}: response did not end");
        assert_echo_body(&body, &format!("round {round}"));
    }
    let per_second = smoke.finish();
    // Catastrophe floor only: a healthy h2c echo does hundreds to thousands of
    // keep-alive requests per second on loopback; 30/s means a stall.
    assert_progress_floor("http h2c keep-alive", per_second, 30.0);

    drop(wire);
    server.kill_and_finish_quiescent("http perf smoke", Duration::from_millis(500));
}

/// Assembly guard: the wire helper must be bounded against a dead port, so a
/// mis-wired scenario fails instead of hanging the gate.
#[test]
fn http_wire_helper_is_bounded_on_a_closed_port() {
    if !chaos_enabled("http_wire_helper_is_bounded_on_a_closed_port") {
        return;
    }
    let addr = chaos::closed_port();
    let started = Instant::now();
    let error = http_get(addr, "/", Duration::from_millis(500))
        .expect_err("a closed port must refuse the connection");
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
        ),
        "unexpected connect error kind: {error:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}
