//! Chaos harness, TCP layer: hostile clients against `src/net.rs`
//! (`AsyncTcpListener` / `AsyncTcpStream`) on a thread-per-core runtime.
//!
//! Run with `just chaos` (Tier 3, serial). Without `MINISS_CHAOS=1` every test
//! prints why and returns, so `just test-regular` stays silent and fast.
//!
//! Scenarios (each one is a named, bounded, single-run mechanism):
//!
//! | Test | Hostile behaviour | Oracle |
//! | --- | --- | --- |
//! | `tcp_client_rst_while_read_pending_keeps_shard_live` | `SO_LINGER(0)` abort while the server has a `read_rent` in flight | shard still serves a healthy round trip; ledger + fd quiescent |
//! | `tcp_half_open_slow_loris_does_not_block_other_connections` | 32 connections that connect and send nothing (half-open), held past any idle window | a healthy round trip completes *while* they are held (a pending read must not block the shard) |
//! | `tcp_garbage_flood_then_abort_keeps_shard_live` | 8 KiB of non-protocol bytes per connection, then RST | no panic, no stall; healthy round trip after |
//! | `tcp_connect_flood_is_absorbed_and_reclaimed` | 200 connect/abort cycles with no data | bounded, reclaimed: fd count and ledger return to baseline |
//! | `tcp_listen_accept_close_churn_does_not_grow_fds` | listen→accept→close rounds *inside* the runtime under a client load | fd count does not grow across rounds; ledger quiescent at the end |
//! | `tcp_runtime_shutdown_during_pending_read_is_bounded_and_quiescent` | kill the runtime while a read is parked | bounded shutdown/join, all-zero ledger |
//! | `shutdown_with_timeout_reports_escalation_instead_of_ok` | shutdown with a parked read (escalation) and with an idle shard (clean exit) | the outcome distinguishes "window expired, workers still running" from "all workers exited" (UX-1) |
//! | `tcp_echo_perf_smoke_makes_progress` | 200 sequential round trips | catastrophe floor only (±40% instrument, see `PerfSmoke`) |
//!
//! Why `SO_LINGER(0)`: a normal `close()` sends FIN, which is a *polite*
//! teardown. Hostile peers (and mobile clients losing radio) send RST. The
//! server's `read_rent` must surface ECONNRESET and reclaim the descriptor
//! lease either way; `socket2::SockRef` sets the option without `unsafe`.

#[path = "common/chaos.rs"]
mod chaos;
#[path = "common/quiescent.rs"]
mod quiescent;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rust_miniss::buffer::Buffer;
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
use rust_miniss::MultiCoreRuntime;

use chaos::{
    assert_progress_floor, chaos_enabled, closed_port, h2::H2Wire, loopback_any, PerfSmoke, BOUND,
};
use quiescent::QuiescenceGuard;

/// Upper bound for one healthy round trip (loopback).
const ROUND_TRIP_BOUND: Duration = Duration::from_secs(5);

/// A miniss TCP echo server: accept on every core (REUSEPORT), reply `pong` to
/// every chunk, treat EOF/reset as a normal close.
struct TcpEchoServer {
    quiescent: Option<QuiescenceGuard>,
    addr: SocketAddr,
}

impl TcpEchoServer {
    fn start(cores: usize) -> io::Result<Self> {
        let quiescent = QuiescenceGuard::start(Some(cores));
        let runtime = quiescent.runtime().clone();
        let mut prebound_listener = Some(AsyncTcpListener::bind_reuse_port(loopback_any())?);
        let addr = prebound_listener
            .as_ref()
            .expect("prebound listener")
            .local_addr()?;
        let (ready_tx, ready_rx) = mpsc::channel();
        for core_id in 0..cores {
            let worker_runtime = runtime.clone();
            let ready_tx = ready_tx.clone();
            let prebound = if core_id == 0 {
                prebound_listener.take()
            } else {
                None
            };
            runtime
                .start_on(core_id, move || async move {
                    let mut listener = match prebound {
                        Some(listener) => listener,
                        None => match AsyncTcpListener::bind_reuse_port(addr) {
                            Ok(listener) => listener,
                            Err(error) => {
                                let _ = ready_tx
                                    .send(Err(format!("bind error on core {core_id}: {error}")));
                                return;
                            }
                        },
                    };
                    if ready_tx.send(Ok(())).is_err() {
                        return;
                    }
                    while let Ok((stream, _)) = listener.accept().await {
                        if worker_runtime.spawn_local(serve_echo(stream)).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|error| io::Error::other(format!("accept loop start: {error}")))?;
        }
        for _ in 0..cores {
            match ready_rx.recv_timeout(BOUND) {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(io::Error::other(error)),
                Err(error) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("tcp worker startup timed out: {error}"),
                    ))
                }
            }
        }
        Ok(Self {
            quiescent: Some(quiescent),
            addr,
        })
    }

    fn runtime(&self) -> &std::sync::Arc<MultiCoreRuntime> {
        self.quiescent
            .as_ref()
            .expect("tcp server is active")
            .runtime()
    }

    fn finish_quiescent(mut self, context: &'static str) {
        self.quiescent
            .take()
            .expect("tcp server is active")
            .finish_quiescent(context);
    }
}

async fn serve_echo(stream: AsyncTcpStream) {
    let mut buffer = Buffer::with_capacity(2048);
    loop {
        let (read, returned) = match stream.read_rent(buffer).await {
            Ok(pair) => pair,
            // ECONNRESET / EPIPE / EOF-adjacent errors are a normal hostile
            // close, not a shard failure.
            Err(_) => break,
        };
        buffer = returned;
        if read == 0 {
            break;
        }
        buffer.clear();
        if stream.write_all_static(b"pong").await.is_err() {
            break;
        }
    }
}

/// One healthy exchange: connect, `ping`, expect exactly `pong`.
fn echo_round_trip(addr: SocketAddr, bound: Duration) -> io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&addr, bound)?;
    stream.set_read_timeout(Some(bound))?;
    stream.set_write_timeout(Some(bound))?;
    stream.set_nodelay(true)?;
    stream.write_all(b"ping")?;
    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply)?;
    assert_eq!(&reply, b"pong", "server reply changed");
    Ok(())
}

fn abort_with_rst(stream: &TcpStream) {
    let sock = socket2::SockRef::from(stream);
    sock.set_linger(Some(Duration::ZERO))
        .expect("SO_LINGER(0) must be settable on a loopback socket");
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Abrupt abort while the server's read is in flight
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn tcp_client_rst_while_read_pending_keeps_shard_live() {
    if !chaos_enabled("tcp_client_rst_while_read_pending_keeps_shard_live") {
        return;
    }
    let server = TcpEchoServer::start(1).expect("tcp echo server");
    let addr = server.addr;

    for round in 0..64u32 {
        let mut client = TcpStream::connect_timeout(&addr, ROUND_TRIP_BOUND).expect("connect");
        abort_with_rst(&client);
        if round % 2 == 0 {
            // Half the attackers get one chunk in first, so the server has a
            // completed read + queued write when the RST arrives.
            let _ = client.write_all(b"payload-before-reset");
        }
        // Drop with SO_LINGER(0): the kernel sends RST instead of FIN.
        drop(client);
    }

    // The shard survived the storm: a polite client still gets an answer.
    echo_round_trip(addr, ROUND_TRIP_BOUND).expect("healthy round trip after RST storm");
    server.finish_quiescent("tcp rst storm");
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Slow-loris / half-open connections
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn tcp_half_open_slow_loris_does_not_block_other_connections() {
    if !chaos_enabled("tcp_half_open_slow_loris_does_not_block_other_connections") {
        return;
    }
    let server = TcpEchoServer::start(1).expect("tcp echo server");
    let addr = server.addr;

    // 32 half-open connections: TCP handshake done, application data never
    // sent. Each one parks a `read_rent` on the shard.
    let mut loris = Vec::new();
    for _ in 0..32 {
        let client = TcpStream::connect_timeout(&addr, ROUND_TRIP_BOUND).expect("connect");
        client
            .set_nodelay(true)
            .expect("nodelay on a loopback socket");
        loris.push(client);
    }

    // A parked read must not block the shard: a well-behaved client is served
    // *while* every loris connection is still open and idle.
    let healthy = Instant::now();
    echo_round_trip(addr, ROUND_TRIP_BOUND)
        .expect("healthy round trip while loris connections idle");
    let latency = healthy.elapsed();
    assert!(
        latency < ROUND_TRIP_BOUND,
        "healthy round trip took {latency:?} while 32 idle connections were parked"
    );

    // Trickle one byte to each (a loris keeps the socket warm without
    // completing anything) and re-check liveness.
    for client in &mut loris {
        let _ = client.write_all(b"x");
    }
    echo_round_trip(addr, ROUND_TRIP_BOUND)
        .expect("healthy round trip while loris connections trickle");

    // Hostile teardown: every idle connection is aborted with RST.
    for client in &loris {
        abort_with_rst(client);
    }
    drop(loris);
    echo_round_trip(addr, ROUND_TRIP_BOUND).expect("healthy round trip after loris teardown");
    server.finish_quiescent("tcp slow loris");
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Malformed traffic
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn tcp_garbage_flood_then_abort_keeps_shard_live() {
    if !chaos_enabled("tcp_garbage_flood_then_abort_keeps_shard_live") {
        return;
    }
    let server = TcpEchoServer::start(1).expect("tcp echo server");
    let addr = server.addr;

    // Deterministic garbage (small LCG): binary junk, NULs, an HTTP/2 preface
    // truncated mid-way, a TLS ClientHello prefix — none of it is `ping`.
    let mut state = 0x5eed_1234_u32;
    for round in 0..16u32 {
        let mut client = TcpStream::connect_timeout(&addr, ROUND_TRIP_BOUND).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("read timeout on a loopback socket");
        abort_with_rst(&client);
        let mut junk = Vec::with_capacity(8192);
        if round == 0 {
            junk.extend_from_slice(&chaos::h2::PREFACE[..11]);
        } else if round == 1 {
            junk.extend_from_slice(&[0x16, 0x03, 0x01, 0x00, 0xff]); // truncated TLS record
        } else {
            for _ in 0..8192 {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                junk.push((state >> 16) as u8);
            }
        }
        let _ = client.write_all(&junk);
        // Read whatever the echo server sends back (the bounds are the
        // read timeout); the point is that neither side hangs.
        let mut sink = [0u8; 2048];
        let _ = client.read(&mut sink);
        drop(client);
    }

    echo_round_trip(addr, ROUND_TRIP_BOUND).expect("healthy round trip after garbage flood");
    server.finish_quiescent("tcp garbage flood");
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Connection flood
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn tcp_connect_flood_is_absorbed_and_reclaimed() {
    if !chaos_enabled("tcp_connect_flood_is_absorbed_and_reclaimed") {
        return;
    }
    let server = TcpEchoServer::start(1).expect("tcp echo server");
    let addr = server.addr;

    let before = chaos::open_fd_count();
    // 200 connections, each aborted immediately: the accept loop, the handler
    // spawn and the descriptor-lease reclaim path all run at full rate.
    for _ in 0..200 {
        match TcpStream::connect_timeout(&addr, ROUND_TRIP_BOUND) {
            Ok(client) => {
                abort_with_rst(&client);
                drop(client);
            }
            Err(error) => panic!("connect flood aborted early: {error}"),
        }
    }
    // Floods are allowed to be visible transiently; the oracle is that the
    // process does not retain them. The fd count is sampled after a short
    // settle window, and the ledger check at the end covers the rest.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut after = chaos::open_fd_count();
    while after > before + 8 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        after = chaos::open_fd_count();
    }
    assert!(
        after <= before + 8,
        "connect flood leaked descriptors: {before} -> {after}"
    );

    echo_round_trip(addr, ROUND_TRIP_BOUND).expect("healthy round trip after connect flood");
    server.finish_quiescent("tcp connect flood");
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. Listen/accept/close churn under load
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn tcp_listen_accept_close_churn_does_not_grow_fds() {
    if !chaos_enabled("tcp_listen_accept_close_churn_does_not_grow_fds") {
        return;
    }
    let server = TcpEchoServer::start(1).expect("tcp echo server");
    let addr = server.addr;
    let runtime = server.runtime().clone();

    // A steady client load on the long-lived listener, so the churn competes
    // with accepted-connection teardown rather than running in isolation.
    let load_addr = addr;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let load_stop = stop.clone();
    let load = std::thread::spawn(move || {
        while !load_stop.load(std::sync::atomic::Ordering::Acquire) {
            let _ = echo_round_trip(load_addr, Duration::from_secs(1));
        }
    });

    let before = chaos::open_fd_count();
    for round in 0..50u32 {
        let (addr_tx, addr_rx) = mpsc::channel();
        runtime
            .start_on(0, move || async move {
                // A brand-new listener per round, on an ephemeral port, inside
                // the worker shard. Bind → accept one → drop both.
                let mut listener = match AsyncTcpListener::bind(loopback_any()) {
                    Ok(listener) => listener,
                    Err(error) => {
                        let _ = addr_tx.send(Err(format!("bind: {error}")));
                        return;
                    }
                };
                let local = match listener.local_addr() {
                    Ok(local) => local,
                    Err(error) => {
                        let _ = addr_tx.send(Err(format!("local_addr: {error}")));
                        return;
                    }
                };
                if addr_tx.send(Ok(local)).is_err() {
                    return;
                }
                match listener.accept().await {
                    Ok((stream, _)) => drop(stream),
                    Err(error) => eprintln!("churn round {round}: accept error {error}"),
                }
            })
            .expect("churn task admission");
        let churn_addr = addr_rx
            .recv_timeout(ROUND_TRIP_BOUND)
            .unwrap_or_else(|error| panic!("churn round {round} never became ready: {error}"))
            .unwrap_or_else(|error| panic!("churn round {round} failed: {error}"));
        let client = TcpStream::connect_timeout(&churn_addr, ROUND_TRIP_BOUND)
            .unwrap_or_else(|error| panic!("churn round {round} connect: {error}"));
        drop(client);
    }

    stop.store(true, std::sync::atomic::Ordering::Release);
    load.join().expect("load thread must not panic");

    // 50 rounds of bind/accept/close must not retain descriptors.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut after = chaos::open_fd_count();
    while after > before + 8 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        after = chaos::open_fd_count();
    }
    assert!(
        after <= before + 8,
        "listen/accept/close churn leaked descriptors: {before} -> {after}"
    );

    echo_round_trip(addr, ROUND_TRIP_BOUND).expect("healthy round trip after churn");
    server.finish_quiescent("tcp listen churn");
}

// ─────────────────────────────────────────────────────────────────────────────
// 6. Kill the runtime mid-read
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn tcp_runtime_shutdown_during_pending_read_is_bounded_and_quiescent() {
    if !chaos_enabled("tcp_runtime_shutdown_during_pending_read_is_bounded_and_quiescent") {
        return;
    }
    let server = TcpEchoServer::start(1).expect("tcp echo server");
    let addr = server.addr;

    // Park a read: connect, send nothing, never close. The handler is inside
    // `read_rent` when shutdown starts.
    let mut parked = TcpStream::connect_timeout(&addr, ROUND_TRIP_BOUND).expect("connect");
    parked
        .set_read_timeout(Some(ROUND_TRIP_BOUND))
        .expect("timeout");
    // Give the accept loop a beat to reach `read_rent`.
    std::thread::sleep(Duration::from_millis(100));

    // Graceful window, deliberately small: the contract under test is "the
    // graceful phase spends at most the caller's window, then escalates", not
    // "shutdown completes in that window". A parked read legitimately holds
    // the graceful drain open (that is #53's escalation design), so the bound
    // is the window plus scheduling slack — never a multiple of it.
    let graceful_window = Duration::from_millis(500);
    let started = Instant::now();
    server
        .runtime()
        .shutdown_with_timeout(graceful_window)
        .expect("bounded shutdown with a parked read");
    let elapsed = started.elapsed();
    assert!(
        elapsed < graceful_window * 4,
        "shutdown stretched to {elapsed:?} for a {graceful_window:?} graceful window"
    );

    // The client observes teardown (EOF or reset), never an indefinite hang.
    let mut byte = [0u8; 1];
    let _ = parked.read(&mut byte);
    drop(parked);

    // `finish_quiescent` re-runs shutdown (idempotent) + join + the ledger/fd
    // oracle: the parked read's descriptor lease and buffer must be reclaimed.
    server.finish_quiescent("tcp shutdown with parked read");
}

// ─────────────────────────────────────────────────────────────────────────────
// 7. Shutdown outcome honesty (UX-1)
// ─────────────────────────────────────────────────────────────────────────────

/// UX-1 pin: a shutdown that was given a graceful window must say which of the
/// two things happened.
///
/// History: `shutdown_with_timeout` returned `Ok` in both cases, so
/// `Ok` read as "the runtime shut down within this window" while the workers
/// were in fact still running (the UX-1 evidence measured a 10s window consumed
/// and a second 10s spent in `join`). The ambiguity is now reported by
/// `begin_shutdown_with_timeout`, and this pin holds both halves:
///
/// - **(a) escalation** — a parked `read_rent` legitimately holds the graceful
///   drain open, so the window expires: the outcome must be `Escalated`, not a
///   success value;
/// - **(b) clean exit** — an idle shard exits inside the window: the outcome
///   must be `AllWorkersExited`.
///
/// Together they fail (not hang) if the distinction is removed in either
/// direction; every wait is bounded and both runtimes are owned by guards.
#[test]
fn shutdown_with_timeout_reports_escalation_instead_of_ok() {
    if !chaos_enabled("shutdown_with_timeout_reports_escalation_instead_of_ok") {
        return;
    }
    use rust_miniss::ShutdownOutcome;

    // (a) Escalation: park a read, then give the graceful phase a window far
    // shorter than the drain can possibly take.
    let server = TcpEchoServer::start(1).expect("tcp echo server");
    let addr = server.addr;
    let mut parked = TcpStream::connect_timeout(&addr, ROUND_TRIP_BOUND).expect("connect");
    parked
        .set_read_timeout(Some(ROUND_TRIP_BOUND))
        .expect("read timeout");
    // Let the accept loop reach `read_rent` so the drain really is held open.
    std::thread::sleep(Duration::from_millis(100));
    let graceful_window = Duration::from_millis(200);
    let started = Instant::now();
    let outcome = server
        .runtime()
        .begin_shutdown_with_timeout(graceful_window)
        .expect("shutdown request must be accepted");
    let elapsed = started.elapsed();
    eprintln!(
        "[chaos-witness] shutdown with a parked read: {outcome:?} after {elapsed:?} \
         (window {graceful_window:?})"
    );
    assert_eq!(
        outcome,
        ShutdownOutcome::Escalated,
        "a parked read holds the graceful drain open, so the window must report \
         escalation — an `AllWorkersExited` answer here would mean the outcome is a \
         silent success again (UX-1)"
    );
    assert!(
        elapsed < graceful_window * 4,
        "the graceful window must still bound the call: {elapsed:?} for {graceful_window:?}"
    );
    // The client observes teardown; never an indefinite hang.
    let mut byte = [0u8; 1];
    let _ = parked.read(&mut byte);
    drop(parked);
    server.finish_quiescent("shutdown outcome (escalation)");

    // (b) Clean exit: an idle shard drains inside the window and must report the
    // other half of the distinction.
    let idle = QuiescenceGuard::start(Some(1));
    let idle_outcome = idle
        .runtime()
        .begin_shutdown_with_timeout(Duration::from_secs(5))
        .expect("idle shutdown request");
    assert_eq!(
        idle_outcome,
        ShutdownOutcome::AllWorkersExited,
        "an idle shard exits inside the window, so the outcome must say so — a \
         permanent `Escalated` would be just as uninformative as the old `Ok`"
    );
    idle.finish_quiescent("shutdown outcome (clean)");
}

// ─────────────────────────────────────────────────────────────────────────────
// 8. Perf smoke (catastrophe floor only)
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn tcp_echo_perf_smoke_makes_progress() {
    if !chaos_enabled("tcp_echo_perf_smoke_makes_progress") {
        return;
    }
    let server = TcpEchoServer::start(1).expect("tcp echo server");
    let addr = server.addr;

    // Warm the path (accept + first read on a fresh connection).
    echo_round_trip(addr, ROUND_TRIP_BOUND).expect("warm-up round trip");

    let smoke = PerfSmoke::start("tcp echo round trips", 200);
    for round in 0..200 {
        echo_round_trip(addr, ROUND_TRIP_BOUND)
            .unwrap_or_else(|error| panic!("round {round} failed: {error}"));
    }
    let per_second = smoke.finish();
    // Catastrophe floor: loopback round trips on any healthy backend are
    // thousands per second; 100/s means a stall, not a regression.
    assert_progress_floor("tcp echo", per_second, 100.0);

    server.finish_quiescent("tcp perf smoke");
}

/// Guard against the suite being pointed at a port with no listener (a test
/// assembly bug would otherwise look like a "hang").
#[test]
fn tcp_helpers_are_bounded_on_a_closed_port() {
    if !chaos_enabled("tcp_helpers_are_bounded_on_a_closed_port") {
        return;
    }
    let addr = closed_port();
    let started = Instant::now();
    let error = echo_round_trip(addr, Duration::from_millis(500))
        .expect_err("a closed port must refuse the connection");
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
        ),
        "unexpected connect error kind: {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "connect to a closed port was not bounded"
    );
    // H2 wire helper has the same discipline.
    assert!(H2Wire::connect(addr, Duration::from_millis(500)).is_err());
}
