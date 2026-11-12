//! End-to-end gRPC echo service — server and client in one runnable file.
//!
//! **Not a port**: this example has no Tokio counterpart in
//! `tokio-rs/tokio` (Tokio ships no gRPC example; the canonical Tonic shape is
//! `tonic/examples/src/helloworld`). It is the miniss "write a gRPC service"
//! headline: a real HTTP/2 gRPC server and a real Tonic client, both running
//! on the thread-per-core runtime with **no Tokio runtime anywhere**.
//!
//! What it shows:
//!
//! 1. `MinissGrpcServer::serve` binds one `SO_REUSEPORT` listener **per core**
//!    and calls the service factory once per core *on that core's worker
//!    thread*, so the whole service stack is shard-local by construction.
//! 2. The client is [`MinissGrpcTransport`]: it owns a `!Send` `AsyncTcpStream`
//!    and drives Hyper's HTTP/2 client from the shard that created it, so the
//!    `tonic::client::Grpc` call is admitted with `spawn_local`, not shipped to
//!    another core.
//! 3. The RPC itself is plain Tonic: `tonic::client::Grpc::unary` with the
//!    `ProstCodec` a generated client would use, against the repository's
//!    `echo.Echo` service (`EchoServer` + `DefaultEcho`).
//!
//! Bounded smoke run:
//!
//! ```text
//! cargo run --example grpc_echo_tutorial
//! MINISS_EXAMPLE_REQUESTS=8 MINISS_EXAMPLE_CORES=2 cargo run --example grpc_echo_tutorial
//! ```
//!
//! The client issues a small number of unary calls (from the environment, with
//! a small default), the control plane then drains the server and shuts the
//! runtime down with explicit bounds, so the process always exits.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use crossbeam::channel::{bounded, Receiver, Sender};
use rust_miniss::grpc::{
    DefaultEcho, EchoRequest, EchoResponse, EchoServer, MinissGrpcServer, MinissGrpcTransport,
};
use rust_miniss::{timer, MultiCoreRuntime};

/// Upper bound for the client session, the server drain and the runtime join.
const BOUND: Duration = Duration::from_secs(10);

/// Outcome of one client session, reported to the control plane.
type SessionResult = Result<usize, String>;

/// The concrete codec instantiation Tonic's generated clients use. Naming both
/// message types is what lets `Grpc::unary`'s `Decode` type be inferred.
fn codec() -> tonic::codec::ProstCodec<EchoRequest, EchoResponse> {
    tonic::codec::ProstCodec::default()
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

/// One unary RPC round-trip set, run entirely on the shard that owns the
/// transport.
async fn echo_session(
    runtime: std::sync::Arc<MultiCoreRuntime>,
    addr: SocketAddr,
    requests: usize,
) -> Result<usize, String> {
    let transport = MinissGrpcTransport::connect(&runtime, addr)
        .await
        .map_err(|error| format!("connect: {error}"))?;
    let mut grpc = tonic::client::Grpc::new(transport);
    grpc.ready()
        .await
        .map_err(|error| format!("poll_ready: {error}"))?;

    for index in 0..requests {
        let sent = format!("ping-{index}");
        let response = grpc
            .unary(
                tonic::Request::new(EchoRequest {
                    message: sent.clone(),
                }),
                "/echo.Echo/Echo".parse().expect("static RPC path"),
                codec(),
            )
            .await
            .map_err(|status| format!("unary {index}: {status}"))?;
        let echoed = response.into_inner().message;
        if echoed != sent {
            return Err(format!(
                "echo {index} mismatch: sent {sent:?}, got {echoed:?}"
            ));
        }
    }
    Ok(requests)
}

fn main() -> io::Result<()> {
    let cores = env_usize("MINISS_EXAMPLE_CORES", 1).max(1);
    let requests = env_usize("MINISS_EXAMPLE_REQUESTS", 3).max(1);

    // ── 1. The runtime is created exactly once, at startup ──────────────────
    let runtime = MultiCoreRuntime::new(Some(cores))
        .map_err(|error| io::Error::other(format!("failed to create runtime: {error}")))?;

    // ── 2. Server: one accept loop per core, factory called per core ─────────
    //
    // `serve` blocks the caller for its bounded startup handshake, so it must
    // run on the control plane, never on a worker shard.
    let server = MinissGrpcServer::new(runtime.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .drain_timeout(BOUND)
        .serve(|| tonic::service::Routes::new(EchoServer::new(DefaultEcho)))
        .map_err(|error| io::Error::other(format!("gRPC server failed to start: {error}")))?;
    let addr = server.local_addr();

    // ── 3. Client: a shard task, because the transport is `!Send` ───────────
    let (result_tx, result_rx): (Sender<SessionResult>, Receiver<SessionResult>) = bounded(1);
    let client_runtime = runtime.clone();
    runtime
        .start_on(0, move || async move {
            // The miniss timer wheel bounds the whole session, so a stalled
            // handshake or RPC reports an error instead of parking the shard.
            let outcome = match timer::timeout(BOUND, echo_session(client_runtime, addr, requests))
                .await
            {
                Ok(outcome) => outcome,
                Err(_elapsed) => Err(format!("the gRPC session did not finish within {BOUND:?}")),
            };
            let _ = result_tx.send(outcome);
        })
        .map_err(|error| io::Error::other(format!("failed to start client: {error}")))?;

    let outcome = result_rx.recv_timeout(BOUND * 2).map_err(|error| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("the client task did not report within the bound: {error}"),
        )
    })?;

    // ── 4. Bounded, orderly teardown: drain the server, then the runtime ────
    let drained = server.shutdown_with_timeout(BOUND);
    runtime
        .shutdown_with_timeout(BOUND)
        .map_err(|error| io::Error::other(format!("shutdown failed: {error}")))?;
    runtime
        .join_with_timeout(BOUND)
        .map_err(|error| io::Error::other(format!("join failed: {error}")))?;

    let echoed = outcome.map_err(io::Error::other)?;
    println!("grpc_echo_tutorial: {cores} shard(s) on {addr}, {echoed} unary RPC(s) echoed");
    if !drained {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("the gRPC server did not drain within {BOUND:?}"),
        ));
    }
    Ok(())
}
