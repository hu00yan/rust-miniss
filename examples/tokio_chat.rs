//! Multi-client chat — a thread-per-core port of Tokio's `examples/chat.rs`.
//!
//! Adapted from the Tokio project (tokio-rs/tokio), MIT License,
//! original: <https://github.com/tokio-rs/tokio/blob/master/examples/chat.rs>
//! Copyright (c) Tokio Contributors. This file is a derivative work: the
//! line-oriented chat protocol and the select-between-read-and-fan-out shape
//! are Tokio's; the runtime construction, the shard-local peer registry, the
//! bounded per-peer queues and the bounded smoke harness are miniss-specific.
//! See `docs/TUTORIAL.md` ("License and attribution") for the notice and
//! `docs/TUTORIAL.md` ("2. Chat") for the diff table.
//!
//! What the port demonstrates:
//!
//! 1. **Fan-out without a broadcast primitive.** Tokio's example keeps a
//!    `tokio::sync::broadcast::Sender` and calls `subscribe()` per connection.
//!    Here every peer owns a bounded `rust_miniss::sync::mpsc` queue, and the
//!    registry is an `Rc<RefCell<Vec<mpsc::Sender<String>>>>` — plain
//!    shard-local shared state, no lock, no atomic, no `Send` bound
//!    (`src/sync.rs` "Choosing a sharing tool", steps 1–2).
//! 2. **The borrow never spans an `.await`.** The sender list is cloned out of
//!    the `RefCell` first, then the sends are awaited; holding a `RefCell`
//!    borrow across an await point would be a correctness bug, not a style
//!    choice.
//! 3. **Backpressure instead of unbounded growth.** A peer that stops reading
//!    fills its own queue (capacity 16) and the sender waits, exactly as
//!    AGENTS.md MUST #4 requires.
//! 4. **One shard.** The registry lives on the shard that owns it, so the
//!    example runs a single accept loop. A chat spanning shards would have to
//!    route each message to the owning shard through the bounded control-plane
//!    inbox (`CoreMessage::StartTask` construction recipes) — out of scope
//!    here, see `docs/TUTORIAL.md` "What you cannot do".
//!
//! Bounded smoke run:
//!
//! ```text
//! cargo run --example tokio_chat
//! ```
//!
//! Two scripted clients (bob joins, then alice greets; bob answers) exercise
//! the fan-out end to end, then the example exits: every wait is bounded by
//! the miniss timer wheel, the accept loop stops after an idle window, and the
//! control plane always runs `shutdown_with_timeout` + `join_with_timeout`.

use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;

use crossbeam::channel::{bounded, Receiver, Sender};
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
use rust_miniss::sync::mpsc;
use rust_miniss::{timer, MultiCoreRuntime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Upper bound for one wait in this example.
const BOUND: Duration = Duration::from_secs(5);

/// Outbound queue depth per peer. Bounded on purpose: a slow reader applies
/// backpressure to the sender instead of growing a queue without limit.
const PEER_QUEUE: usize = 16;

/// Per-shard safety valve, same shape as `tokio_echo.rs`.
const MAX_CONNECTIONS: usize = 8;

/// The shard-local peer registry: one bounded outbound queue per live peer.
type Registry = Rc<RefCell<Vec<mpsc::Sender<String>>>>;

/// Reads one `\n`-terminated line, keeping unconsumed bytes in `pending`.
async fn read_line(
    stream: &mut AsyncTcpStream,
    pending: &mut String,
    chunk: &mut [u8],
) -> io::Result<String> {
    loop {
        if let Some(end) = pending.find('\n') {
            let line: String = pending.drain(..=end).collect();
            return Ok(line.trim_end().to_string());
        }
        let n = stream.read(chunk).await?;
        if n == 0 {
            if pending.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "peer closed before completing a line",
                ));
            }
            return Ok(std::mem::take(pending));
        }
        pending.push_str(&String::from_utf8_lossy(&chunk[..n]));
    }
}

/// The chat loop: fan every complete line out to all peers, and write this
/// peer's own queued messages back to it.
async fn chat_session(
    stream: &mut AsyncTcpStream,
    registry: &Registry,
    outbox: &mut mpsc::Receiver<String>,
) -> io::Result<()> {
    let mut pending = String::new();
    let mut chunk = [0u8; 1024];
    loop {
        // Both arms borrow the same `stream` mutably, which is legal because
        // `tokio::select!` drops every branch future before running the winning
        // handler (the macro is a `poll_fn` wrapper, not a runtime feature).
        // There is no `.split()`, no `Arc`, no lock.
        tokio::select! {
            read = stream.read(&mut chunk) => {
                let n = read?;
                if n == 0 {
                    return Ok(()); // peer closed: EOF
                }
                pending.push_str(&String::from_utf8_lossy(&chunk[..n]));
                while let Some(end) = pending.find('\n') {
                    let line: String = pending.drain(..=end).collect();
                    let line = line.trim_end().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    // Step 2 of the `src/sync.rs` selection order: plain
                    // shard-local shared state, borrowed briefly and never
                    // across an `.await`.
                    let peers: Vec<mpsc::Sender<String>> = registry.borrow().clone();
                    for peer in peers {
                        // Bounded queue: `.send().await` waits for capacity
                        // instead of buffering without limit. A closed queue
                        // means that peer is gone; it deregisters itself.
                        let _ = peer.send(line.clone()).await;
                    }
                }
            }
            message = outbox.recv() => {
                match message {
                    Some(message) => {
                        let mut line = message;
                        line.push('\n');
                        stream.write_all(line.as_bytes()).await?;
                    }
                    // Every sender is gone: the peer deregistered itself.
                    None => return Ok(()),
                }
            }
        }
    }
}

/// Registers the peer, runs the session, then deregisters by channel identity.
async fn handle_connection(stream: AsyncTcpStream, registry: Registry) -> io::Result<()> {
    let mut stream = stream;
    let (out_tx, mut out_rx) = mpsc::bounded::<String>(PEER_QUEUE);
    // Register before the first read so the peer can receive the very next
    // message anybody sends. The borrow ends here, before any await.
    registry.borrow_mut().push(out_tx.clone());

    let result = chat_session(&mut stream, &registry, &mut out_rx).await;

    // Deregister this peer. `same_channel` is identity, not an index, so a
    // concurrent removal cannot drop the wrong queue.
    registry
        .borrow_mut()
        .retain(|peer| !peer.same_channel(&out_tx));
    result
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

/// Resolves a port-0 address once, on the control plane (see `tokio_echo.rs`).
fn resolve_listen_addr(addr: SocketAddr) -> io::Result<SocketAddr> {
    if addr.port() != 0 {
        return Ok(addr);
    }
    let probe = std::net::TcpListener::bind(addr)?;
    let resolved = probe.local_addr()?;
    drop(probe);
    Ok(resolved)
}

/// Scripted client 1: joins, proves registration by receiving its own line,
/// then answers alice.
async fn bob(addr: SocketAddr, joined: Sender<()>) -> Result<Vec<String>, String> {
    let mut stream = AsyncTcpStream::connect(addr)
        .await
        .map_err(|error| format!("bob connect: {error}"))?;
    stream
        .write_all(b"bob: joined\n")
        .await
        .map_err(|error| format!("bob write join: {error}"))?;

    let mut pending = String::new();
    let mut chunk = [0u8; 1024];
    // Receiving our own join line proves the server registered this peer
    // before it processed the message, which is what makes the next step
    // deterministic instead of timing-dependent.
    let own_join = read_line(&mut stream, &mut pending, &mut chunk)
        .await
        .map_err(|error| format!("bob read own join: {error}"))?;
    let _ = joined.send(());

    let hello = read_line(&mut stream, &mut pending, &mut chunk)
        .await
        .map_err(|error| format!("bob read alice: {error}"))?;
    stream
        .write_all(b"bob: hi alice\n")
        .await
        .map_err(|error| format!("bob write reply: {error}"))?;
    let own_reply = read_line(&mut stream, &mut pending, &mut chunk)
        .await
        .map_err(|error| format!("bob read own reply: {error}"))?;

    Ok(vec![own_join, hello, own_reply])
}

/// Scripted client 2: greets the room, then reads its own line back plus bob's
/// answer.
async fn alice(addr: SocketAddr) -> Result<Vec<String>, String> {
    let mut stream = AsyncTcpStream::connect(addr)
        .await
        .map_err(|error| format!("alice connect: {error}"))?;
    stream
        .write_all(b"alice: hello everyone\n")
        .await
        .map_err(|error| format!("alice write: {error}"))?;

    let mut pending = String::new();
    let mut chunk = [0u8; 1024];
    let own_line = read_line(&mut stream, &mut pending, &mut chunk)
        .await
        .map_err(|error| format!("alice read own line: {error}"))?;
    let answer = read_line(&mut stream, &mut pending, &mut chunk)
        .await
        .map_err(|error| format!("alice read bob: {error}"))?;
    Ok(vec![own_line, answer])
}

fn main() -> io::Result<()> {
    let idle = Duration::from_millis(env_usize("MINISS_EXAMPLE_IDLE_MS", 500) as u64);
    let addr = resolve_listen_addr(env_addr("MINISS_EXAMPLE_ADDR", "127.0.0.1:0")?)?;

    // ── 1. The runtime is created exactly once, at startup ──────────────────
    let runtime = MultiCoreRuntime::new(Some(1))
        .map_err(|error| io::Error::other(format!("failed to create runtime: {error}")))?;

    // ── 2. The chat server lives on one shard ───────────────────────────────
    let (ready_tx, ready_rx): (Sender<io::Result<()>>, Receiver<io::Result<()>>) = bounded(1);
    let (done_tx, done_rx): (Sender<usize>, Receiver<usize>) = bounded(1);
    let shard_runtime = runtime.clone();
    runtime
        .start_on(0, move || async move {
            let mut listener = match AsyncTcpListener::bind_reuse_port(addr) {
                Ok(listener) => listener,
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));

            // Shard-local shared state, created on the worker thread that owns
            // it: `Rc<RefCell<..>>` is `!Send`, which is the type system
            // stating the thread-per-core invariant.
            let registry: Registry = Rc::new(RefCell::new(Vec::new()));

            let mut served = 0usize;
            while served < MAX_CONNECTIONS {
                // Idle window: a production server accepts forever, a bounded
                // smoke run stops when the room goes quiet.
                let accepted = match timer::timeout(idle, listener.accept()).await {
                    Ok(accepted) => accepted,
                    Err(_idle) => break,
                };
                match accepted {
                    Ok((stream, _peer)) => {
                        served += 1;
                        let registry = Rc::clone(&registry);
                        // Connection handlers stay on the accepting shard: the
                        // registry they touch is `!Send`, and so are they.
                        let admitted = shard_runtime.spawn_local(async move {
                            if let Err(error) = handle_connection(stream, registry).await {
                                eprintln!("chat connection error: {error}");
                            }
                        });
                        if let Err(error) = admitted {
                            eprintln!("spawn_local failed: {error}");
                            break;
                        }
                    }
                    Err(error) => {
                        eprintln!("accept failed: {error}");
                        break;
                    }
                }
            }
            let _ = done_tx.send(served);
        })
        .map_err(|error| io::Error::other(format!("failed to start chat server: {error}")))?;

    if let Ok(Err(error)) = ready_rx.recv_timeout(BOUND) {
        let _ = runtime.shutdown_with_timeout(BOUND);
        let _ = runtime.join_with_timeout(BOUND);
        return Err(io::Error::other(format!(
            "chat server failed to bind: {error}"
        )));
    }

    // ── 3. Two scripted clients on the same shard ───────────────────────────
    let (bob_joined_tx, bob_joined_rx): (Sender<()>, Receiver<()>) = bounded(1);
    let (bob_tx, bob_rx): (Sender<Result<Vec<String>, String>>, Receiver<_>) = bounded(1);
    runtime
        .start_on(0, move || async move {
            let outcome = match timer::timeout(BOUND, bob(addr, bob_joined_tx)).await {
                Ok(outcome) => outcome,
                Err(_elapsed) => Err(format!("bob did not finish within {BOUND:?}")),
            };
            let _ = bob_tx.send(outcome);
        })
        .map_err(|error| io::Error::other(format!("failed to start bob: {error}")))?;

    // Alice may only speak once bob is registered — a bounded wait, not a
    // sleep, so the ordering is a fact rather than a hope.
    bob_joined_rx
        .recv_timeout(BOUND)
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, format!("bob join: {error}")))?;

    let (alice_tx, alice_rx): (Sender<Result<Vec<String>, String>>, Receiver<_>) = bounded(1);
    runtime
        .start_on(0, move || async move {
            let outcome = match timer::timeout(BOUND, alice(addr)).await {
                Ok(outcome) => outcome,
                Err(_elapsed) => Err(format!("alice did not finish within {BOUND:?}")),
            };
            let _ = alice_tx.send(outcome);
        })
        .map_err(|error| io::Error::other(format!("failed to start alice: {error}")))?;

    let alice_lines = alice_rx
        .recv_timeout(BOUND * 2)
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, format!("alice: {error}")))?;
    let bob_lines = bob_rx
        .recv_timeout(BOUND * 2)
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, format!("bob: {error}")))?;
    let served = done_rx.recv_timeout(BOUND).map_err(|error| {
        io::Error::new(io::ErrorKind::TimedOut, format!("accept loop: {error}"))
    })?;

    // ── 4. Bounded, orderly teardown ────────────────────────────────────────
    runtime
        .shutdown_with_timeout(BOUND)
        .map_err(|error| io::Error::other(format!("shutdown failed: {error}")))?;
    runtime
        .join_with_timeout(BOUND)
        .map_err(|error| io::Error::other(format!("join failed: {error}")))?;

    let alice_lines = alice_lines.map_err(io::Error::other)?;
    let bob_lines = bob_lines.map_err(io::Error::other)?;
    println!("tokio_chat: {served} connection(s) on {addr}");
    println!("  bob saw:   {bob_lines:?}");
    println!("  alice saw: {alice_lines:?}");
    Ok(())
}
