//! Shared user-space chaos harness for `tests/chaos_harness_{tcp,http,grpc}.rs`.
//!
//! The suite plays the role of hostile *users* of the runtime surface:
//!
//! - it profiles the real servers (`MinissGrpcServer`, the `http_hyper_h2_echo`
//!   shape) running on their own worker threads, over real loopback sockets,
//! - it attacks them with a hand-rolled HTTP/2 wire client
//!   ([`crate::chaos::h2`]) that can truncate handshakes, send garbage, reset
//!   streams and abort TCP connections with RST,
//! - it judges the outcome with the runtime's own oracles — bounded shutdown,
//!   the per-shard resource ledger (`termination_snapshot().all_zero()`), and
//!   the process fd delta — never by "it looked fine".
//!
//! ## Hygiene
//!
//! Every server lives in a guard whose `Drop` performs a *bounded* shutdown and
//! join, so a failing assertion cannot leave a worker thread, listener or
//! client behind. Tests are gated by `MINISS_CHAOS=1` (the
//! `chaos_shard_freeze`/`MINISS_CHAOS_FREEZE` precedent): `just test-regular`
//! compiles and no-ops them, `just chaos` runs them serially.
//!
//! ## Oracle wiring
//!
//! The fd/ledger oracle is *not* re-implemented here: `quiescent` (declared by
//! the including binary as `#[path = "common/quiescent.rs"] mod quiescent;`)
//! owns it. This file only composes it with server lifecycle.
//!
//! ## Architecture note
//!
//! Harness code, not runtime code: the hostile clients run on ordinary test
//! threads, the servers run on miniss shards. No `Arc<Mutex>`/`Arc<RwLock>`, no
//! `tokio::sync::Mutex`, no second async engine, no unbounded channel. The
//! `Arc<AtomicUsize>` counters below are *test instrumentation* read by the
//! test thread and written by handler code (the pattern already used by
//! `chaos_cancellation_storm`); they are never on a production path.

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper::{Request, Response};

use rust_miniss::grpc::{
    Echo, EchoRequest, EchoResponse, EchoServer, MinissGrpcServer, MinissServerHandle,
    ShardConcurrencyLimitLayer,
};
use rust_miniss::hyper_rt::{MinissHyperExecutor, MinissHyperTimer};
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
use rust_miniss::MultiCoreRuntime;

use crate::quiescent::QuiescenceGuard;

// The TCP binary uses only a slice of the h2 attacker; dead items here are
// consumed by `chaos_harness_http`/`chaos_harness_grpc` (repo style: explicit
// per-module `allow(dead_code)`, see `common/probe.rs`).
#[allow(dead_code)]
#[path = "chaos_h2.rs"]
pub mod h2;

/// Upper bound for a single chaos wait (frame, RPC, healthy request).
#[allow(dead_code)] // consumed by the TCP/HTTP suites; the gRPC suite uses its own bounds
pub const BOUND: Duration = Duration::from_secs(20);
/// Upper bound for a drain / shutdown / join.
pub const SHUTDOWN_BOUND: Duration = Duration::from_secs(10);
/// How long a server may take to publish its per-core readiness ack.
#[allow(dead_code)] // consumed by ChaosHttpServer::start (tests/chaos_harness_http.rs)
const STARTUP_BOUND: Duration = Duration::from_secs(10);

/// The 22-byte payload of `examples/http_echo.rs` and
/// `examples/http_hyper_h2_echo.rs`. The `http_hyper_h2_echo` shape is
/// reproduced here (in-process, so the chaos suite owns its lifetime).
#[allow(dead_code)] // consumed by tests/chaos_harness_http.rs
pub const HTTP_ECHO_BODY: &[u8] = b"Hello from rust-miniss";

/// The `MINISS_CHAOS=1` gate. Returns `false` (and says why) when the suite is
/// compiled and run by an ordinary `cargo test`/`just test-regular` pass, which
/// must not open sockets or spawn workers.
pub fn chaos_enabled(scenario: &str) -> bool {
    if std::env::var("MINISS_CHAOS").as_deref() == Ok("1") {
        return true;
    }
    eprintln!("{scenario}: explicit chaos gate only — run `just chaos`");
    false
}

/// `127.0.0.1:0` ("any ephemeral port on loopback") without the
/// `parse::<SocketAddr>()` inference dance at every call site.
pub fn loopback_any() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

/// A loopback address nothing is listening on (bind, learn, drop).
pub fn closed_port() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
    listener.local_addr().expect("probe local addr")
}

/// Runtime + gRPC server guard. `finish_quiescent` applies the full oracle
/// (bounded drain, all-zero termination snapshot, fd delta); `Drop` is the
/// bounded best-effort path for assertion failures.
#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
pub struct ChaosGrpcServer {
    quiescent: Option<QuiescenceGuard>,
    handle: Option<MinissServerHandle>,
    addr: SocketAddr,
}

#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
impl ChaosGrpcServer {
    /// Start `MinissGrpcServer` with `service` on every core.
    ///
    /// `limit` installs [`ShardConcurrencyLimitLayer`] with that per-shard
    /// maximum; `drain` is the server's graceful drain window.
    pub fn start<E>(
        cores: usize,
        drain: Duration,
        limit: Option<usize>,
        service: E,
    ) -> ChaosGrpcServer
    where
        E: Echo + Clone + Send + Sync + 'static,
    {
        let quiescent = QuiescenceGuard::start(Some(cores));
        let runtime = quiescent.runtime().clone();
        let server = MinissGrpcServer::new(runtime, loopback_any()).drain_timeout(drain);
        let handle = match limit {
            Some(max) => {
                let service = service.clone();
                server
                    .serve(move || {
                        tower::ServiceBuilder::new()
                            .layer(ShardConcurrencyLimitLayer::new(max))
                            .service(tonic::service::Routes::new(EchoServer::new(
                                service.clone(),
                            )))
                    })
                    .expect("chaos grpc server (limited) must start")
            }
            None => {
                let service = service.clone();
                server
                    .serve(move || tonic::service::Routes::new(EchoServer::new(service.clone())))
                    .expect("chaos grpc server must start")
            }
        };
        let addr = handle.local_addr();
        assert_ne!(addr.port(), 0, "the server must report its bound port");
        ChaosGrpcServer {
            quiescent: Some(quiescent),
            handle: Some(handle),
            addr,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn runtime(&self) -> &Arc<MultiCoreRuntime> {
        self.quiescent
            .as_ref()
            .expect("chaos server is active")
            .runtime()
    }

    pub fn handle(&self) -> &MinissServerHandle {
        self.handle.as_ref().expect("chaos server is active")
    }

    /// Bounded drain, then the full quiescence oracle.
    pub fn finish_quiescent(mut self, context: &'static str) {
        if let Some(handle) = self.handle.take() {
            let drained = handle.shutdown_with_timeout(SHUTDOWN_BOUND);
            assert!(
                drained,
                "{context}: server did not drain within {SHUTDOWN_BOUND:?}"
            );
        }
        self.quiescent
            .take()
            .expect("chaos server is active")
            .finish_quiescent(context);
    }
}

#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
impl Drop for ChaosGrpcServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.shutdown_with_timeout(SHUTDOWN_BOUND);
        }
        // QuiescenceGuard::Drop performs the bounded shutdown + join.
    }
}

/// The `examples/http_hyper_h2_echo.rs` server shape, in-process.
///
/// It has no graceful handle (the example only stops on runtime shutdown), so
/// the chaos actions against it are *runtime* shutdown — which is exactly the
/// "kill the server mid-request" fault at user level.
#[allow(dead_code)] // consumed by tests/chaos_harness_http.rs
pub struct ChaosHttpServer {
    quiescent: Option<QuiescenceGuard>,
    addr: SocketAddr,
}

#[allow(dead_code)] // consumed by tests/chaos_harness_http.rs
impl ChaosHttpServer {
    /// Start the echo server with the production handshake deadline
    /// ([`rust_miniss::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE`]).
    pub fn start(cores: usize) -> io::Result<ChaosHttpServer> {
        Self::start_with_handshake_deadline(
            cores,
            rust_miniss::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE,
        )
    }

    /// Start the echo server with an explicit server-side HTTP/2 handshake
    /// deadline, so a scenario can pin the eviction without waiting out the
    /// production window.
    pub fn start_with_handshake_deadline(
        cores: usize,
        handshake_deadline: Duration,
    ) -> io::Result<ChaosHttpServer> {
        let quiescent = QuiescenceGuard::start(Some(cores));
        let runtime = quiescent.runtime().clone();

        // Resolve the ephemeral port once on the control plane and hand the
        // prebound listener to core 0, exactly like `MinissGrpcServer::serve`
        // does, so every REUSEPORT shard joins the same concrete port.
        let mut prebound_listener = Some(AsyncTcpListener::bind_reuse_port(loopback_any())?);
        let addr = prebound_listener
            .as_ref()
            .expect("prebound listener")
            .local_addr()?;

        let executor = MinissHyperExecutor::new(runtime.clone());
        let (ready_tx, ready_rx) = mpsc::channel();
        for core_id in 0..cores {
            let worker_runtime = runtime.clone();
            let executor = executor.clone();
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
                    if ready_tx.send(Ok(core_id)).is_err() {
                        return;
                    }
                    while let Ok((stream, _)) = listener.accept().await {
                        if worker_runtime
                            .spawn_local(serve_http_connection(
                                executor.clone(),
                                stream,
                                handshake_deadline,
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .map_err(|error| {
                    io::Error::other(format!("failed to start accept loop: {error}"))
                })?;
        }
        // One ack per core, bounded: a wedged bind must fail the scenario, not
        // hang the test thread.
        let deadline = Instant::now() + STARTUP_BOUND;
        for _ in 0..cores {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match ready_rx.recv_timeout(remaining) {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => return Err(io::Error::other(error)),
                Err(error) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("http worker startup timed out: {error}"),
                    ))
                }
            }
        }

        Ok(ChaosHttpServer {
            quiescent: Some(quiescent),
            addr,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn runtime(&self) -> &Arc<MultiCoreRuntime> {
        self.quiescent
            .as_ref()
            .expect("chaos http server is active")
            .runtime()
    }

    /// Kill the server the way a hostile operator would: runtime shutdown with
    /// an explicit graceful window (then escalation), then the full quiescence
    /// oracle. Returns the graceful-phase latency so a scenario can assert it
    /// stays inside its window.
    pub fn kill_and_finish_quiescent(
        mut self,
        context: &'static str,
        graceful_window: Duration,
    ) -> Duration {
        let runtime = self
            .quiescent
            .as_ref()
            .expect("chaos http server is active")
            .runtime()
            .clone();
        let start = Instant::now();
        runtime
            .shutdown_with_timeout(graceful_window)
            .unwrap_or_else(|error| panic!("{context}: bounded shutdown failed: {error}"));
        let elapsed = start.elapsed();
        self.quiescent
            .take()
            .expect("chaos http server is active")
            .finish_quiescent(context);
        elapsed
    }
}

#[allow(dead_code)] // consumed by tests/chaos_harness_http.rs
async fn echo_service(_req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    Ok(Response::builder()
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from_static(HTTP_ECHO_BODY)))
        .expect("static echo response is always valid"))
}

/// The `examples/http_hyper_h2_echo.rs` connection shape, plus the production
/// handshake seam: the client's mandatory first frame is observed and an
/// unfinished handshake is closed when `handshake_deadline` elapses (findings
/// #70 — keep-alive cannot bound a connection that never finished its
/// handshake).
#[allow(dead_code)] // consumed by tests/chaos_harness_http.rs
async fn serve_http_connection(
    executor: MinissHyperExecutor,
    stream: AsyncTcpStream,
    handshake_deadline: Duration,
) {
    let mut builder = http2::Builder::new(executor);
    builder.timer(MinissHyperTimer);
    let (stream, handshake) = rust_miniss::hyper_rt::gate_http2_handshake(
        stream,
        rust_miniss::hyper_rt::HandshakeRole::Server,
    );
    let conn = builder.serve_connection(stream, service_fn(echo_service));
    tokio::pin!(conn);
    tokio::select! {
        result = &mut conn => {
            let _ = result;
        }
        // Pending forever once the handshake completed: this evicts unfinished
        // handshakes only, never an established-but-idle connection.
        _ = rust_miniss::hyper_rt::handshake_deadline_expired(&handshake, handshake_deadline) => {
            eprintln!(
                "[chaos-observation] evicting an unfinished HTTP/2 handshake after                  {handshake_deadline:?} (handshake deadline, findings #70)"
            );
        }
    }
}

/// Handler entry guard: tracks in-flight/peak concurrency and completed count
/// so the limiter's promises can be checked from the test thread.
#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
struct InflightGuard {
    echo: InstrumentedEcho,
}

#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
impl InflightGuard {
    fn enter(echo: InstrumentedEcho) -> Self {
        echo.entered.fetch_add(1, Ordering::AcqRel);
        let now = echo.inflight.fetch_add(1, Ordering::AcqRel) + 1;
        echo.peak.fetch_max(now, Ordering::AcqRel);
        Self { echo }
    }
}

#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.echo.inflight.fetch_sub(1, Ordering::AcqRel);
        self.echo.completed.fetch_add(1, Ordering::AcqRel);
    }
}

/// Echo handler with an optional in-handler delay, instrumented from the test
/// side. `delay` makes the request hold its shard concurrency permit long
/// enough for a flood to queue behind it.
#[derive(Clone)]
#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
pub struct InstrumentedEcho {
    pub entered: Arc<AtomicUsize>,
    pub inflight: Arc<AtomicUsize>,
    pub peak: Arc<AtomicUsize>,
    pub completed: Arc<AtomicUsize>,
    delay: Duration,
}

#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
impl InstrumentedEcho {
    pub fn new(delay: Duration) -> Self {
        Self {
            entered: Arc::new(AtomicUsize::new(0)),
            inflight: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(AtomicUsize::new(0)),
            delay,
        }
    }

    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Acquire)
    }

    pub fn inflight(&self) -> usize {
        self.inflight.load(Ordering::Acquire)
    }

    pub fn completed(&self) -> usize {
        self.completed.load(Ordering::Acquire)
    }

    pub fn entered(&self) -> usize {
        self.entered.load(Ordering::Acquire)
    }
}

#[allow(dead_code)] // consumed by tests/chaos_harness_grpc.rs
impl Echo for InstrumentedEcho {
    async fn echo(
        &self,
        request: tonic::Request<EchoRequest>,
    ) -> Result<tonic::Response<EchoResponse>, tonic::Status> {
        let _inflight = InflightGuard::enter(self.clone());
        if !self.delay.is_zero() {
            rust_miniss::timer::sleep(self.delay).await;
        }
        let message = request.into_inner().message;
        Ok(tonic::Response::new(EchoResponse { message }))
    }
}

/// Fixed-workload timing helper.
///
/// Honesty note (DECISION_LOG 2026-10-17 bench-smoke row, AGENTS.md
/// `just bench-smoke`): a short same-host fixed workload is a ±40% instrument.
/// It can only support a *catastrophe* verdict ("the server still makes
/// progress at a plausible order of magnitude"), never a ±5% regression claim.
/// Chaos scenarios therefore record the number and assert a floor that is an
/// order of magnitude below any healthy run.
#[allow(dead_code)] // consumed by every chaos binary; unused in some
pub struct PerfSmoke {
    label: &'static str,
    operations: usize,
    started: Instant,
}

#[allow(dead_code)] // consumed by every chaos binary; unused in some
impl PerfSmoke {
    pub fn start(label: &'static str, operations: usize) -> Self {
        Self {
            label,
            operations,
            started: Instant::now(),
        }
    }

    /// Record and return operations/second.
    pub fn finish(self) -> f64 {
        let elapsed = self.started.elapsed();
        let per_second = self.operations as f64 / elapsed.as_secs_f64();
        eprintln!(
            "[chaos-perf] {}: {} ops in {:?} = {:.0} ops/s (±40% instrument class; \
             catastrophe floor only — not a regression claim)",
            self.label, self.operations, elapsed, per_second
        );
        per_second
    }
}

/// Assert only the catastrophe floor documented on [`PerfSmoke`].
#[allow(dead_code)] // consumed by every chaos binary; unused in some
pub fn assert_progress_floor(label: &str, per_second: f64, floor: f64) {
    assert!(
        per_second >= floor,
        "{label}: {per_second:.0} ops/s is below the catastrophe floor {floor:.0} ops/s — \
         the server is stalled, not merely slower (this is a ±40% instrument; never read \
         it as a regression percentage)"
    );
}

/// Open fd count of this process, used by the churn scenario to watch for
/// growth *while* the runtime is alive (the end-state oracle is the ledger).
#[allow(unused_imports)] // the gRPC binary uses the ledger oracle instead
pub use crate::quiescent::open_fd_count;
