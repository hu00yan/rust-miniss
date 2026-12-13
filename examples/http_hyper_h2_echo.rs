//! HTTP/2 (h2c, prior knowledge) echo server on hyper 1.x over the miniss
//! runtime.
//!
//! Same shape as `http_hyper_echo.rs` but every connection is served by
//! `hyper::server::conn::http2::Builder::serve_connection`, which needs two
//! pieces of runtime glue from `src/hyper_rt.rs`:
//! - `MinissHyperExecutor` — hyper/h2 spawn background connection tasks through
//!   it; on a worker shard it uses `spawn_local`, so spawned tasks stay on the
//!   connection's shard (thread-per-core preserved);
//! - `MinissHyperTimer` — h2 keep-alive PING and write-flush timers run on
//!   miniss timer wheels.
//!
//! Connections are plain h2c (no TLS, no h1 upgrade): point an h2-capable
//! client at it with prior knowledge (e.g. `curl --http2-prior-knowledge`,
//! `h2load -m1 --h2`).
//!
//! Usage: `http_hyper_h2_echo [--addr 127.0.0.1:8081] [--cores N]`

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper::{Request, Response};
use rust_miniss::hyper_rt::{
    gate_http2_handshake, handshake_deadline_expired, HandshakeRole, MinissHyperExecutor,
    MinissHyperTimer, DEFAULT_HTTP2_HANDSHAKE_DEADLINE,
};
use rust_miniss::multicore::MultiCoreRuntime;
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

/// Same 22-byte payload as the minimal-framer `http_echo.rs` response.
const RESPONSE_BODY: &[u8] = b"Hello from rust-miniss";

async fn echo_service(_req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let response = Response::builder()
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from_static(RESPONSE_BODY)))
        .expect("static echo response is always valid");
    Ok(response)
}

async fn serve_connection(executor: MinissHyperExecutor, stream: AsyncTcpStream) {
    let mut builder = http2::Builder::new(executor);
    builder.timer(MinissHyperTimer);
    // Bounded handshake (findings #70): gate the connection so an unfinished
    // handshake can be evicted after the deadline instead of pinning the
    // task + descriptor forever. The deadline arm stays pending forever once
    // the verdict lands, so established (incl. idle) connections are never
    // closed by it — keep-alive owns those. Same shape as the production
    // gRPC accept path (`src/grpc.rs`) and the chaos harness replica.
    let (stream, handshake) = gate_http2_handshake(stream, HandshakeRole::Server);
    let conn = builder.serve_connection(stream, service_fn(echo_service));
    futures::pin_mut!(conn);
    tokio::select! {
        result = &mut conn => {
            let _ = result;
        }
        _ = handshake_deadline_expired(&handshake, DEFAULT_HTTP2_HANDSHAKE_DEADLINE) => {
            eprintln!(
                "evicting an unfinished HTTP/2 handshake after {DEFAULT_HTTP2_HANDSHAKE_DEADLINE:?} (handshake deadline, findings #70)"
            );
        }
    }
}

fn main() -> io::Result<()> {
    let mut addr = String::from("127.0.0.1:8081");
    let mut cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" | "-a" => {
                if let Some(v) = args.next() {
                    addr = v;
                }
            }
            "--cores" | "-c" => {
                if let Some(v) = args.next() {
                    cores = v.parse::<usize>().map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("invalid --cores value {v:?}: {e}"),
                        )
                    })?;
                }
            }
            _ => {}
        }
    }

    if cores == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--cores must be greater than zero",
        ));
    }

    let addr: SocketAddr = addr.parse().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid listen address: {e}"),
        )
    })?;

    let runtime = MultiCoreRuntime::new(Some(cores))
        .map_err(|e| io::Error::other(format!("failed to create runtime: {e}")))?;
    let executor = MinissHyperExecutor::new(runtime.clone());

    let (listener_ready_tx, listener_ready_rx) = std::sync::mpsc::channel();
    for core_id in 0..cores {
        let worker_runtime = runtime.clone();
        let executor = executor.clone();
        let listener_ready_tx = listener_ready_tx.clone();
        runtime
            .start_on(core_id, move || async move {
                let mut listener = match AsyncTcpListener::bind_reuse_port(addr) {
                    Ok(listener) => {
                        let _ = listener_ready_tx.send(Ok(core_id));
                        listener
                    }
                    Err(e) => {
                        let _ = listener_ready_tx
                            .send(Err(format!("bind error on core {core_id}: {e}")));
                        eprintln!("bind error on core {core_id}: {e}");
                        return;
                    }
                };

                println!(
                    "rust-miniss http_hyper_h2_echo (hyper http2, h2c) listening on {addr} with {cores} worker cores"
                );
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            // Connection stays on this reuse-port shard for its
                            // whole life; hyper's own background spawns are
                            // pinned to the same shard by MinissHyperExecutor.
                            if let Err(e) =
                                worker_runtime.spawn_local(serve_connection(executor.clone(), stream))
                            {
                                eprintln!("spawn error on core {core_id}: {e}");
                                break;
                            }
                        }
                        Err(e) => {
                            eprintln!("accept error on core {core_id}: {e}");
                            break;
                        }
                    }
                }
            })
            .map_err(|e| io::Error::other(format!("failed to spawn accept loop: {e}")))?;
    }
    drop(listener_ready_tx);

    let mut ready_cores = vec![false; cores];
    for _ in 0..cores {
        match listener_ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(core_id)) => ready_cores[core_id] = true,
            Ok(Err(error)) => {
                let _ = runtime.shutdown();
                return Err(io::Error::new(io::ErrorKind::AddrInUse, error));
            }
            Err(error) => {
                let _ = runtime.shutdown();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out waiting for all worker listeners: {error}"),
                ));
            }
        }
    }
    if ready_cores.iter().any(|ready| !ready) {
        let _ = runtime.shutdown();
        return Err(io::Error::other("duplicate or missing worker listener ack"));
    }

    // Keep a named handle so the executor's Arc<MultiCoreRuntime> is visibly
    // the same runtime (not a second one) for the process lifetime.
    let _keepalive_runtime: Arc<MultiCoreRuntime> = runtime.clone();
    runtime.block_on(futures::future::pending::<()>());
    let _ = runtime.shutdown();
    Ok(())
}
