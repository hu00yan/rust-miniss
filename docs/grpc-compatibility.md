# Tonic + Tower compatibility matrix

This document is the honest contract for what `rust_miniss::grpc` supports, what
is only partially supported, and what is explicitly out of scope. It is written
for someone porting a Tokio/Hyper/Tonic service onto the miniss thread-per-core
runtime.

Scope of this adapter: **server-side gRPC over HTTP/2, on a thread-per-core
runtime.** It is deliberately not a general-purpose Tower runtime.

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
| `serve_grpc_connection` / `grpc_http2_builder` | Supported | Manual wiring for a single already-accepted connection. |
| Hyper `http2::Builder` + `MinissHyperExecutor`/`MinissHyperTimer` | Supported | The executor/timer bridge used by the above. |
| Tonic **generated** services incl. streaming (server/client/bidi) | Partial | Compatible by construction — generated code is an ordinary `tower_service::Service<Request<BoxBody>>` — but this repository ships no `protoc` codegen, so it is not exercised end to end here. Plug a generated service into `tonic::service::Routes`. |
| `tower::util::BoxService` | Partial | It is **not `Clone`**, so it cannot be the top-level service passed to `serve` (the stack clones per connection). Wrap with `tower::util::BoxCloneService` instead. Its `BoxError` error type is directly supported. |
| HTTP/1.1 request handling | Partial | `serve_grpc_connection` builds an **HTTP/2** connection (gRPC needs HTTP/2). For plain HTTP use the `http` module, not this adapter. |
| `tower::timeout::Timeout` / `tower-http::timeout::TimeoutLayer` | Out of scope | Uses `tokio::time`, which panics without a Tokio reactor. Use `MinissTimeoutLayer`. |
| `tower::limit::ConcurrencyLimitLayer` / `RateLimitLayer` | Out of scope | Backed by a global `tokio::sync::Semaphore`/shared state. Use `ShardConcurrencyLimitLayer` for concurrency; rate limiting is not provided. |
| `tower::buffer::{Buffer, BufferLayer}` | Out of scope | Spawns a worker via `tokio::spawn` and uses a global queue; violates the no-runtime-in-hot-path / bounded-shard rule. |
| `tower::retry`, `tower::hedge` | Out of scope | Need timers/clocks and usually `Buffer`. |
| `tower::load`, `tower::balance`, `tower::discover`, `tower::ready_cache`, `tower::reconnect`, `tower::steer` | Out of scope | Multi-endpoint / control-plane routing, outside the shard-local request path. |
| `tower::spawn_ready`, `tower::make::MakeService` | Out of scope | Tokio-spawn oriented. |
| `tower-http` middleware (trace, cors, compression, auth, …) | Out of scope | Not tested/supported here. Purely synchronous `http`-only layers may work, but that is at the user's own risk. |
| `axum` on Hyper | Out of scope | A separate HTTP router stack; not wired to this adapter. |
| Tonic client (`tonic::transport::Channel`) | Out of scope | This adapter is server-side. Use `AsyncTcpStream` + `h2`/`hyper` or the existing client utilities. |
| TLS (`grpc-over-TLS`) | Out of scope | See the `tls` feature for raw TLS; gRPC-over-TLS negotiation is not part of this adapter. |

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

- `tests/tonic_tower_compat.rs` — `service_fn`, `ServiceBuilder`, `MinissTimeoutLayer`,
  `tonic::service::interceptor`, `BoxCloneService`, `Either`, `ServiceExt`, error mapping.
- `tests/microservice_ux_test.rs` — full two-core microservice with `ShardLocal`
  state, `MinissTimeoutLayer`, `ShardConcurrencyLimitLayer`.
- `tests/tonic_grpc.rs` — HTTP/2 unary RPC, faults, multi-core `SO_REUSEPORT`.
- `tests/grpc_soundness_probe.rs` — adversarial probes proving non-`Send` state
  cannot cross the `Send` boundary and that port 0 resolves once.
