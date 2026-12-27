# Tutorial: writing services on rust-miniss

This is the entry point for **using** this runtime, not for hacking on it. It
walks through the runnable examples in `examples/`, ports of Tokio's official
examples adapted to thread-per-core form, and states exactly what changes when
you bring Tokio-shaped code here.

Read this in order if you are new; jump to a section if you are porting:

| Section | Example / source | What it teaches |
|---|---|---|
| [Mental model](#mental-model) | — | runtime once, one shard per core, `!Send` means shard-affine |
| [1. TCP echo](#1-tcp-echo-tokio_echors) | `examples/tokio_echo.rs` | accept loops, `spawn_local`, native `tokio::io` |
| [2. Chat](#2-chat-tokio_chatrs) | `examples/tokio_chat.rs` | fan-out, `Rc<RefCell<_>>`, bounded queues, `select!` |
| [3. gRPC](#3-grpc-grpc_echo_tutorialrs) | `examples/grpc_echo_tutorial.rs` | `MinissGrpcServer` + `MinissGrpcTransport`, server **and** client |
| [Production shape](#production-shape-sigterm--drain--exit) | `src/signal.rs` | `SIGTERM` → drain in-flight RPCs → stop → exit |
| [4. Hello world](#4-hello-world-hello_worldrs) | `examples/hello_world.rs` | the smallest correct program, shared state without locks |
| [Write an HTTP service](#write-an-http-service) | `examples/http_hyper_echo.rs` | Hyper 1.x on miniss I/O |
| [Shared state without locks](#shared-state-without-locks) | `src/sync.rs` | the three-step selection order |
| [What you cannot do](#what-you-cannot-do) | — | the things that must not be ported |
| [Porting checklist](#porting-checklist) | — | the five steps that cover almost every port |
| [License and attribution](#license-and-attribution) | — | upstream notices and compatibility |

## Mental model

Three rules explain almost every difference from Tokio.

1. **One runtime, created once.** `MultiCoreRuntime::new(Some(cores))` builds
   one single-threaded executor per physical core and starts each worker thread
   immediately. It is called in `main` and nowhere else. There is no
   `#[tokio::main]` equivalent because there is nothing to set up per task: the
   workers already exist. Creating a runtime inside a handler is a design error
   (AGENTS.md MUST #2), not a style nit — it binds the calling thread.
2. **A task belongs to one shard for its whole life.** There is no work
   stealing and no migration, so a task may hold `!Send` state — an
   `AsyncTcpStream`, an `Rc<RefCell<_>>`, a `rust_miniss::sync` primitive.
   Tokio's `tokio::spawn` requires `Send + 'static` because the task may be
   picked up by any worker thread. `spawn_local` has no such bound because that
   cannot happen here. The price: you may only call it **from** a worker shard.
3. **Cross-core work is a construction recipe, not a moved future.**
   `start_on(core_id, factory)` takes a `Send` closure, ships it to that core,
   and builds the future *there*. This is how startup topology (accept loops,
   per-shard services) is created. Shipping a running task between cores is
   retired (AGENTS.md MUST NOT #11).

Consequences you meet immediately: `block_on` is a control-plane tool (it
drives a future on the calling thread), shared mutable state is either owned,
moved, or shard-local behind `Rc<RefCell<_>>`, and any wait you add must be
bounded so the shard keeps making progress.

## Running the examples

Every example in this tutorial terminates on its own, so CI can run it. Nothing
loops forever and no process is left behind.

```bash
cargo run --example hello_world            # ~0.4 s
cargo run --example tokio_echo             # ~0.7 s, serves then exits
cargo run --example tokio_chat             # ~0.9 s, two scripted clients
cargo run --example grpc_echo_tutorial     # ~0.5 s, real gRPC over HTTP/2
```

Knobs (all optional, all with small defaults):

| Variable | Examples | Default | Meaning |
|---|---|---|---|
| `MINISS_EXAMPLE_CORES` | `tokio_echo`, `grpc_echo_tutorial` | `1` | worker cores; each binds its own `SO_REUSEPORT` listener |
| `MINISS_EXAMPLE_REQUESTS` | `tokio_echo`, `grpc_echo_tutorial` | `3` | echo round-trips the in-process client performs |
| `MINISS_EXAMPLE_ADDR` | `tokio_echo`, `tokio_chat` | `127.0.0.1:0` | listen address; port `0` is resolved once before the shards bind |
| `MINISS_EXAMPLE_IDLE_MS` | `tokio_echo`, `tokio_chat` | `500` | an accept loop stops after this long without a connection |

The idle window is what makes these smoke-runnable: a production server loops
on `accept().await` forever and relies on shutdown, while a tutorial that must
exit stops when the room goes quiet. Each example ends with an explicit
`shutdown_with_timeout` + `join_with_timeout`, so a failing assertion still
cannot leave worker threads behind.

## 1. TCP echo (`tokio_echo.rs`)

Ported from Tokio's [`examples/echo.rs`](https://github.com/tokio-rs/tokio/blob/master/examples/echo.rs).
Tokio's version is ~40 lines: bind a listener, `accept` in a loop, `tokio::spawn`
a task per connection that copies bytes back.

| Tokio `echo.rs` | `tokio_echo.rs` | Why it changed |
|---|---|---|
| `#[tokio::main]` builds a multi-threaded, work-stealing runtime | `MultiCoreRuntime::new(Some(cores))` in `main`, once | One executor per core; no work stealing, no migration (MUST #1/#2) |
| `TcpListener::bind(&addr).await?` — one listener for the whole process | `AsyncTcpListener::bind_reuse_port(addr)` **inside each shard**, started by `start_on(core, factory)` | Each worker owns its accept loop; the kernel's `SO_REUSEPORT` dispatch decides connection affinity (MUST #7) |
| port `0` is resolved by the kernel per bind | port `0` is resolved **once** on the control plane, then every shard binds that concrete port | `SO_REUSEPORT` needs one shared port, and each shard binds separately |
| `tokio::spawn(async move { ... })` (`Send + 'static`) | `runtime.spawn_local(async move { ... })` from the accepting shard | The connection is `!Send`; shipping it to another core is not representable |
| `socket.read(&mut buf)` / `socket.write_all(&buf[..n])` | **identical**, `tokio::io::{AsyncReadExt, AsyncWriteExt}` | `tokio::io` traits are implemented natively on `AsyncTcpStream` (`src/compat.rs`); no `.compat()`, no adapter |
| no shutdown: the process runs until killed | bounded idle window, then `shutdown_with_timeout` + `join_with_timeout` | A tutorial example must exit; CI must not leak processes |
| per-connection error → `eprintln!` inside the spawned task | same, wrapped in a shard-local task that logs | No behavioural change |

The part that is *not* a rename is the topology. Tokio accepts on one thread
and hands connections to whichever worker is free; miniss accepts on the shard
that will serve the connection, so the accepted `AsyncTcpStream` never crosses a
thread boundary and needs no `Send` bound anywhere.

## 2. Chat (`tokio_chat.rs`)

Ported from Tokio's [`examples/chat.rs`](https://github.com/tokio-rs/tokio/blob/master/examples/chat.rs).
Tokio's version keeps a `tokio::sync::broadcast` channel, `subscribe()`s once per
connection, and `select!`s between reading the socket and receiving a broadcast
message.

| Tokio `chat.rs` | `tokio_chat.rs` | Why it changed |
|---|---|---|
| `broadcast::channel(10)`, `tx.subscribe()` per peer | `mpsc::bounded::<String>(16)` per peer + `Rc<RefCell<Vec<mpsc::Sender<String>>>>` registry | `broadcast` is `Send`-shaped and drops messages for a lagging receiver (`RecvError::Lagged`); a bounded per-peer queue applies **backpressure** instead (MUST #4) and needs no `Send` |
| `watch` would be the other fan-out candidate | rejected for chat, chosen nowhere in this example | `watch` carries only the **latest** value: a peer that is slow for one tick silently loses every line in between. Chat needs every message, so a queue per peer is the right primitive; `watch` fits latest-state use (config, shutdown flags) |
| the sender lives in `main` and is cloned into every connection task | the peer registry is created **inside** the shard factory, on the worker thread that owns it | `Rc<RefCell<_>>` is `!Send`; the type system states the thread-per-core invariant |
| `socket.split()` → borrowed `ReadHalf`/`WriteHalf` | no `split()`; one task drives both directions with `tokio::select!` | `AsyncTcpStream` has no `split()`; both directions are independent in-flight operations on the same descriptor, so one task is enough and costs nothing extra |
| `tokio::spawn` per connection | `spawn_local` per connection | The handler holds `!Send` state (the stream and the registry) |
| sender skips its own messages (`if addr != addr2`) | every message fans out to every registered peer, sender included | Deliberate: a client observing its own line is what makes the smoke run deterministic (it proves registration happened before the send). Re-adding the skip is one `if` |
| a peer that stops reading is dropped from the broadcast buffer | a peer that stops reading fills its queue (16) and the sender waits | Bounded queues make a slow reader a backpressure signal, never a memory leak |
| one listener, but the runtime may run each connection task on any worker thread | **one shard**; a chat spanning shards is out of scope | A cross-shard fan-out would route each message through the bounded control-plane inbox (`CoreMessage` construction recipes). See [What you cannot do](#what-you-cannot-do) |

The `select!` works unchanged because `tokio::select!` is a macro over
`poll_fn`, not a runtime feature: it drops the losing branch before running the
handler, which is why the two arms can both borrow the stream. That is also the
place where a Tokio habit has to be dropped: the peer list is **cloned out** of
the `RefCell` before any `.await`, because a `RefCell` borrow held across an
await point is a correctness bug, not a style choice (`src/sync.rs`).

## 3. gRPC (`grpc_echo_tutorial.rs`)

There is no gRPC example in `tokio-rs/tokio`, so this one is not a port: it is
the miniss "write a gRPC service" headline, using the repository's own
`echo.Echo` service and Tonic's client plumbing. Server and client run in the
same process with **no Tokio runtime anywhere**.

| Typical Tonic example | `grpc_echo_tutorial.rs` | Why it changed |
|---|---|---|
| `Server::builder().add_service(...).serve(addr).await` | `MinissGrpcServer::new(runtime, addr).serve(factory)` | One `SO_REUSEPORT` accept loop per core; `factory` is called once per core **on that core's thread**, so the service stack is shard-local by construction |
| the service is one shared `Send + Sync` value | the factory builds a fresh stack per shard | No cross-core shared mutable state; layers such as `ShardConcurrencyLimitLayer` and `ShardLocal` are per-shard |
| `Endpoint::connect()` → `Channel` (`Clone + Send + Sync`) | `MinissGrpcTransport::connect(&runtime, addr)` → `Clone` but **`!Send`** | The HTTP/2 connection task owns a `!Send` `AsyncTcpStream` on one shard; a `Send` handle would turn every call into a cross-shard wakeup of a task that can never run there |
| client code runs on any thread | the client runs inside `start_on(0, ...)` | `connect` is refused on the control plane with `NotOnWorkerShard` instead of parking a dead connection |
| `tonic::client::Grpc::new(channel)` | identical, `tonic::client::Grpc::new(transport)` | `MinissGrpcTransport` implements `tonic::client::GrpcService`, so generated clients work |
| TLS, DNS, retries, balancing are part of `Channel` | out of scope: dial a numeric `SocketAddr`, terminate TLS elsewhere, wrap calls in `timer::timeout` | `docs/grpc-compatibility.md` lists the whole out-of-scope set |

What stays exactly the same is the RPC itself: `grpc.unary(Request::new(...),
"/echo.Echo/Echo", ProstCodec::default())`. The transport is the only thing that
had to change, which is the point of the compatibility layer.

## 4. Hello world (`hello_world.rs`)

The smallest correct program, and the tour of the four rules above: runtime
created once, `block_on` on the control plane, a `start_on` construction recipe
for shard work, and a lock-free `Rc<RefCell<u64>>` counter shared by four
`spawn_local` tasks on one shard. The four tasks report completion over a
bounded `rust_miniss::sync::mpsc`, so the count is deterministic — no sleeps.

## Write an HTTP service

`examples/http_hyper_echo.rs` is the shortest complete HTTP/1.1 server;
`examples/http_hyper_h2_echo.rs` adds HTTP/2. Both use Hyper 1.x directly, with
no Tokio runtime underneath:

```rust
// Per shard, inside the `start_on` factory:
let mut listener = AsyncTcpListener::bind_reuse_port(addr)?;
loop {
    let (stream, _peer) = listener.accept().await?;
    // `AsyncTcpStream` implements hyper::rt::Read + Write directly.
    runtime.spawn_local(async move {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(stream, hyper::service::service_fn(handler))
            .await;
    });
}
```

The wiring that makes Hyper work is `MinissHyperExecutor` / `MinissHyperTimer`
(`src/hyper_rt.rs`): Hyper's background tasks are admitted with `spawn_local`
when they run on a shard (the `spawn_detached` adapter seam is the fallback for
futures handed over from an already-built `Send` context), and its sleeps come
from the shard's timer wheel, so a Hyper connection is shard-affine too.
`MinissLocalHyperExecutor` is the `!Send` variant Hyper's HTTP/2 **client**
needs (the connection task holds the stream inside the future). Nothing in that
path calls `block_on` or creates a runtime.

### Managed HTTP server (`HttpServer`)

When you want the accept loop, graceful drain and connection ownership owned by
the runtime instead of wiring them by hand, use `HttpServer`. It serves
HTTP/1.1 by default, HTTP/2 cleartext with `.http2()` (prior knowledge, h2c),
and TLS with `.tls(config)` (feature `tls`, bounded 5 s server-side handshake) —
`.http2().tls(config)` serves h2 inside the TLS session (set ALPN `h2` in the
`rustls::ServerConfig`). The service factory runs once per shard, so the
service may hold `!Send` shard-local state:

```rust
let runtime = MultiCoreRuntime::new(Some(cores))?;             // once, at startup
let server = HttpServer::new(runtime.clone(), addr)
    .drain_timeout(Duration::from_secs(5))
    .http2()                                                    // optional: h2c
    .serve(|| service_fn(|_req: Request<Incoming>| async {
        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
    }))?;
// ... serve traffic ...
server.shutdown_with_timeout(Duration::from_secs(5));          // bounded drain
runtime.shutdown_with_timeout(Duration::from_secs(5))?;
runtime.join_with_timeout(Duration::from_secs(5))?;
```

`examples/http_kv_service.rs` is the runnable shape (per-shard `Rc<RefCell<_>>`
state, `/slow` for drain checks, SIGTERM handling). Connections accepted on a
shard are counted in the per-shard SPMR slot and exposed as
`miniss_http_connections_accepted_total`, `miniss_http_connections_drained_total`
and `miniss_http_connections_active` (see [METRICS.md](METRICS.md)).

## Write a gRPC service

Server side, the smallest useful shape:

```rust
let runtime = MultiCoreRuntime::new(Some(cores))?;          // once, at startup
let handle = MinissGrpcServer::new(runtime.clone(), addr)
    .drain_timeout(Duration::from_secs(5))
    .serve(|| tonic::service::Routes::new(EchoServer::new(DefaultEcho)))?;
// ... serve traffic ...
handle.shutdown_with_timeout(Duration::from_secs(5));       // bounded drain
runtime.shutdown_with_timeout(Duration::from_secs(5))?;
runtime.join_with_timeout(Duration::from_secs(5))?;
```

Add per-shard policy by composing layers **inside** the factory (that is where
they are allowed to be non-`Send`): `MinissTimeoutLayer`,
`ShardConcurrencyLimitLayer`, `ShardLocal` registries. `Server::builder()` is the
Tonic-shaped alternative that accepts the same `add_service` /
`add_service_factory` calls.

Client side: `MinissGrpcTransport::connect` **on a shard**, then ordinary
`tonic::client::Grpc`. Because the transport is `!Send`, keep the call site in
the same task tree that created it.

## Production shape: SIGTERM → drain → exit

A deployable service needs one thing the tutorial examples do not: on
`SIGTERM` it must stop accepting, finish the requests already in flight, and
then exit — the sequence Kubernetes relies on. That is a runtime lifecycle,
not an application detail, so the runtime owns it:

```rust
let runtime = MultiCoreRuntime::new(Some(cores))?;
let server = MinissGrpcServer::new(runtime.clone(), addr)
    .drain_timeout(Duration::from_secs(5))
    .serve(|| tonic::service::Routes::new(MyService::new(MyShardState::new())))?;
println!("listening on {}", server.local_addr());

// SIGINT/SIGTERM/SIGHUP: the hook runs with every worker still serving.
runtime.install_graceful_signal_handler(Duration::from_secs(10), move || {
    server.shutdown_with_timeout(Duration::from_secs(5));
})?;

runtime.wait_for_shutdown();                                 // stay up until then
runtime.join_with_timeout(Duration::from_secs(5))?;          // collect workers
```

Three properties make this the shape to copy:

- **Drain before stop.** The hook runs on its own control-plane thread while the
  shards are still polling, so `MinissServerHandle::shutdown_with_timeout`
  actually drains. Stopping the workers first would make the same call a no-op.
- **Every wait is bounded.** The hook has `drain_timeout`; the server has its own
  drain window; a hook that overruns is logged and the workers are stopped
  anyway, through the runtime's usual graceful-window-then-forced-teardown
  sequence. A second signal exits immediately.
- **`wait_for_shutdown` invents no deadline.** Staying up is the process
  lifetime; waiting for a trigger is exactly what `main` should do. Do **not**
  use `runtime.join()` there: `join` is bounded and escalates, so it would tear
  a healthy server down once its window elapsed.

Because the handler is process-wide, one runtime per process is the supported
shape. The signal dispositions are restored after the sequence completes.

## Shared state without locks

`src/sync.rs` documents the selection order; it is the whole answer to "how do I
share state?" in a thread-per-core runtime:

1. **Ownership transfer first.** Pass the value, move it through
   `mpsc`/`oneshot`, or keep it in a `Cell`. No sharing, no primitive.
2. **`Rc<RefCell<T>>` for plain shared-mutable state** on one shard — the chat
   registry, a per-shard cache, connection counters. Legal exactly when every
   borrow is short and **never held across `.await`**. A conflicting `borrow_mut`
   panics: that is a programming bug, not a runtime condition to handle.
3. **`Mutex`/`RwLock` only when state must be held across `.await`** under
   contention (read shared state, await one I/O, write back, several tasks
   interleaving). These are the shard-local `!Send` primitives in
   `rust_miniss::sync`, not `std::sync` or `tokio::sync` ones: uncontended
   bookkeeping with no atomic instructions.

What is deliberately absent is any `Send` shared-mutable primitive. If you find
yourself needing one, the state's ownership is wrong: move it to the shard that
uses it, or split it per shard.

## What you cannot do

Each item below is a contract rule, not a missing feature. The failure modes are
listed so you can recognise them early.

| Not allowed | Why | What to do instead |
|---|---|---|
| Share `!Send` state (`AsyncTcpStream`, `Rc<_>`, `rust_miniss::sync` primitives) across shards | A task can never be migrated to the state's shard, so every access would be a wakeup of a task that cannot run there (MUST #3) | Give each shard its own copy and route messages, or keep the work on one shard |
| `tokio::spawn` / work-stealing assumptions | There is no migration and no `JoinHandle`; a task that assumes it may resume on another thread will not compile or will not run (MUST NOT #11) | `spawn_local` for on-shard work, `start_on` recipes for startup topology, `sync::oneshot`/`mpsc` for completion |
| Move a *running* future between cores | The only cross-core shape left is a `Send` construction recipe evaluated on the target shard | Send a factory, not a future |
| `block_on`, `spawn_blocking`, `std::fs` / `std::net::TcpStream` in a handler | They block the shard thread, stalling every other task on that core (MUST NOT #3, #7) | `AsyncFile`, `AsyncTcpStream`, `timer::sleep` |
| Create a runtime after startup | Each runtime binds a thread; construction in a handler is an ownership error (MUST #2) | One runtime in `main` |
| Unbounded channels for data-plane traffic | They hide backpressure and end in OOM (MUST #4) | `sync::mpsc::bounded`, `watch` |
| An `accept().await` loop with no bound, plus a bounded shutdown | Measured here: with an accept still armed, `shutdown_with_timeout(5s)` returns only after its full 5 s graceful deadline, then escalates and drops the future | End the accept loop first (idle window / stop condition), or size the shutdown bound for the escalation |
| Tokio-only modules (`tokio::fs`, `tokio::process`, `tokio::signal`, `tokio::runtime`) | Not provided, on purpose | `rust_miniss::fs`, `rust_miniss::signal` (feature `signal`), and the runtime you already have |

Two things that *do* work unchanged and are worth relying on: `tokio::io`
traits on miniss streams (`AsyncReadExt`/`AsyncWriteExt`, `read_exact`,
`write_all`, `shutdown`), and `tokio::select!` — the macro is a `poll_fn`
wrapper, not a runtime feature.

## Porting checklist

When you bring a Tokio program here, these five steps cover almost every case:

1. **Runtime:** delete `#[tokio::main]`; create `MultiCoreRuntime` once in
   `main`. Keep `block_on` only on the control-plane thread.
2. **Spawn:** every `tokio::spawn` that touches a miniss stream, an
   `Rc<RefCell<_>>`, or a `rust_miniss::sync` primitive becomes `spawn_local`
   from the shard that owns it. Startup topology becomes `start_on(core,
   factory)`; a `JoinHandle` becomes `sync::oneshot` or a bounded
   `sync::mpsc` report.
3. **Sharing:** replace `Arc<Mutex<_>>` / `Arc<RwLock<_>>` with `Rc<RefCell<_>>`
   (short borrows, never across `.await`) or an ownership hand-off. If neither
   works, the state is on the wrong shard.
4. **I/O:** keep `tokio::io` call sites as they are — they compile against
   `AsyncTcpStream`. Swap `tokio::net` for `AsyncTcpListener` /
   `AsyncTcpStream` / `AsyncUdpSocket`, `tokio::time` for `rust_miniss::timer`,
   `tokio::fs` for `rust_miniss::fs`.
5. **Bounds:** every example, test, and shutdown path gets an explicit timeout
   (`timer::timeout`, `recv_timeout`, `shutdown_with_timeout` +
   `join_with_timeout`), so a stall is a reported error rather than a hung
   process.

If a step has no answer, that is a design question about state ownership, not a
reason to reach for a lock (AGENTS.md MUST NOT #8).

## License and attribution

The ported examples are derivative works of the Tokio project:

- Upstream: <https://github.com/tokio-rs/tokio> (`examples/echo.rs`,
  `examples/chat.rs`), **MIT License, Copyright (c) Tokio Contributors**.
- Each ported file carries the notice in its module header: upstream project,
  license, original URL, and which parts are derivative.
- This repository declares `license = "MIT OR Apache-2.0"` in `Cargo.toml`
  (there is no top-level `LICENSE` file in the tree). Distributing the
  derivative files under the MIT option satisfies the upstream MIT terms
  (notice retained), and MIT is compatible with the Apache-2.0 option, so the
  dual declaration stays truthful.
- The task card that commissioned the ports recorded the upstream license as
  Apache-2.0. The Tokio repository's own `LICENSE` (checked in the vendored
  `tokio-1.47.1` crate source: `license = "MIT"`) is MIT, so the headers carry
  the accurate MIT notice. The correction is recorded in
  `docs/DECISION_LOG.md` (2026-11-12 tutorial entry).
- `examples/grpc_echo_tutorial.rs` is **not** a port: it has no upstream
  counterpart and carries no third-party notice.

If you add another port, keep the same three-part header (project, license +
copyright holder, original URL) and add a row to this section.
