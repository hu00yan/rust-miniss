//! gRPC facade evidence on the miniss engine itself.
//!
//! `tokio_compat_ux_test.rs` proves the drop-in facade works while a Tokio
//! runtime exists in-process. These tests pin the server-side semantics that
//! must hold on the miniss engine regardless of the ambient runtime:
//!
//! - `shutdown_with_timeout` returns only after every worker accept loop has
//!   exited (drained) and reports whether it drained (finding C4).
//! - `Server::serve` resolves once the server stops instead of hanging
//!   forever (finding C3).
//! - `MultiCoreRuntime::block_on` called from a worker shard fails loudly
//!   instead of silently deadlocking the shard event loop (finding S2).

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rust_miniss::grpc::{DefaultEcho, Echo, EchoRequest, EchoResponse, EchoServer, Server};
use rust_miniss::MultiCoreRuntime;

/// Hand-written tonic client for the `echo.Echo` service (same shape as the
/// generated client: `Grpc<Channel>` + `ProstCodec`).
#[derive(Clone)]
struct EchoClient {
    inner: tonic::client::Grpc<tonic::transport::Channel>,
}

impl EchoClient {
    async fn connect<D>(dst: D) -> Result<Self, tonic::transport::Error>
    where
        D: TryInto<tonic::transport::Endpoint>,
        D::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let conn = tonic::transport::Endpoint::new(dst)?.connect().await?;
        Ok(Self {
            inner: tonic::client::Grpc::new(conn),
        })
    }

    #[allow(clippy::result_large_err)]
    async fn echo(&mut self, message: &str) -> Result<String, tonic::Status> {
        self.inner
            .ready()
            .await
            .map_err(|e| tonic::Status::unknown(e.to_string()))?;
        let codec = tonic::codec::ProstCodec::default();
        let path = http::uri::PathAndQuery::from_static("/echo.Echo/Echo");
        let response: tonic::Response<EchoResponse> = self
            .inner
            .unary(
                tonic::Request::new(EchoRequest {
                    message: message.to_string(),
                }),
                path,
                codec,
            )
            .await?;
        Ok(response.into_inner().message)
    }
}

/// A free loopback address (bind `:0`, read the port, drop the listener).
fn free_addr() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind :0")
        .local_addr()
        .expect("local addr")
}

/// Echo service whose handler sleeps far beyond every window in the tests,
/// using the miniss-native timer (shard timer wheel, no Tokio timer).
#[derive(Clone)]
struct SlowEcho;

impl Echo for SlowEcho {
    async fn echo(
        &self,
        request: tonic::Request<EchoRequest>,
    ) -> Result<tonic::Response<EchoResponse>, tonic::Status> {
        if request.into_inner().message == "slow" {
            rust_miniss::timer::sleep(Duration::from_secs(3)).await;
        }
        Ok(tonic::Response::new(EchoResponse {
            message: "done".to_string(),
        }))
    }
}

#[cfg(target_os = "linux")]
fn linux_thread_count() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("procfs available")
        .count()
}

#[tokio::test]
async fn engine_serve_handle_unary_rpc_and_shutdown_with_timeout_drains() {
    // `MultiCoreRuntime::new` already returns `Arc<MultiCoreRuntime>`.
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    let handle = Server::builder()
        .with_runtime(runtime.clone())
        // Small drain window: the drain waits for in-flight connections (by
        // design, matching tonic's graceful shutdown), so an idle-but-open
        // client connection would otherwise hold the drain for the whole
        // default window.
        .drain_timeout(Duration::from_millis(200))
        .add_service(EchoServer::new(DefaultEcho))
        .serve_handle(free_addr())
        .expect("server failed to start");
    let bound = handle.local_addr();

    let mut client = EchoClient::connect(format!("http://{bound}"))
        .await
        .expect("client connect failed");
    let reply = client.echo("engine").await.expect("unary rpc failed");
    assert_eq!(reply, "engine");

    // Release the client connection before shutting down: the drain waits for
    // in-flight connections to finish (by design, matching tonic's graceful
    // shutdown), and an open idle connection would hold the drain until the
    // drain timeout.
    drop(client);

    // Steady state: measure threads only after the server and the client
    // connection are fully established.
    #[cfg(target_os = "linux")]
    let threads_before = linux_thread_count();

    // Bounded drain: returns true only after every worker accept loop exited.
    let drained = handle.shutdown_with_timeout(Duration::from_secs(2));
    assert!(
        drained,
        "shutdown_with_timeout must report drained for an idle server"
    );

    // Idempotent: a second wait after a completed drain stays `true`.
    assert!(handle.shutdown_with_timeout(Duration::from_secs(1)));

    // Drained means drained: a fresh connection attempt must be refused.
    assert!(
        tokio::net::TcpStream::connect(bound).await.is_err(),
        "listener must be closed after a drained shutdown"
    );

    #[cfg(target_os = "linux")]
    {
        // Observation only, never a verdict: the process thread count is
        // process-global, so under parallel execution siblings' runtimes
        // (and the tokio drivers other tests spawn) inflate it and no
        // per-test baseline can attribute growth to this runtime — same
        // reason the fd count was demoted in `tests/common/quiescent.rs`
        // (precedent `e1eaae9`). Measured VM reds before the demotion:
        // io_uring full-target 17 -> 25, epoll filtered group 15 -> 41,
        // backend-independent, and the same test green single-run.
        // The attributable verdicts are already asserted above and below:
        // `shutdown_with_timeout` drained, the listener refuses connects,
        // and `runtime.join()` succeeds (every worker thread exited).
        // Finding S3's question (a per-future fallback thread would
        // outlive that join) is answered by the join, not by this count.
        std::thread::sleep(Duration::from_millis(300));
        let after = linux_thread_count();
        if after != threads_before {
            eprintln!(
                "engine_serve_handle: process thread observation {threads_before} -> {after} \
                 (process-global, not attributed; drained + join above are the oracle)"
            );
        }
    }

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("runtime shutdown");
    runtime.join().expect("runtime join");
}

#[test]
fn engine_serve_returns_after_runtime_shutdown() {
    // `MultiCoreRuntime::new` already returns `Arc<MultiCoreRuntime>`.
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let addr = free_addr();
    let (result_tx, result_rx) = std::sync::mpsc::channel();

    let server_runtime = runtime.clone();
    std::thread::spawn(move || {
        let tokio_rt = tokio::runtime::Builder::new_current_thread() // arch-audit: allow — test-only driver for the serve() future; no miniss runtime is created here
            .enable_all()
            .build()
            .expect("tokio driver for the serve future");
        let rt = server_runtime;
        let result = tokio_rt.block_on(async move {
            // arch-audit: allow — test driver thread (control plane), not a shard
            Server::builder()
                .with_runtime(rt)
                .add_service(EchoServer::new(DefaultEcho))
                .serve(addr)
                .await
        });
        let _ = result_tx.send(result);
    });

    // Bounded readiness: the accept loops are up once a raw TCP connect
    // succeeds.
    let mut ready = false;
    for _ in 0..100 {
        if TcpStream::connect(addr).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ready, "server did not become ready within 5s");

    // Force-escalating runtime shutdown makes workers drop their remaining
    // futures (the accept loops); the per-worker DoneGuards fire and serve()
    // must resolve instead of hanging forever (C3).
    runtime
        .shutdown_with_timeout(Duration::from_millis(300))
        .expect("runtime shutdown");

    let result = result_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("serve() did not return after runtime shutdown (C3 regression)");
    result.expect("serve() should return Ok once the server stopped");
    runtime.join().expect("runtime join");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_serve_with_shutdown_returns_after_drain() {
    // `MultiCoreRuntime::new` already returns `Arc<MultiCoreRuntime>`.
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let addr = free_addr();
    let (signal_tx, signal_rx) = tokio::sync::oneshot::channel::<()>();

    let server_runtime = runtime.clone();
    let server_task = tokio::spawn(async move {
        Server::builder()
            .with_runtime(server_runtime)
            .drain_timeout(Duration::from_secs(2))
            .add_service(EchoServer::new(DefaultEcho))
            .serve_with_shutdown(addr, async move {
                let _ = signal_rx.await;
            })
            .await
    });

    // Bounded readiness.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("server did not become ready within 5s");

    signal_tx.send(()).expect("server already gone");

    // serve_with_shutdown must not return until the drain completed (C4):
    // after it resolves, the listeners are gone.
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("serve_with_shutdown did not return after the signal (C4 regression)")
        .expect("server task panicked")
        .expect("serve_with_shutdown returned an error");

    assert!(
        tokio::net::TcpStream::connect(addr).await.is_err(),
        "listener must be closed once serve_with_shutdown returned (drained)"
    );

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("runtime shutdown");
    runtime.join().expect("runtime join");
}

#[test]
fn block_on_from_worker_shard_panics_and_shard_survives() {
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();

    // The executor isolates task panics with catch_unwind, but the global
    // panic hook still fires — capture the message through a channel. The
    // hook swap is safe because `just test-regular` runs with
    // --test-threads=1.
    let (panic_tx, panic_rx) = std::sync::mpsc::channel::<String>();
    type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;
    struct RestoreHook(Option<PanicHook>);
    impl Drop for RestoreHook {
        fn drop(&mut self) {
            if let Some(prev) = self.0.take() {
                std::panic::set_hook(prev);
            }
        }
    }
    let _restore = RestoreHook(Some(std::panic::take_hook()));
    std::panic::set_hook(Box::new(move |info| {
        let _ = panic_tx.send(info.to_string());
    }));

    let rt = runtime.clone();
    runtime
        .start_on(0, move || async move {
            // Must panic inside the task instead of blocking the shard loop.
            rt.block_on(async {});
        })
        .expect("spawn failed");

    let msg = panic_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("block_on from a worker shard must fail loudly instead of silently blocking the shard (S2 regression)");
    assert!(
        msg.contains("worker shard"),
        "unexpected panic message: {msg}"
    );

    // The shard survives the caught panic: a follow-up task runs.
    let alive = Arc::new(AtomicBool::new(false));
    let alive_in_task = alive.clone();
    runtime
        .start_on(0, move || async move {
            alive_in_task.store(true, Ordering::Relaxed);
        })
        .expect("spawn failed");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !alive.load(Ordering::Relaxed) {
        assert!(
            Instant::now() < deadline,
            "shard did not recover after the guarded panic"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("runtime shutdown");
    runtime.join().expect("runtime join");
}

/// `MinissTimeout::new` with a real deadline must fire `Timeout` when the
/// inner future never resolves — this is the wall-clock leg; it lives here
/// (Tier 2) because Tier 1 forbids sleep/wall-clock tests in `--lib`.
#[tokio::test]
async fn miniss_timeout_some_maps_to_timeout_error() {
    struct Pending;
    impl tower_service::Service<&'static str> for Pending {
        type Response = String;
        type Error = std::convert::Infallible;
        type Future = std::future::Pending<Result<String, std::convert::Infallible>>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: &'static str) -> Self::Future {
            std::future::pending()
        }
    }

    let mut svc = rust_miniss::grpc::MinissTimeout::new(Pending, Duration::from_millis(20));
    assert!(
        futures::future::poll_fn(|cx| tower_service::Service::poll_ready(&mut svc, cx))
            .await
            .is_ok()
    );
    match tower_service::Service::call(&mut svc, "x").await {
        Err(rust_miniss::grpc::MinissTimeoutError::Timeout) => {}
        other => panic!("expected MinissTimeoutError::Timeout, got {other:?}"),
    }
}

#[tokio::test]
async fn shutdown_with_timeout_reports_undrained_while_request_in_flight() {
    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    let handle = Server::builder()
        .with_runtime(runtime.clone())
        .drain_timeout(Duration::from_secs(2))
        .add_service(EchoServer::new(SlowEcho))
        .serve_handle(free_addr())
        .expect("server failed to start");
    let bound = handle.local_addr();

    let mut client = EchoClient::connect(format!("http://{bound}"))
        .await
        .expect("client connect failed");

    // Fire an RPC whose handler sleeps far beyond every window below; the
    // request is in flight while shutdown starts.
    let inflight = tokio::spawn(async move { client.echo("slow").await });
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Short wait: the in-flight request outlives the deadline, so the drain
    // cannot have completed — the bool must report that. Pins the `false`
    // path (adversarial-review mutation M1 survived without this).
    let undrained = handle.shutdown_with_timeout(Duration::from_millis(300));
    assert!(
        !undrained,
        "drain must report false while an in-flight request is still draining"
    );

    // The connection task force-closes its connection at the drain window;
    // workers then exit and a longer wait reports drained. Pins the conn-side
    // bounded graceful shutdown (review R2).
    let drained = handle.shutdown_with_timeout(Duration::from_secs(5));
    assert!(
        drained,
        "conn force-close at the drain window must let workers exit and drain"
    );

    assert!(
        tokio::net::TcpStream::connect(bound).await.is_err(),
        "listener must be closed after a drained shutdown"
    );

    let _ = tokio::time::timeout(Duration::from_secs(2), inflight).await;

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("runtime shutdown");
    runtime.join().expect("runtime join");
}

/// The handler runs in a Hyper child task, not the connection driver.
/// Completion must include destruction of this pending handler future.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_shutdown_waits_for_inflight_handler_drop() {
    #[derive(Clone)]
    struct PendingEcho {
        entered: std::sync::mpsc::SyncSender<()>,
        dropped: std::sync::mpsc::SyncSender<()>,
    }
    struct HandlerDrop(std::sync::mpsc::SyncSender<()>);
    impl Drop for HandlerDrop {
        fn drop(&mut self) {
            let _ = self.0.try_send(());
        }
    }
    impl Echo for PendingEcho {
        async fn echo(
            &self,
            _: tonic::Request<EchoRequest>,
        ) -> Result<tonic::Response<EchoResponse>, tonic::Status> {
            let _guard = HandlerDrop(self.dropped.clone());
            self.entered.try_send(()).unwrap();
            std::future::pending().await
        }
    }
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (dropped_tx, dropped_rx) = std::sync::mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let addr = free_addr();
    let rt = runtime.clone();
    let server = tokio::spawn(async move {
        Server::builder()
            .with_runtime(rt)
            .drain_timeout(Duration::from_millis(40))
            .add_service(EchoServer::new(PendingEcho {
                entered: entered_tx,
                dropped: dropped_tx,
            }))
            .serve_with_shutdown(addr, async {
                let _ = stop_rx.await;
            })
            .await
    });
    let mut client = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(client) = EchoClient::connect(format!("http://{addr}")).await {
                break client;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let request = tokio::spawn(async move { client.echo("pending").await });
    let entered = entered_rx.recv_timeout(Duration::from_secs(2));
    let _ = stop_tx.send(());
    let stopped = tokio::time::timeout(Duration::from_secs(3), server).await;
    // Capture the oracle BEFORE runtime cleanup can mask leaked Hyper children.
    let handler_dropped_before_completion = dropped_rx.try_recv().is_ok();
    request.abort();
    let _ = request.await;
    runtime
        .shutdown_with_timeout(Duration::from_secs(1))
        .unwrap();
    runtime.join().unwrap();
    assert!(entered.is_ok(), "handler never started");
    stopped.expect("server completion hung").unwrap().unwrap();
    assert!(
        handler_dropped_before_completion,
        "server reported completion with a live handler future"
    );
}

/// A fatal accept error on one shard terminates that shard's accept loop AND
/// stops the sibling shards' accept loops, so the server's completion watch
/// closes without any shutdown signal (findings #61).
///
/// Shard 1 gets a socket that is bound but never put into listen state, so its
/// `accept(2)` fails with `EINVAL` — non-transient for the gRPC accept loop —
/// while shard 0 has a healthy listener that is idle (no connections). Nothing
/// calls `shutdown`: the watch closing proves the fatal exit broadcast reached
/// shard 0 and stopped its loop. Without the sibling stop, shard 0 stays in
/// its idle accept forever and the bounded wait below fails by name.
///
/// Mutation check (performed then reverted): deleting the
/// `stop_tx_core.send(())` broadcast makes this test fail at the bound.
#[test]
fn fatal_accept_error_on_one_shard_stops_the_siblings() {
    let runtime = MultiCoreRuntime::new(Some(2)).expect("two worker cores");

    let good =
        rust_miniss::net::AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .expect("bind the healthy shard listener");
    let addr = good.local_addr().expect("healthy listener local_addr");
    let broken = rust_miniss::net::AsyncTcpListener::from_std(bound_but_not_listening())
        .expect("adopt the not-listening socket");

    let server = rust_miniss::grpc::MinissGrpcServer::new(runtime.clone(), addr);
    let handle = server
        .serve_with_listeners(vec![good, broken], || {
            tonic::service::Routes::new(EchoServer::new(DefaultEcho))
        })
        .expect("serve_with_listeners");

    // No shutdown signal: the fatal accept on shard 1 must stop shard 0 by
    // itself, after which every DoneGuard drops and the watch closes.
    let stopped = runtime.block_on(async {
        rust_miniss::timer::timeout(Duration::from_secs(5), handle.wait_stopped()).await
    });
    assert!(
        stopped.is_ok(),
        "a fatal accept error on one shard did not stop the sibling shard's accept loop \
         within 5 s (findings #61)"
    );

    // The drain is complete and the handle still reports it.
    assert!(handle.shutdown_with_timeout(Duration::from_secs(1)));

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("runtime shutdown");
    runtime.join().expect("runtime join");
}

/// A TCP socket bound to an ephemeral loopback port but never put into listen
/// state: `accept(2)` on it fails with `EINVAL` on both Linux and macOS.
fn bound_but_not_listening() -> TcpListener {
    use std::os::fd::FromRawFd;
    // SAFETY: a fresh AF_INET/SOCK_STREAM socket owned by this function until
    // it is handed to the returned `TcpListener`.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    assert!(
        fd >= 0,
        "socket(2) failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `sockaddr_in` is a plain C struct of integers; zero is its
    // documented initial state for `bind` after the family/addr/port fields
    // are filled in below.
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
    sin.sin_port = 0;
    // SAFETY: `sin` is a valid initialized `sockaddr_in` and `fd` is a live
    // socket descriptor; the address only needs to be readable for the call.
    let rc = unsafe {
        libc::bind(
            fd,
            &sin as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    assert_eq!(rc, 0, "bind(2) failed: {}", std::io::Error::last_os_error());
    // SAFETY: `fd` is live and not owned anywhere else.
    unsafe { TcpListener::from_raw_fd(fd) }
}
