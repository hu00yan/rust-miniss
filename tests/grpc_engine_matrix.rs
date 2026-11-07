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

use rust_miniss::grpc::{DefaultEcho, EchoRequest, EchoResponse, EchoServer, Server};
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
        // Settle long enough for any per-timer fallback thread (finding S3)
        // to have exited before the count.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            linux_thread_count(),
            threads_before,
            "thread count changed during server operation: per-future thread spawn? (finding S3)"
        );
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
        .spawn_on(0, async move {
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
        .spawn_on(0, async move {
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
