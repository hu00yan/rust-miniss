# Tonic + Tower compatibility matrix

This document is the honest contract for what `rust_miniss::grpc` supports, what
is only partially supported, and what is explicitly out of scope. It is written
for someone porting a Tokio/Hyper/Tonic service onto the miniss thread-per-core
runtime.

Scope of this adapter: **server-side gRPC over HTTP/2 plus a shard-local gRPC
client leg, on a thread-per-core runtime.** It is deliberately not a
general-purpose Tower runtime, and the client is deliberately not
`tonic::transport`.

## The one rule that shapes everything

`MinissGrpcServer::serve` calls your `factory` **once per worker shard, on that
shard's thread**, and the runtime never migrates a task across cores. Therefore:

- the service stack must be `Send + 'static` only because Hyper/Tonic *bounds*
  require it — it is never actually moved between cores;
- any non-`Send` shard-local state you keep must be created **inside** the
  factory, on the worker thread, and held through [`ShardLocal`];
- the service must be `Clone` (one clone is driven per connection);
- `S::Error` must implement `IntoGrpcResponse`;
- the service and its future must be `Send`.

```rust
let server = MinissGrpcServer::new(runtime.clone(), addr);
let handle = server.serve(|| {
    tower::ServiceBuilder::new()
        .layer(MinissTimeoutLayer::new(Duration::from_secs(1)))
        .layer(ShardConcurrencyLimitLayer::new(64))
        .service(tonic::service::Routes::new(MyGeneratedService::new(MyShardState::new())))
}).unwrap();
```

## Matrix

Legend: **Supported** = implemented and covered by a test in this repo;
**Partial** = works with a stated caveat; **Out of scope** = do not use here,
with the reason.

| Interface | Status | Notes |
|---|---|---|
| `tower_service::Service` | Supported | The core abstraction. `ShardLocalTowerService` (generic Tower→Hyper) and `TonicRoutesService` (Tonic `Routes`→Hyper) accept any impl. |
| `tower_layer::Layer` / `tower::Layer` | Supported | `MinissTimeoutLayer`, `ShardConcurrencyLimitLayer`, and user layers that do not need a Tokio runtime. |
| `tower::ServiceBuilder` | Supported | Pure composition. |
| `tower::service_fn` | Supported | A closure service composes directly. |
| `tower::ServiceExt` | Supported | Combinators that are pure state machines (`ready`, `oneshot`, `map_request`, `map_response`, `map_err`, `then`, `and_then`, …). |
| `tonic::service::Routes` | Supported | The supported router. |
| Tonic unary server handler | Supported | `tonic::server::UnaryService` + `NamedService`, e.g. `EchoServer`, `InventoryServer`. |
| `tonic::service::interceptor(...)` | Supported | Usable as a `Layer` (`InterceptorLayer`). |
| `tower::util::BoxCloneService` | Supported | Type erasure while staying `Clone`; the right eraser for a per-connection stack. |
| `tower::util::Either` | Supported | Static branching; both arms must share one `Error` type (`Either`'s `Service` impl requires it). |
| `IntoGrpcResponse` error mapping | Supported | `Infallible`, `tonic::Status`, `Box<dyn Error + Send + Sync>`, `Box<dyn Error>`, `std::io::Error`, and `MinissTimeoutError<_>`. |
| `MinissTimeoutLayer` | Supported | Deadline via the miniss timer wheel; no Tokio reactor. |
| `ShardConcurrencyLimitLayer` | Supported | Shard-local, atomic-free concurrency limit. |
| `ShardLocal<T>` | Supported | Safe `Send` handle to shard-local state (replaces the removed `unsafe impl Send` wrappers). |
| `MinissGrpcServer` / `MinissServerHandle` | Supported | Per-shard `SO_REUSEPORT` accept loops, readiness handshake, graceful drain. |
| Service `main` lifecycle (SIGINT/SIGTERM → drain → exit) | Supported | `MultiCoreRuntime::install_graceful_signal_handler(drain_timeout, || handle.shutdown_with_timeout(..))` runs the drain **while every worker is still serving**, then stops the runtime through its own bounded shutdown; `wait_for_shutdown()` + `join_with_timeout(..)` complete `main`. See [the tutorial](TUTORIAL.md#production-shape-sigterm--drain--exit). |
| `serve_grpc_connection` / `grpc_http2_builder` | Supported | Manual wiring for a single already-accepted connection. |
| Hyper `http2::Builder` + `MinissHyperExecutor`/`MinissHyperTimer` | Supported | The executor/timer bridge used by the above (server side). |
| `MinissLocalHyperExecutor` | Supported | The `!Send` executor for Hyper's **client** connection task (which carries the stream inside it). `spawn_local` only; a refused admission is logged, never silently shipped. |
| Tonic **generated** service shapes incl. streaming (server / client / bidi) | Supported | `EchoServer` implements the same trait shapes generated code emits — `UnaryService`, `ServerStreamingService`, `ClientStreamingService`, `StreamingService` — by hand (this repository ships no `protoc` codegen, and none is needed: the shapes are the contract). All four are exercised end to end, in both directions, by `tests/tonic_grpc_client.rs` over loopback (`/echo.Echo/Echo`, `/EchoExpand`, `/EchoCollect`, `/EchoChat`). |
| `tower::util::BoxService` | Partial | It is **not `Clone`**, so it cannot be the top-level service passed to `serve` (the stack clones per connection). Wrap with `tower::util::BoxCloneService` instead. Its `BoxError` error type is directly supported. |
| HTTP/1.1 request handling | Partial | `serve_grpc_connection` builds an **HTTP/2** connection (gRPC needs HTTP/2). For plain HTTP use the `http` module, not this adapter. |
| **Client:** `MinissGrpcTransport` (Tonic client over Hyper's h2 client) | Supported | `src/grpc.rs`: `AsyncTcpStream` → `hyper::client::conn::http2::handshake` → `tonic::client::Grpc`. Unary, server-streaming, client-streaming and bidi all run end to end with **no Tokio runtime** (`tests/tonic_grpc_client.rs` asserts `tokio::runtime::Handle::try_current()` is empty on the shard while the RPCs run). See “The client leg” below for the API, the semantics mapping and the shard-affinity rules. |
| **Client:** `tonic::transport::Endpoint` / `Channel` | Out of scope | Two blockers, both structural: (1) `connect_with_connector` requires `C::Response: rt::Read + rt::Write + **Send**` and `C::Future: Send`, which a shard-local `!Send` `AsyncTcpStream` cannot satisfy; (2) `Channel` is a `Clone + Send + Sync` handle with its own background connection task, retry/backoff and balance policy. Use `MinissGrpcTransport` instead, and terminate TLS/balancing outside this adapter. |
| **Client:** TLS (`grpc-over-TLS` via `tokio-rustls`) | Out of scope | `tokio-rustls` needs a Tokio reactor (timer + I/O driver) and its handshake future is `Send`-bound. A rustls `ClientConnection` can be driven by hand over the miniss stream in principle, but no evidence is pinned here, so it is not claimed: terminate gRPC-over-TLS in a sidecar/proxy, or use the `tls` feature on a raw stream. |
| **Client:** DNS resolution, retries, hedging, load balancing, compression negotiation | Out of scope | `MinissGrpcTransport` dials a numeric `SocketAddr` once; retry/hedge need timers and usually `tower::buffer` (see below). Unary/streaming compression is available through Tonic's own `send_compressed`/`accept_compressed` only if the peer supports it — not tested here. |
| `tower::timeout::Timeout` / `tower-http::timeout::TimeoutLayer` | Out of scope | Uses `tokio::time`, which panics without a Tokio reactor. Use `MinissTimeoutLayer`. |
| `tower::limit::ConcurrencyLimitLayer` / `RateLimitLayer` | Out of scope | Backed by a global `tokio::sync::Semaphore`/shared state. Use `ShardConcurrencyLimitLayer` for concurrency; rate limiting is not provided. |
| `tower::buffer::{Buffer, BufferLayer}` | Out of scope | Spawns a worker via `tokio::spawn` and uses a global queue; violates the no-runtime-in-hot-path / bounded-shard rule. |
| `tower::retry`, `tower::hedge` | Out of scope | Need timers/clocks and usually `Buffer`. |
| `tower::load`, `tower::balance`, `tower::discover`, `tower::ready_cache`, `tower::reconnect`, `tower::steer` | Out of scope | Multi-endpoint / control-plane routing, outside the shard-local request path. |
| `tower::spawn_ready`, `tower::make::MakeService` | Out of scope | Tokio-spawn oriented. |
| `tower-http` middleware (trace, cors, compression, auth, …) | Out of scope | Not tested/supported here. Purely synchronous `http`-only layers may work, but that is at the user's own risk. |
| `axum` on Hyper | Out of scope | A separate HTTP router stack; not wired to this adapter. |
| TLS (`grpc-over-TLS`) | Out of scope | See the `tls` feature for raw TLS; gRPC-over-TLS negotiation is not part of this adapter (client side: see the `tokio-rustls` row above). |

## Tokio-ecosystem interop: native impls, no facade namespace

Phase 2 of `tasks/tokio-compat-surface.yaml`. Owner ruling (2026-11-11): a
Tokio-shaped namespace (`rust_miniss::tokio`) would be a pretense — work
stealing versus thread-per-core means ported code can never be identical, and
the goal is that users do as little low-level work as possible, not that they
write Tokio verbatim. So there is **no** re-export tree. The compatibility work
is one native trait implementation; everything else is used under the miniss
name it already has.

| Interface | Status | Notes |
|---|---|---|
| `tokio::io::AsyncRead` on `AsyncTcpStream` | Supported | `src/compat.rs`: implemented **directly on `rust_miniss::net::AsyncTcpStream`** (foreign trait, local type). Hand the stream to a `tokio::io` consumer as-is — **no `.compat()`, no wrapper type**. `poll_read` zeroes the unfilled `ReadBuf` tail (`initialize_unfilled`, exactly what tokio's own default `poll_read` does) and then delegates to the borrowed-slice read family. |
| `tokio::io::AsyncWrite` on `AsyncTcpStream` | Supported | Same impl block: `poll_write`/`poll_flush` delegate, `poll_shutdown` is the `shutdown(SHUT_WR)` half-close, `is_write_vectored() == true` because the write path does a real `writev`. |
| `hyper::rt::Read`/`Write` on `AsyncTcpStream` | Supported | Already implemented in `src/net.rs`. Hyper 1.x's `client::conn` handshake bounds are `Read + Write + Unpin` — **no `Send`** — so a `!Send` miniss stream drives a Hyper client connection on its own shard; that is exactly what `MinissGrpcTransport` does (see “The client leg”). |
| `tokio::time::{sleep, timeout, Interval}` | Use miniss names | `rust_miniss::timer::{sleep, timeout, Interval}`; `timeout` returns `timer::TimeoutError`. No `reset`/`sleep_until`/`MissedTickBehavior`. |
| `tokio::task::spawn_local` | Use miniss names | `MultiCoreRuntime::spawn_local(&runtime, future) -> Result<TaskId>`: the runtime handle is an argument (no thread-local lookup) and there is no `JoinHandle` — signal completion through `sync::oneshot`. |
| `tokio::sync::{oneshot, mpsc::bounded, watch, Notify, Semaphore, Mutex, RwLock}` | Use miniss names | `rust_miniss::sync` (phase 1) — shard-local, all `!Send`; per-primitive semantics tables live in `src/sync.rs`. |
| `tokio::net::TcpListener` / `UdpSocket` | Use miniss names | `AsyncTcpListener::{bind, bind_reuse_port, local_addr, accept}` and `AsyncUdpSocket::{bind, local_addr, recv_from, send_to, recv_from_rent, send_to_rent}` are already async fns; no trait impl exists for a listener or a datagram socket, and `AsyncUdpSocket` is `Send + Sync` as-is. `accept` yields `(AsyncTcpStream, Option<SocketAddr>)` — `None` on completions that do not decode the address. |
| `tokio_util::compat` (`Compat`, `.compat()`, `.compat_write()`) | Still supported | Needed in the other direction: a **foreign** `futures::io` type must still be wrapped before a `tokio::io` consumer accepts it (`src/tls.rs` uses `TokioAsyncReadCompatExt`). |
| `tokio::task::spawn` / `spawn_blocking` / `tokio::process` / `tokio::signal` / `tokio::fs` / `tokio::runtime` | Out of scope | Cross-core task shipping is retired (AGENTS.md MUST NOT #11), blocking a shard is forbidden (MUST NOT #3), runtime creation after startup is forbidden (MUST #2); miniss has its own `signal` module and `AsyncFile`. |
| `tokio::net::{UnixStream, UnixListener}` | Out of scope | No miniss UDS type exists. |
| Tokio reactor-dependent TLS (`tokio-rustls`) over a miniss stream | Partial | The bounds are satisfied (`AsyncRead + AsyncWrite + Unpin`) and no compat wrapper is needed, but this repository pins no end-to-end evidence for that pairing; the `tls` feature is the supported path. |

One porting consequence is inherent and worth knowing up front: with both
`futures::io::AsyncReadExt` and `tokio::io::AsyncReadExt` in scope for the same
value, a method call like `stream.read(..)` is ambiguous. Name the trait
(`tokio::io::AsyncReadExt::read(&mut stream, buf)`) or keep only one of the two
imports.

## The client leg: `MinissGrpcTransport`

One TCP stream, one Hyper HTTP/2 client connection, one Tonic dispatcher — no
Tokio runtime anywhere. Phase 3 of `tasks/tokio-compat-surface.yaml`.

```text
tonic::client::Grpc<MinissGrpcTransport>          tonic::client::GrpcService<BoxBody>
  └── hyper::client::conn::http2::SendRequest     (request multiplexing)
        └── hyper::client::conn::http2::Connection (driven as a shard task)
              ├── MinissLocalHyperExecutor          spawn_local, accepts !Send futures
              └── rust_miniss::net::AsyncTcpStream  hyper::rt::{Read, Write}
```

```rust
// Inside a worker shard (start_on / spawn_local): the connection task owns a
// !Send stream, so it can only live on the shard that created it.
let transport = MinissGrpcTransport::connect(&runtime, addr).await?; // bounded
let mut grpc = tonic::client::Grpc::new(transport.clone());          // or a
// generated client: EchoClient::new(transport)
let response = grpc
    .unary(
        tonic::Request::new(EchoRequest { message: "hi".into() }),
        "/echo.Echo/Echo".parse()?,
        tonic::codec::ProstCodec::default(),
    )
    .await?;
```

Why it is shaped this way (each point is forced, not chosen):

- **`AsyncTcpStream` is used directly.** Hyper 1.x's `client::conn` handshake
  bounds are `Read + Write + Unpin` with **no `Send`**, so the shard-local stream
  needs no wrapper and no `tokio_util::compat` step.
- **The connection task needs its own executor.** `MinissHyperExecutor` only
  implements `hyper::rt::Executor<F>` for `F: Send`, which is enough for the
  *server* (Hyper's server per-stream task does not own the stream). Hyper's
  client connection task carries the I/O inside it, so with a `!Send` stream the
  task is `!Send` and Rust coherence forbids a second overlapping impl on the
  same type. `MinissLocalHyperExecutor` is that `!Send` executor: everything goes
  through `spawn_local` on the creating shard.
- **No `tonic::transport` piece is used.** Not the `Channel`, not the
  `Endpoint`, not `connect_with_connector` — those are `Send`-bound and carry a
  background driver with its own retry/balance policy. Tonic's
  `client::GrpcService` trait is the only seam needed, and `MinissGrpcTransport`
  implements it directly.
- **The request URI is completed here.** Tonic's origin-less path
  (`Grpc::new(inner)`, what generated `Client::new` uses) leaves the request URI
  relative; Hyper's h2 client emits `:authority` from the URI, so the transport
  fills scheme + authority from the endpoint it dialed. That is why
  `EchoClient::new(transport)` works without `with_origin`.

### Semantics mapping (AGENTS.md MUST #10)

The full table lives on `MinissGrpcTransport` and `MinissLocalHyperExecutor` in
`src/grpc.rs` / `src/hyper_rt.rs`. Summary:

| Source semantics | miniss semantics | Blocking/wait difference | Pin |
| --- | --- | --- | --- |
| `Endpoint::connect()` + `Channel` background task, lazy dial, retry | `MinissGrpcTransport::connect` dials once; the HTTP/2 task runs on the calling shard | `async fn` bounded by the caller's timeout; never blocks the shard | `tonic_client_unary_echo_runs_without_a_tokio_runtime` |
| Connect bound | miniss timer wheel (`timer::timeout`) | fails with `ConnectTimeout`, no `block_on`/`spawn_blocking` | `connect_is_bounded_by_the_caller_timeout` |
| Connect failures | typed `MinissGrpcClientError::Connect` | immediate, no retry | `connect_to_a_closed_port_reports_the_connect_error` |
| `Channel` is `Send + Sync` | transport is `Clone` but **`!Send`** (connection task holds a shard-local stream) | refused on the control plane instead of migrating | `grpc_client_transport_is_shard_affine_not_send`, `connect_outside_a_worker_shard_is_refused` |
| Multiplexing over one connection | same (Hyper h2) | one boxed future per call, no lock | `concurrent_unary_calls_share_one_connection` |
| Transport error → `Status` | `GrpcService::Error = hyper::Error`, mapped by `Grpc` | no difference | `unary_against_a_dead_server…` (see the closed-port pin above; the same mapping) |

### Out of scope for the client leg

- `tonic::transport::Endpoint` / `Channel` / `connect_with_connector` —
  `Send`-bound connector contract plus a background balance/retry task.
- TLS via `tokio-rustls` (needs a Tokio reactor); gRPC-over-TLS is not claimed.
- DNS resolution (dial a numeric `SocketAddr`), retries/hedging, load
  balancing, per-call deadlines (wrap calls in `timer::timeout` yourself).
- Using the client from the control plane: `MultiCoreRuntime::spawn_local` and
  therefore the client require a worker shard. On the control plane the transport
  returns `MinissGrpcClientError::NotOnWorkerShard` rather than pretending.

## What `ShardLocal` guarantees (and its limits)

`ShardLocal<T>` stores `T` in a per-shard thread-local registry. The handle
contains only the owning `ThreadId` and an index, so it is **automatically**
`Send + Sync` even when `T` is not (`Rc<RefCell<_>>`, `Cell<_>`, …). There is no
`unsafe impl` anywhere in `src/grpc.rs`.

- Access (`with` / `with_mut`) first asserts the calling thread is the owning
  shard; a foreign thread panics before touching `T`.
- Dropping a handle never touches `T`, so an unwind on a foreign thread cannot
  race an `Rc` refcount (the original soundness bug).
- The registry entry lives until the owning worker thread exits. It is not
  reference-counted, so creating unbounded numbers of `ShardLocal`s on one
  long-lived shard grows memory; construct one per service, in the factory.
- `with`/`with_mut` hold the registry borrow for the duration of the closure;
  do not nest a `with_mut` on the same shard inside another `with`/`with_mut`.

## Port contract

Each worker core binds its own `SO_REUSEPORT` listener. If the configured
address uses port `0`, the port is resolved **once** at startup (shard 0's
listener is bound on the calling thread and held until shard 0 takes over) and
every shard binds that same concrete port. `MinissServerHandle::local_addr`
returns the resolved address, never `:0`.

If any later shard fails to spawn or bind, `serve` signals stop, drains the
already-started shards within `drain_timeout`, and returns a bounded error. It
does not leak listener tasks.

## Evidence

- `tests/tonic_grpc_client.rs` — **the client leg**: Tonic unary plus all three
  streaming flavors end to end against `MinissGrpcServer` on loopback with no
  Tokio runtime, the connect bound (`ConnectTimeout`), the connect error mapping,
  the control-plane refusal, `!Send`/`Clone` surface pins, and 8 concurrent RPCs
  multiplexed on one connection; every wait bounded, no `#[ignore]`.
- `tests/tonic_tower_compat.rs` — `service_fn`, `ServiceBuilder`, `MinissTimeoutLayer`,
  `tonic::service::interceptor`, `BoxCloneService`, `Either`, `ServiceExt`, error mapping.
- `tests/microservice_ux_test.rs` — full two-core microservice with `ShardLocal`
  state, `MinissTimeoutLayer`, `ShardConcurrencyLimitLayer`.
- `tests/tonic_grpc.rs` — HTTP/2 unary RPC, faults, multi-core `SO_REUSEPORT`.
- `tests/grpc_soundness_probe.rs` — adversarial probes proving non-`Send` state
  cannot cross the `Send` boundary and that port 0 resolves once.
- `tests/tokio_io_native.rs` — the native `tokio::io` impls on `AsyncTcpStream`
  (roundtrip without `Compat`, `SHUT_WR` EOF, vectored writes) plus the
  miniss-name pins for the listener, the datagram socket, `timer`, `sync` and
  `spawn_local`; every wait bounded by `timer::timeout`, `!Send`/`Unpin`/trait
  surface pinned at compile time.
- `tests/sync_primitives.rs` — the shard-local `sync` primitives.
