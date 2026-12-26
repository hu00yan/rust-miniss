//! A small HTTP/1.1 key–value service written as a *user* of rust-miniss.
//!
//! It exercises the shape a real backend service needs:
//!
//! - one `SO_REUSEPORT` listener per worker core, accepted connections served
//!   on the accepting shard with `spawn_local` (no task migration) — the
//!   runtime owns that loop through [`HttpServer`];
//! - shard-local service state: each shard owns its own `Rc<RefCell<Map>>`,
//!   created inside the per-shard factory, with no locks and no atomics (so a
//!   key written on one shard is only visible to connections that land on that
//!   shard; use `--cores 1` for the curl demo below);
//! - routes: `GET /healthz`, `GET /stats`, `PUT /kv/<key>`, `GET /kv/<key>`,
//!   `GET /slow?ms=<n>` (sleeps on the shard's timer wheel — handy for
//!   checking that an in-flight request is drained on shutdown);
//! - graceful `SIGTERM`: stop accepting, let in-flight connections finish
//!   within a bounded window, then stop the runtime.
//!
//! Run it, poke it, then `kill -TERM <pid>`:
//!
//! ```text
//! cargo run --example http_kv_service -- --cores 1 --addr 127.0.0.1:8080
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
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use rust_miniss::timer;
use rust_miniss::{HttpServer, MultiCoreRuntime};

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

    // `HttpServer` owns the per-shard accept loops, the startup handshake,
    // port-0 resolution and the bounded drain; the factory runs once per shard
    // on that shard's thread, so the map it creates is shard-local.
    let server = HttpServer::new(runtime.clone(), addr)
        .drain_timeout(DRAIN_WINDOW)
        .serve(move || {
            let state = Rc::new(RefCell::new(ShardState::default()));
            service_fn(move |req| handle(state.clone(), req))
        })?;
    let addr = server.local_addr();
    let server = Arc::new(server);

    // The hook runs with every worker still serving, so the server handle
    // actually drains in-flight connections before the runtime stops.
    let hook = Arc::clone(&server);
    runtime.install_graceful_signal_handler(SIGNAL_DRAIN_WINDOW, move || {
        if hook.shutdown_with_timeout(DRAIN_WINDOW) {
            eprintln!("http_kv_service: drained in-flight connections");
        } else {
            eprintln!("http_kv_service: drain window elapsed with connections still open");
        }
    })?;

    println!(
        "http_kv_service listening on {addr} with {cores} worker core(s); send SIGTERM to drain and exit"
    );
    runtime.wait_for_shutdown();
    runtime
        .join_with_timeout(Duration::from_secs(5))
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(())
}
