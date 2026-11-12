//! TCP echo server — a thread-per-core port of Tokio's `examples/echo.rs`.
//!
//! Adapted from the Tokio project (tokio-rs/tokio), MIT License,
//! original: <https://github.com/tokio-rs/tokio/blob/master/examples/echo.rs>
//! Copyright (c) Tokio Contributors. This file is a derivative work: the
//! per-connection read/write loop is Tokio's; the runtime construction, the
//! per-shard accept loop, the shard-local state and the bounded smoke harness
//! are miniss-specific. See `docs/TUTORIAL.md` ("License and attribution") for
//! the notice and `docs/TUTORIAL.md` ("1. TCP echo") for the diff table.
//!
//! What the port demonstrates:
//!
//! 1. The runtime is created **once** at process startup
//!    (`MultiCoreRuntime::new`), never inside a handler. Tokio's example calls
//!    `#[tokio::main]`, which builds a multi-threaded runtime with a
//!    work-stealing scheduler; here the same one-call shape builds one
//!    single-threaded executor per physical core and never migrates a task.
//! 2. Every shard owns its own `SO_REUSEPORT` listener, so connection
//!    ownership is decided by the kernel at `accept` time and the connection
//!    stays on that shard for its whole life (AGENTS.md MUST #7).
//! 3. The connection body is ordinary `tokio::io` code:
//!    `AsyncReadExt::read` / `AsyncWriteExt::write_all` are implemented
//!    natively on [`rust_miniss::net::AsyncTcpStream`] (`src/compat.rs`), so
//!    there is no `.compat()` wrapper and no adapter type.
//! 4. Nothing is shared between shards: `served` is a plain `usize` owned by
//!    the accept loop that incremented it.
//!
//! Bounded smoke run (the form CI uses):
//!
//! ```text
//! cargo run --example tokio_echo
//! MINISS_EXAMPLE_REQUESTS=8 MINISS_EXAMPLE_CORES=2 cargo run --example tokio_echo
//! ```
//!
//! The example serves a small number of requests from an in-process client and
//! then exits: every wait is bounded by the miniss timer wheel, and the
//! control plane always runs `shutdown_with_timeout` + `join_with_timeout`
//! before returning, so it cannot leave worker threads behind.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use crossbeam::channel::{bounded, Receiver, Sender};
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
use rust_miniss::{timer, MultiCoreRuntime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Upper bound for one wait in this example (startup ack, one echo round-trip,
/// one shutdown phase).
const BOUND: Duration = Duration::from_secs(5);

/// Per-shard safety valve: an accept loop stops on its own after this many
/// connections even if the control plane never shuts the runtime down. It is
/// per shard on purpose — a global counter would be cross-core shared state.
const MAX_CONNECTIONS_PER_SHARD: usize = 32;

/// Outcome of the client session, reported to the control plane.
type SessionResult = Result<usize, String>;

/// What one accept loop reports when it stops: its core id and the number of
/// connections *it* accepted (never a shared counter).
type ShardReport = (usize, usize);

/// Tokio's connection body, unchanged except for the error type and the
/// explicit `Result` return so the caller can log the reason.
async fn handle_connection(mut stream: AsyncTcpStream) -> io::Result<()> {
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            // EOF: the peer half-closed (or closed) the connection.
            return Ok(());
        }
        stream.write_all(&buf[..n]).await?;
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

fn env_addr(key: &str, default: &str) -> io::Result<SocketAddr> {
    let raw = std::env::var(key).unwrap_or_else(|_| default.to_string());
    raw.parse().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {key}={raw:?}: {error}"),
        )
    })
}

/// Resolves a port-0 listen address once, on the control plane, before any
/// shard binds it.
///
/// Each shard calls `bind_reuse_port` on the *same* concrete port, so port 0
/// has to be resolved exactly once up front — this is the same rule
/// `MinissGrpcServer` follows for its own per-core listeners. The probe
/// listener is dropped before the shards bind, and `SO_REUSEPORT` lets every
/// shard join the port afterwards.
fn resolve_listen_addr(addr: SocketAddr) -> io::Result<SocketAddr> {
    if addr.port() != 0 {
        return Ok(addr);
    }
    let probe = std::net::TcpListener::bind(addr)?;
    let resolved = probe.local_addr()?;
    drop(probe);
    Ok(resolved)
}

fn main() -> io::Result<()> {
    let cores = env_usize("MINISS_EXAMPLE_CORES", 1).max(1);
    let requests = env_usize("MINISS_EXAMPLE_REQUESTS", 3).max(1);
    let idle = Duration::from_millis(env_usize("MINISS_EXAMPLE_IDLE_MS", 500) as u64);
    let addr = resolve_listen_addr(env_addr("MINISS_EXAMPLE_ADDR", "127.0.0.1:0")?)?;

    // ── 1. The runtime is created exactly once, at startup ──────────────────
    let runtime = MultiCoreRuntime::new(Some(cores))
        .map_err(|error| io::Error::other(format!("failed to create runtime: {error}")))?;

    // ── 2. One accept loop per shard, each owning its own listener ──────────
    //
    // `start_on` ships the *construction recipe* (a `Send` factory) to the
    // owning shard; the future it builds is created and polled only there, so
    // it may hold the `!Send` listener and the `!Send` connections it accepts.
    let (ready_tx, ready_rx): (Sender<io::Result<usize>>, Receiver<io::Result<usize>>) =
        bounded(cores);
    // (core_id, connections accepted): each accept loop reports its own count,
    // so the control plane prints shard-indexed numbers without a shared counter.
    let (done_tx, done_rx): (Sender<ShardReport>, Receiver<ShardReport>) = bounded(cores);
    for core_id in 0..cores {
        let shard_runtime = runtime.clone();
        let ready_tx = ready_tx.clone();
        let done_tx = done_tx.clone();
        runtime
            .start_on(core_id, move || async move {
                let mut listener = match AsyncTcpListener::bind_reuse_port(addr) {
                    Ok(listener) => {
                        let _ = ready_tx.send(Ok(core_id));
                        listener
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(io::Error::new(
                            error.kind(),
                            format!("core {core_id} could not bind {addr}: {error}"),
                        )));
                        return;
                    }
                };

                // Shard-local counter: owned by this accept loop, read by this
                // accept loop. No atomic, no lock, nothing cross-core.
                let mut served = 0usize;
                while served < MAX_CONNECTIONS_PER_SHARD {
                    // The idle window is what makes this a bounded smoke run: a
                    // production server loops on `accept().await` forever and
                    // relies on shutdown, but a tutorial that must exit on its
                    // own stops once no connection has arrived for `idle`.
                    // Cancelling an `accept` future is safe — the listener keeps
                    // its registration state and the next accept reuses it.
                    let accepted = match timer::timeout(idle, listener.accept()).await {
                        Ok(accepted) => accepted,
                        Err(_idle) => break,
                    };
                    match accepted {
                        Ok((stream, _peer)) => {
                            served += 1;
                            // The connection is `!Send`, so it is admitted on
                            // the shard that accepted it — the thread-per-core
                            // replacement for Tokio's `tokio::spawn`.
                            let handled = shard_runtime.spawn_local(async move {
                                if let Err(error) = handle_connection(stream).await {
                                    eprintln!("core {core_id}: connection error: {error}");
                                }
                            });
                            if let Err(error) = handled {
                                eprintln!("core {core_id}: spawn_local failed: {error}");
                                break;
                            }
                        }
                        Err(error) => {
                            eprintln!("core {core_id}: accept failed: {error}");
                            break;
                        }
                    }
                }
                // Report this shard's own count: the accept loop's exit value,
                // not a shared counter.
                let _ = done_tx.send((core_id, served));
            })
            .map_err(|error| {
                io::Error::other(format!("failed to start core {core_id}: {error}"))
            })?;
    }
    drop(ready_tx);
    drop(done_tx);

    // Bounded startup handshake: every shard reports "listening" or an error.
    for _ in 0..cores {
        match ready_rx.recv_timeout(BOUND) {
            Ok(Ok(_core_id)) => {}
            Ok(Err(error)) => {
                let _ = runtime.shutdown_with_timeout(BOUND);
                let _ = runtime.join_with_timeout(BOUND);
                return Err(error);
            }
            Err(error) => {
                let _ = runtime.shutdown_with_timeout(BOUND);
                let _ = runtime.join_with_timeout(BOUND);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("a shard did not report readiness within {BOUND:?}: {error}"),
                ));
            }
        }
    }

    // ── 3. The client is a shard task too ───────────────────────────────────
    //
    // `AsyncTcpStream::connect` needs the shard's I/O state, so the client runs
    // on core 0 rather than on the control-plane thread. Its result comes back
    // over a bounded control-plane channel (capacity 1: exactly one result).
    let (result_tx, result_rx): (Sender<SessionResult>, Receiver<SessionResult>) = bounded(1);
    runtime
        .start_on(0, move || async move {
            let session = async move {
                let mut stream = AsyncTcpStream::connect(addr)
                    .await
                    .map_err(|error| format!("connect: {error}"))?;
                for index in 0..requests {
                    let payload = format!("ping-{index}");
                    stream
                        .write_all(payload.as_bytes())
                        .await
                        .map_err(|error| format!("write {index}: {error}"))?;
                    let mut echo = vec![0u8; payload.len()];
                    stream
                        .read_exact(&mut echo)
                        .await
                        .map_err(|error| format!("read {index}: {error}"))?;
                    if echo != payload.as_bytes() {
                        return Err(format!(
                            "echo {index} mismatch: sent {payload:?}, got {:?}",
                            String::from_utf8_lossy(&echo)
                        ));
                    }
                }
                // Half-close so the server's read loop sees EOF and finishes.
                stream
                    .shutdown()
                    .await
                    .map_err(|error| format!("shutdown: {error}"))?;
                Ok(requests)
            };

            // The miniss timer wheel bounds the whole session; a stalled echo
            // reports an error instead of parking the shard task.
            let outcome = match timer::timeout(BOUND, session).await {
                Ok(outcome) => outcome,
                Err(_elapsed) => Err(format!("echo session did not finish within {BOUND:?}")),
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

    // Wait for every accept loop to report its own exit count. This is the
    // idle window, not a shutdown: no shared counter is involved.
    let mut per_shard = Vec::with_capacity(cores);
    for _ in 0..cores {
        match done_rx.recv_timeout(BOUND) {
            Ok(report) => per_shard.push(report),
            Err(error) => {
                let _ = runtime.shutdown_with_timeout(BOUND);
                let _ = runtime.join_with_timeout(BOUND);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("an accept loop did not finish within {BOUND:?}: {error}"),
                ));
            }
        }
    }

    per_shard.sort_unstable();

    // ── 4. Bounded, orderly teardown ────────────────────────────────────────
    runtime
        .shutdown_with_timeout(BOUND)
        .map_err(|error| io::Error::other(format!("shutdown failed: {error}")))?;
    runtime
        .join_with_timeout(BOUND)
        .map_err(|error| io::Error::other(format!("join failed: {error}")))?;

    match outcome {
        Ok(echoed) => {
            println!(
                "tokio_echo: {cores} shard(s) on {addr}, {echoed} request(s) echoed, \
                 accepted per shard (core, connections): {per_shard:?}"
            );
            Ok(())
        }
        Err(error) => Err(io::Error::other(format!("echo session failed: {error}"))),
    }
}
