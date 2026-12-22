//! A small HTTP/1.1 key–value service written as a *user* of rust-miniss.
//!
//! It exercises the shape a real backend service needs:
//!
//! - one `SO_REUSEPORT` listener per worker core, accepted connections served
//!   on the accepting shard with `spawn_local` (no task migration);
//! - shard-local service state: each shard owns its own `Rc<RefCell<Map>>`,
//!   created inside the per-shard factory, with no locks and no atomics;
//! - routes: `GET /healthz`, `GET /stats`, `PUT /kv/<key>`, `GET /kv/<key>`,
//!   `GET /slow?ms=<n>` (sleeps on the shard's timer wheel — handy for
//!   checking that an in-flight request is drained on shutdown);
//! - graceful `SIGTERM`: stop accepting, let in-flight connections finish
//!   within a bounded window, then stop the runtime.
//!
//! Run it, poke it, then `kill -TERM <pid>`:
//!
//! ```text
//! cargo run --example http_kv_service -- --cores 2 --addr 127.0.0.1:8080
//! curl -i -X PUT --data hello http://127.0.0.1:8080/kv/greeting
//! curl -i http://127.0.0.1:8080/kv/greeting
//! curl -i 'http://127.0.0.1:8080/slow?ms=2000' &
//! kill -TERM <pid>   # the slow request still completes, then the process exits
//! ```

use std::cell::RefCell;
use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use rust_miniss::net::AsyncTcpListener;
use rust_miniss::timer;
use rust_miniss::MultiCoreRuntime;
use tokio::sync::{broadcast, watch};

const DRAIN_WINDOW: Duration = Duration::from_secs(5);
const SIGNAL_DRAIN_WINDOW: Duration = Duration::from_secs(10);

type Body = Full<Bytes>;

#[derive(Default)]
struct ShardState {
    kv: HashMap<String, String>,
    requests: u64,
}

fn text(status: u16, body: impl Into<Bytes>) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Full::new(body.into()))
        .expect("static response is valid")
}

async fn handle(
    state: Rc<RefCell<ShardState>>,
    req: Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    state.borrow_mut().requests += 1;
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();

    let response = if method == hyper::Method::GET && path == "/healthz" {
        text(200, "ok\n")
    } else if method == hyper::Method::GET && path == "/stats" {
        let state = state.borrow();
        text(
            200,
            format!("requests={} keys={}\n", state.requests, state.kv.len()),
        )
    } else if method == hyper::Method::PUT && path.starts_with("/kv/") {
        let key = path.trim_start_matches("/kv/").to_string();
        if key.is_empty() {
            text(400, "missing key\n")
        } else {
            let body = match req.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(_) => return Ok(text(400, "unreadable body\n")),
            };
            state
                .borrow_mut()
                .kv
                .insert(key, String::from_utf8_lossy(&body).into_owned());
            text(200, "stored\n")
        }
    } else if method == hyper::Method::GET && path.starts_with("/kv/") {
        let key = path.trim_start_matches("/kv/");
        let value = state.borrow().kv.get(key).cloned();
        match value {
            Some(value) => text(200, value),
            None => text(404, "not found\n"),
        }
    } else if method == hyper::Method::GET && path == "/slow" {
        let ms = query
            .strip_prefix("ms=")
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(1000)
            .min(10_000);
        // The sleep is on the shard's timer wheel; the RefCell borrow above is
        // long released, so other tasks on this shard keep making progress.
        timer::sleep(Duration::from_millis(ms)).await;
        text(200, format!("slept {ms}ms\n"))
    } else {
        text(404, "not found\n")
    };

    Ok(response)
}

/// Control-plane handle to a tiny hand-rolled server loop.
///
/// A user writing an HTTP service today has to write this themselves — the
/// runtime provides an equivalent for gRPC (`MinissGrpcServer`) but not for
/// plain HTTP.
struct ManualHandle {
    stop_tx: broadcast::Sender<()>,
    done_rx: watch::Receiver<()>,
}

impl ManualHandle {
    fn shutdown(&self) {
        let _ = self.stop_tx.send(());
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> bool {
        self.shutdown();
        let deadline = Instant::now() + timeout;
        loop {
            if self.done_rx.has_changed().is_err() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

struct DoneGuard(watch::Sender<()>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

fn env_usize(key: &str, default: usize) -> usize {
    match std::env::var(key) {
        Ok(raw) => raw.parse().unwrap_or_else(|error| {
            eprintln!("ignoring {key}={raw:?} ({error}); using {default}");
            default
        }),
        Err(_) => default,
    }
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut addr = "127.0.0.1:8080".to_string();
    let mut cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" | "-a" => {
                if let Some(value) = args.next() {
                    addr = value;
                }
            }
            "--cores" | "-c" => {
                if let Some(value) = args.next() {
                    cores = value.parse().map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("invalid --cores value {value:?}: {error}"),
                        )
                    })?;
                }
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown argument {other:?}"),
                ))
            }
        }
    }
    if cores == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--cores must be greater than zero",
        ));
    }
    let addr: SocketAddr = addr.parse().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid listen address: {error}"),
        )
    })?;

    let runtime =
        MultiCoreRuntime::new(Some(cores)).map_err(|error| io::Error::other(error.to_string()))?;

    // Resolve port 0 once on the control plane so every shard binds the same
    // concrete port with SO_REUSEPORT.
    let bind_addr = if addr.port() == 0 {
        let probe = AsyncTcpListener::bind_reuse_port(addr)?;
        let resolved = probe.local_addr()?;
        drop(probe);
        resolved
    } else {
        addr
    };

    let (stop_tx, _) = broadcast::channel(1);
    let (done_tx, done_rx) = watch::channel(());
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();

    for core_id in 0..cores {
        let shard_runtime = runtime.clone();
        let stop_tx_shard = stop_tx.clone();
        let mut stop_rx = stop_tx.subscribe();
        let done = DoneGuard(done_tx.clone());
        let shard_done = done_tx.clone();
        let ready_tx = ready_tx.clone();
        runtime
            .start_on(core_id, move || async move {
                let _done = done;
                let mut listener = match AsyncTcpListener::bind_reuse_port(bind_addr) {
                    Ok(listener) => listener,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("core {core_id}: {error}")));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(core_id));

                loop {
                    let mut stop_rx_conn = stop_tx_shard.subscribe();
                    let accepted = tokio::select! {
                        _ = stop_rx.recv() => break,
                        accepted = listener.accept() => accepted,
                    };
                    let stream = match accepted {
                        Ok((stream, _)) => stream,
                        Err(error) => {
                            eprintln!("accept error on core {core_id}: {error}");
                            break;
                        }
                    };
                    let conn_done = DoneGuard(shard_done.clone());
                    let state = Rc::new(RefCell::new(ShardState::default()));
                    let service = service_fn(move |req| handle(state.clone(), req));
                    let spawn = shard_runtime.spawn_local(async move {
                        let _done = conn_done;
                        let conn = http1::Builder::new().serve_connection(stream, service);
                        futures::pin_mut!(conn);
                        tokio::select! {
                            _ = &mut conn => {}
                            _ = stop_rx_conn.recv() => {
                                conn.as_mut().graceful_shutdown();
                                tokio::select! {
                                    _ = &mut conn => {}
                                    _ = timer::sleep(DRAIN_WINDOW) => {}
                                }
                            }
                        }
                    });
                    if let Err(error) = spawn {
                        eprintln!("spawn error on core {core_id}: {error}");
                        break;
                    }
                }
                let _ = stop_tx_shard.send(());
            })
            .map_err(|error| io::Error::other(error.to_string()))?;
    }
    drop(ready_tx);
    // Keep only the per-task DoneGuards: the watch closes when the last one
    // drops. The control-plane sender must go away too, or the drain wait can
    // never observe completion.
    drop(done_tx);

    for _ in 0..cores {
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                let _ = runtime.shutdown();
                return Err(io::Error::other(format!("startup failed: {error}")));
            }
            Err(error) => {
                let _ = runtime.shutdown();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("worker startup timed out: {error}"),
                ));
            }
        }
    }

    let handle = ManualHandle { stop_tx, done_rx };
    let hook_handle = Arc::new(handle);
    let hook = hook_handle.clone();
    runtime.install_graceful_signal_handler(SIGNAL_DRAIN_WINDOW, move || {
        if hook.shutdown_with_timeout(DRAIN_WINDOW) {
            eprintln!("http_kv_service: drained in-flight connections");
        } else {
            eprintln!("http_kv_service: drain window elapsed with connections still open");
        }
    })?;

    println!(
        "http_kv_service listening on {bind_addr} with {cores} worker core(s); send SIGTERM to drain and exit"
    );
    runtime.wait_for_shutdown();
    runtime
        .join_with_timeout(Duration::from_secs(5))
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(())
}
