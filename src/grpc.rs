//! Native Tonic gRPC and Tower integration for rust-miniss.
//!
//! Provides thread-per-core, zero-lock gRPC serving on top of Hyper 1.0 HTTP/2,
//! Tower service abstractions, shard-local concurrency limiting with zero atomics,
//! and native miniss-backed timeout middleware.
//!
//! # Architecture audit
//!
//! This adapter introduces **no** shared mutable state, locks, or atomics on the
//! request path:
//!
//! - [`ShardLocalTowerService`] / [`TonicRoutesService`] are stateless bridges; they
//!   clone the inner service per call, and that clone happens on the owning shard.
//! - [`MinissGrpcServer`] calls the `factory` once per core **on that core's worker
//!   thread**, so every value it builds (store, limiter, timer layer) is shard-local.
//!   The only cross-thread traffic is the control-plane readiness handshake and the
//!   bounded(1) shutdown signal at startup/teardown — never per request.
//! - [`ShardConcurrencyLimit`] keeps its `Cell<usize>` counter and `VecDeque<Waker>`
//!   queue in a [`ShardLocal`] registry entry; clones share the owning shard's
//!   state and permits are released from the in-flight future's `Drop`, with no
//!   atomics. A permit dropped on a **foreign** thread routes its release back to
//!   the owning shard through the bounded [`CoreMessage::OwnerRelease`] inbox
//!   (AGENTS.md MUST #9, findings #68); the hot path is unchanged.
//! - [`ShardLocal`] stores non-`Send` state (for example `Rc<RefCell<_>>`) in a
//!   per-shard thread-local registry and hands out only a `Send` handle. Accessing
//!   the value from a foreign thread aborts before the value is touched, and
//!   dropping a handle never touches the value at all.
//! - [`MinissTimeout`] uses the miniss timer wheel directly; it creates no Tokio
//!   runtime and performs no `block_on`/`spawn_blocking`.
//!
//! This module contains **no `unsafe impl Send`/`Sync`**. Shard-local state never
//! crosses the `Send` boundary: only [`ShardLocal`] handles do. See
//! `docs/grpc-compatibility.md` for the supported Tonic/Tower surface.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use pin_project_lite::pin_project;

use crate::hyper_rt::{MinissHyperExecutor, MinissHyperTimer, MinissLocalHyperExecutor};
use crate::multicore::{CoreHandle, CoreMessage, MultiCoreRuntime};

// ---------------------------------------------------------------------------
// Protobuf Message Definitions (Pure Rust without protoc)
// ---------------------------------------------------------------------------

/// Pure Rust gRPC echo request protobuf message.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct EchoRequest {
    #[prost(string, tag = "1")]
    pub message: String,
}

/// Pure Rust gRPC echo response protobuf message.
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct EchoResponse {
    #[prost(string, tag = "1")]
    pub message: String,
}

/// Boxed server-streaming response body of the streaming `echo.Echo` methods.
///
/// The type is named (instead of an `impl Stream`) because Tonic's
/// `ServerStreamingService`/`StreamingService` require an associated
/// `ResponseStream` type, and because it lets both flavors share one shape. It
/// is exactly the erasure Tonic's **generated** code performs
/// (`Pin<Box<dyn Stream<Item = Result<M, Status>> + Send>>`).
pub type EchoResponseStream =
    Pin<Box<dyn futures::Stream<Item = Result<EchoResponse, tonic::Status>> + Send>>;

/// Service trait for Echo RPC handlers.
///
/// `echo` is the unary method (`/echo.Echo/Echo`). The three streaming methods
/// have default bodies so an existing unary-only implementation keeps working;
/// they exist so this repository can exercise the client leg of Tonic's
/// **generated** streaming surface end to end without a `protoc` dependency
/// (see `docs/grpc-compatibility.md`):
///
/// | Method | RPC shape | Path | Default semantics |
/// | --- | --- | --- | --- |
/// | `echo` | unary | `/echo.Echo/Echo` | reply with the request message |
/// | `echo_expand` | server-streaming | `/echo.Echo/EchoExpand` | one response per character of the request message |
/// | `echo_collect` | client-streaming | `/echo.Echo/EchoCollect` | one response holding every received message concatenated in order |
/// | `echo_chat` | bidirectional | `/echo.Echo/EchoChat` | echo each received message back as it arrives |
pub trait Echo: Send + Sync + 'static {
    fn echo(
        &self,
        request: tonic::Request<EchoRequest>,
    ) -> impl Future<Output = Result<tonic::Response<EchoResponse>, tonic::Status>> + Send;

    /// Server-streaming echo: one `EchoResponse` per character.
    //
    // `clippy::result_large_err`: the `Err` type is `tonic::Status` (176 bytes),
    // which is the wire-level error type of the generated-code contract. Boxing
    // it would change the shape every Tonic service and client expects, so the
    // lint is allowed here rather than worked around.
    #[allow(clippy::result_large_err)]
    fn echo_expand(
        &self,
        request: tonic::Request<EchoRequest>,
    ) -> impl Future<Output = Result<tonic::Response<EchoResponseStream>, tonic::Status>> + Send
    {
        async move {
            let message = request.into_inner().message;
            let mut responses: Vec<Result<EchoResponse, tonic::Status>> =
                Vec::with_capacity(message.chars().count());
            for character in message.chars() {
                responses.push(Ok(EchoResponse {
                    message: character.to_string(),
                }));
            }
            let stream: EchoResponseStream = Box::pin(futures::stream::iter(responses));
            Ok(tonic::Response::new(stream))
        }
    }

    /// Client-streaming echo: concatenate every received message into one.
    fn echo_collect(
        &self,
        request: tonic::Request<tonic::codec::Streaming<EchoRequest>>,
    ) -> impl Future<Output = Result<tonic::Response<EchoResponse>, tonic::Status>> + Send {
        async move {
            use futures::StreamExt;

            let mut inbound = request.into_inner();
            let mut collected = String::new();
            while let Some(message) = inbound.next().await {
                collected.push_str(&message?.message);
            }
            Ok(tonic::Response::new(EchoResponse { message: collected }))
        }
    }

    /// Bidirectional echo: each received message is echoed back as it arrives.
    //
    // `clippy::result_large_err`: same reason as `echo_expand` — the item type
    // is `Result<EchoResponse, tonic::Status>`, Tonic's own stream item shape.
    #[allow(clippy::result_large_err)]
    fn echo_chat(
        &self,
        request: tonic::Request<tonic::codec::Streaming<EchoRequest>>,
    ) -> impl Future<Output = Result<tonic::Response<EchoResponseStream>, tonic::Status>> + Send
    {
        async move {
            use futures::StreamExt;

            let outbound: EchoResponseStream = Box::pin(request.into_inner().map(|message| {
                message.map(|request| EchoResponse {
                    message: request.message,
                })
            }));
            Ok(tonic::Response::new(outbound))
        }
    }
}

/// Default echo implementation that returns the incoming message unmodified.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultEcho;

impl Echo for DefaultEcho {
    async fn echo(
        &self,
        request: tonic::Request<EchoRequest>,
    ) -> Result<tonic::Response<EchoResponse>, tonic::Status> {
        let msg = request.into_inner().message;
        Ok(tonic::Response::new(EchoResponse { message: msg }))
    }
}

/// A pure-Rust Tonic server for the `echo.Echo` gRPC service.
#[derive(Clone, Debug)]
pub struct EchoServer<T> {
    inner: T,
}

impl<T: Echo + Clone> EchoServer<T> {
    pub fn new(inner: T) -> Self {
        Self { inner }
    }
}

impl<T> tonic::server::NamedService for EchoServer<T> {
    const NAME: &'static str = "echo.Echo";
}

struct EchoUnary<T> {
    inner: T,
}

impl<T: Echo + Clone> tonic::server::UnaryService<EchoRequest> for EchoUnary<T> {
    type Response = EchoResponse;
    type Future =
        Pin<Box<dyn Future<Output = Result<tonic::Response<EchoResponse>, tonic::Status>> + Send>>;

    fn call(&mut self, request: tonic::Request<EchoRequest>) -> Self::Future {
        let inner = self.inner.clone();
        Box::pin(async move { inner.echo(request).await })
    }
}

struct EchoExpand<T> {
    inner: T,
}

impl<T: Echo + Clone> tonic::server::ServerStreamingService<EchoRequest> for EchoExpand<T> {
    type Response = EchoResponse;
    type ResponseStream = EchoResponseStream;
    type Future = Pin<
        Box<dyn Future<Output = Result<tonic::Response<EchoResponseStream>, tonic::Status>> + Send>,
    >;

    fn call(&mut self, request: tonic::Request<EchoRequest>) -> Self::Future {
        let inner = self.inner.clone();
        Box::pin(async move { inner.echo_expand(request).await })
    }
}

struct EchoCollect<T> {
    inner: T,
}

impl<T: Echo + Clone> tonic::server::ClientStreamingService<EchoRequest> for EchoCollect<T> {
    type Response = EchoResponse;
    type Future =
        Pin<Box<dyn Future<Output = Result<tonic::Response<EchoResponse>, tonic::Status>> + Send>>;

    fn call(
        &mut self,
        request: tonic::Request<tonic::codec::Streaming<EchoRequest>>,
    ) -> Self::Future {
        let inner = self.inner.clone();
        Box::pin(async move { inner.echo_collect(request).await })
    }
}

struct EchoChat<T> {
    inner: T,
}

impl<T: Echo + Clone> tonic::server::StreamingService<EchoRequest> for EchoChat<T> {
    type Response = EchoResponse;
    type ResponseStream = EchoResponseStream;
    type Future = Pin<
        Box<dyn Future<Output = Result<tonic::Response<EchoResponseStream>, tonic::Status>> + Send>,
    >;

    fn call(
        &mut self,
        request: tonic::Request<tonic::codec::Streaming<EchoRequest>>,
    ) -> Self::Future {
        let inner = self.inner.clone();
        Box::pin(async move { inner.echo_chat(request).await })
    }
}

impl<T> tower_service::Service<http::Request<tonic::body::BoxBody>> for EchoServer<T>
where
    T: Echo + Clone + Send + Sync + 'static,
{
    type Response = http::Response<tonic::body::BoxBody>;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<tonic::body::BoxBody>) -> Self::Future {
        let path = req.uri().path().to_owned();
        let inner = self.inner.clone();

        Box::pin(async move {
            match path.as_str() {
                "/echo.Echo/Echo" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                    let method = EchoUnary { inner };
                    let response = grpc.unary(method, req).await;
                    Ok(response)
                }
                "/echo.Echo/EchoExpand" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                    let method = EchoExpand { inner };
                    let response = grpc.server_streaming(method, req).await;
                    Ok(response)
                }
                "/echo.Echo/EchoCollect" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                    let method = EchoCollect { inner };
                    let response = grpc.client_streaming(method, req).await;
                    Ok(response)
                }
                "/echo.Echo/EchoChat" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                    let method = EchoChat { inner };
                    let response = grpc.streaming(method, req).await;
                    Ok(response)
                }
                _ => {
                    let mut res = http::Response::new(tonic::body::empty_body());
                    *res.status_mut() = http::StatusCode::OK;
                    res.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static("application/grpc"),
                    );
                    res.headers_mut().insert(
                        "grpc-status",
                        http::HeaderValue::from_static("12"), // UNIMPLEMENTED
                    );
                    res.headers_mut().insert(
                        "grpc-message",
                        http::HeaderValue::from_static("service or method not implemented"),
                    );
                    Ok(res)
                }
            }
        })
    }
}

// ---------------------------------------------------------------------------
// ShardLocalTowerService
// ---------------------------------------------------------------------------

/// Clean, zero-lock adapter that bridges a Tower [`Service`][tower_service::Service]
/// to a Hyper [`Service`][hyper::service::Service].
#[derive(Clone, Debug)]
pub struct ShardLocalTowerService<S> {
    inner: S,
}

impl<S> ShardLocalTowerService<S> {
    pub fn new(inner: S) -> Self {
        Self { inner }
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    pub fn into_inner(self) -> S {
        self.inner
    }
}

pin_project! {
    /// Future returned by [`ShardLocalTowerService`].
    pub struct ShardLocalTowerFuture<S, Req>
    where
        S: tower_service::Service<Req>,
    {
        service: Option<S>,
        request: Option<Req>,
        #[pin]
        calling: Option<S::Future>,
    }
}

impl<S, Req> Future for ShardLocalTowerFuture<S, Req>
where
    S: tower_service::Service<Req>,
{
    type Output = Result<S::Response, S::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();

        loop {
            if let Some(fut) = this.calling.as_mut().as_pin_mut() {
                return fut.poll(cx);
            }

            let svc = this
                .service
                .as_mut()
                .expect("ShardLocalTowerFuture polled after completion");
            match svc.poll_ready(cx) {
                Poll::Ready(Ok(())) => {
                    let req = this.request.take().expect("request already consumed");
                    let mut svc = this.service.take().expect("service already consumed");
                    let fut = svc.call(req);
                    this.calling.set(Some(fut));
                }
                Poll::Ready(Err(err)) => {
                    this.service.take();
                    this.request.take();
                    return Poll::Ready(Err(err));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl<S, Req> hyper::service::Service<Req> for ShardLocalTowerService<S>
where
    S: tower_service::Service<Req> + Clone,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = ShardLocalTowerFuture<S, Req>;

    fn call(&self, req: Req) -> Self::Future {
        ShardLocalTowerFuture {
            service: Some(self.inner.clone()),
            request: Some(req),
            calling: None,
        }
    }
}

// ---------------------------------------------------------------------------
// TonicRoutesService & HTTP/2 gRPC Helpers
// ---------------------------------------------------------------------------

/// Adapter to run Tonic services (such as [`tonic::service::Routes`]) on Hyper's HTTP/2 server.
///
/// It boxes incoming Hyper `Request<Incoming>` bodies into `Request<tonic::body::BoxBody>`
/// and routes calls through the shard-local Tower bridge.
#[derive(Clone, Debug)]
pub struct TonicRoutesService<S> {
    inner: S,
}

impl<S> TonicRoutesService<S> {
    pub fn new(service: S) -> Self {
        Self { inner: service }
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    pub fn into_inner(self) -> S {
        self.inner
    }
}

/// Trait for converting service errors into gRPC HTTP responses with status metadata.
pub trait IntoGrpcResponse {
    fn into_grpc_response(self) -> http::Response<tonic::body::BoxBody>;
}

impl IntoGrpcResponse for Infallible {
    fn into_grpc_response(self) -> http::Response<tonic::body::BoxBody> {
        match self {}
    }
}

impl IntoGrpcResponse for tonic::Status {
    fn into_grpc_response(self) -> http::Response<tonic::body::BoxBody> {
        self.into_http()
    }
}

impl IntoGrpcResponse for Box<dyn std::error::Error + Send + Sync> {
    fn into_grpc_response(self) -> http::Response<tonic::body::BoxBody> {
        tonic::Status::from_error(self).into_http()
    }
}

impl IntoGrpcResponse for Box<dyn std::error::Error> {
    fn into_grpc_response(self) -> http::Response<tonic::body::BoxBody> {
        tonic::Status::internal(self.to_string()).into_http()
    }
}

impl IntoGrpcResponse for std::io::Error {
    fn into_grpc_response(self) -> http::Response<tonic::body::BoxBody> {
        tonic::Status::internal(self.to_string()).into_http()
    }
}

impl<E: IntoGrpcResponse> IntoGrpcResponse for MinissTimeoutError<E> {
    fn into_grpc_response(self) -> http::Response<tonic::body::BoxBody> {
        match self {
            MinissTimeoutError::Timeout => {
                tonic::Status::deadline_exceeded("request timed out").into_http()
            }
            MinissTimeoutError::Inner(e) => e.into_grpc_response(),
        }
    }
}

pin_project! {
    /// Future produced by [`TonicRoutesService`].
    pub struct TonicRoutesFuture<S>
    where
        S: tower_service::Service<http::Request<tonic::body::BoxBody>>,
    {
        #[pin]
        inner: ShardLocalTowerFuture<S, http::Request<tonic::body::BoxBody>>,
    }
}

impl<S> Future for TonicRoutesFuture<S>
where
    S: tower_service::Service<
            http::Request<tonic::body::BoxBody>,
            Response = http::Response<tonic::body::BoxBody>,
        > + Clone,
    S::Error: IntoGrpcResponse,
{
    type Output = Result<http::Response<tonic::body::BoxBody>, Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.inner.poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(resp)) => Poll::Ready(Ok(resp)),
            Poll::Ready(Err(err)) => Poll::Ready(Ok(err.into_grpc_response())),
        }
    }
}

impl<S> hyper::service::Service<http::Request<hyper::body::Incoming>> for TonicRoutesService<S>
where
    S: tower_service::Service<
            http::Request<tonic::body::BoxBody>,
            Response = http::Response<tonic::body::BoxBody>,
        > + Clone,
    S::Error: IntoGrpcResponse,
{
    type Response = http::Response<tonic::body::BoxBody>;
    type Error = Infallible;
    type Future = TonicRoutesFuture<S>;

    fn call(&self, req: http::Request<hyper::body::Incoming>) -> Self::Future {
        let req = req.map(tonic::body::boxed);
        TonicRoutesFuture {
            inner: ShardLocalTowerFuture {
                service: Some(self.inner.clone()),
                request: Some(req),
                calling: None,
            },
        }
    }
}

/// Helper to construct a Hyper HTTP/2 server builder configured with [`MinissHyperExecutor`]
/// and [`MinissHyperTimer`].
pub fn grpc_http2_builder(
    runtime: Arc<MultiCoreRuntime>,
) -> hyper::server::conn::http2::Builder<MinissHyperExecutor> {
    configured_grpc_builder(MinissHyperExecutor::new(runtime))
}

pub(crate) fn configured_grpc_builder<E>(executor: E) -> hyper::server::conn::http2::Builder<E> {
    let mut builder = hyper::server::conn::http2::Builder::new(executor);
    builder.timer(MinissHyperTimer);
    builder.max_concurrent_streams(256);
    builder.initial_connection_window_size(1 << 20); // 1 MiB
    builder.initial_stream_window_size(1 << 20); // 1 MiB
    builder.max_frame_size(1 << 14); // 16 KiB
    builder.max_header_list_size(8 * 1024); // 8 KiB
    builder.keep_alive_interval(Some(Duration::from_secs(30)));
    builder.keep_alive_timeout(Duration::from_secs(10));
    builder
}

/// Helper to serve a gRPC connection on an I/O stream using Tonic routes and miniss runtime.
///
/// Low-level path: the executor is unscoped, so Hyper child tasks are not
/// supervised by a connection cancel scope and do not extend any server
/// completion watch. The supervised path is [`MinissGrpcServer`]/[`Router`].
pub fn serve_grpc_connection<I, S>(
    runtime: Arc<MultiCoreRuntime>,
    io: I,
    routes: S,
) -> hyper::server::conn::http2::Connection<I, TonicRoutesService<S>, MinissHyperExecutor>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + 'static,
    S: tower_service::Service<
            http::Request<tonic::body::BoxBody>,
            Response = http::Response<tonic::body::BoxBody>,
        > + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
    S::Error: IntoGrpcResponse + Send + 'static,
{
    let builder = grpc_http2_builder(runtime);
    let service = TonicRoutesService::new(routes);
    builder.serve_connection(io, service)
}

// ---------------------------------------------------------------------------
// MinissGrpcTransport (client leg)
// ---------------------------------------------------------------------------

/// Default bound for establishing a [`MinissGrpcTransport`] (TCP connect plus
/// the Hyper HTTP/2 client handshake).
pub const DEFAULT_GRPC_CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Failures of the gRPC client leg.
///
/// Every variant is a bounded, immediate answer: connecting, handshaking and
/// admitting the connection driver all finish or fail within the caller's
/// bound, so a wrong address or a wedged peer never turns into a hang.
#[derive(Debug, thiserror::Error)]
pub enum MinissGrpcClientError {
    /// The client was created outside a worker shard. The connection task owns
    /// the (shard-affine) stream, so it can only live on the shard that would
    /// poll it; there is no legal place to put it otherwise.
    #[error(
        "gRPC client connections are shard-affine: create them on a worker shard \
         (MultiCoreRuntime::start_on / spawn_local), never on the control plane"
    )]
    NotOnWorkerShard,

    /// The connect + handshake did not complete within the caller's bound.
    #[error("gRPC client connect to {addr} did not complete within {timeout:?}")]
    ConnectTimeout {
        addr: std::net::SocketAddr,
        timeout: Duration,
    },

    /// The TCP connect failed (refused, unreachable, …).
    #[error("gRPC client connect to {addr} failed: {source}")]
    Connect {
        addr: std::net::SocketAddr,
        #[source]
        source: std::io::Error,
    },

    /// The HTTP/2 client handshake failed against `addr`.
    ///
    /// Both halves of the handshake land here: a transport/h2 error, and a peer
    /// whose first frame is not HTTP/2 at all (findings #69). The address and the
    /// concrete cause are in the error because the alternative — a later
    /// `Code::Cancelled` from the first RPC — names neither (UX-2).
    #[error("gRPC HTTP/2 handshake with {addr} failed: {cause}")]
    Handshake {
        addr: std::net::SocketAddr,
        #[source]
        cause: Box<dyn std::error::Error + Send + Sync>,
    },

    /// The connection driver task could not be admitted on this shard (bounded
    /// local queue exhausted, or the runtime is shutting down).
    #[error("gRPC client connection driver was not admitted on this shard: {0}")]
    Admission(String),
}

/// A shard-local gRPC client connection.
///
/// One TCP stream, one Hyper HTTP/2 client connection, one Tonic dispatcher —
/// **no Tokio runtime anywhere**. The stream is a plain
/// [`crate::net::AsyncTcpStream`], which already implements `hyper::rt::Read`
/// and `hyper::rt::Write`; Hyper's client handshake bounds are `Read + Write +
/// Unpin` with **no `Send`**, so the connection task is `!Send` and is driven by
/// [`MinissLocalHyperExecutor`] on the shard that created it.
///
/// Use it directly with [`tonic::client::Grpc`], or hand it to a Tonic
/// **generated** client (`EchoClient::new(transport)`) — the `GrpcService` impl
/// below completes the relative request URI Tonic produces when it has no
/// origin, so the generated `new(inner)` path needs no endpoint URI.
///
/// ```no_run
/// use std::sync::Arc;
/// use rust_miniss::grpc::{EchoRequest, EchoResponse, MinissGrpcTransport};
/// # use rust_miniss::MultiCoreRuntime;
/// # async fn run(runtime: Arc<MultiCoreRuntime>, addr: std::net::SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
/// let transport = MinissGrpcTransport::connect(&runtime, addr).await?;
/// let mut grpc = tonic::client::Grpc::new(transport);
/// // Naming both message types is what lets `Grpc::unary`'s `Decode` be inferred.
/// let codec: tonic::codec::ProstCodec<EchoRequest, EchoResponse> = Default::default();
/// let response = grpc
///     .unary(
///         tonic::Request::new(EchoRequest { message: "hi".into() }),
///         "/echo.Echo/Echo".parse()?,
///         codec,
///     )
///     .await?;
/// assert_eq!(response.into_inner().message, "hi");
/// # Ok(()) }
/// ```
///
/// # Semantics mapping (AGENTS.md MUST #10)
///
/// | Source semantics (`tonic::transport::Channel`) | miniss semantics ([`MinissGrpcTransport`]) | Blocking/wait difference | Pin |
/// | --- | --- | --- | --- |
/// | `Endpoint::connect()` dials lazily, retries per balance policy, keeps a background connection task | Dial once, no retry, no balancing; `connect` returns only after **both** halves of the HTTP/2 handshake (our preface flushed *and* the peer's SETTINGS frame seen), and the connection task then runs on the calling shard | `connect` is an `async fn` bounded by the caller's timeout; it never blocks the shard thread | `tonic_client_unary_echo_runs_without_a_tokio_runtime` (success path) + `connect_to_a_non_h2_peer_fails_at_connect_with_the_address` (the handshake half) |
/// | `Channel` is `Clone + Send + Sync` and usable from any task | Transport is `Clone` but **`!Send`**: it belongs to one shard (the connection task holds that shard's stream) | Cloning does not spawn or block; it duplicates Hyper's `SendRequest` handle | `grpc_client_transport_is_shard_affine_not_send` |
/// | Requests multiplex over one HTTP/2 connection | Same — Hyper's h2 client multiplexes on the same connection | One boxed future per call, no lock | `concurrent_unary_calls_share_one_connection` |
/// | `Channel` reports transport errors as `tonic::Status` (`Unavailable`) | [`tonic::client::Grpc`] maps the same `hyper::Error` to `Status` through `GrpcService::Error`, and a gRPC trailer status arrives as `Err(Status)` | No difference | `unimplemented_method_reports_a_tonic_status_not_a_hang` (gRPC status) + `connect_to_a_closed_port_reports_the_connect_error` (transport) |
/// | DNS resolution, TLS, retries, timeouts, load balancing | **Out of scope** (see `docs/grpc-compatibility.md`): dial a numeric `SocketAddr`, terminate TLS elsewhere, wrap calls in [`crate::timer::timeout`] | — | — |
#[derive(Clone)]
pub struct MinissGrpcTransport {
    sender: hyper::client::conn::http2::SendRequest<tonic::body::BoxBody>,
    origin: http::Uri,
    /// The connection task owns a `!Send` stream on the creating shard, so the
    /// handle is deliberately `!Send` too (same marker as `AsyncTcpStream`):
    /// moving it to another core would turn every request into a cross-shard
    /// wakeup of a task that can never run there (AGENTS.md MUST #3/#4).
    _shard_affine: PhantomData<std::rc::Rc<()>>,
}

impl MinissGrpcTransport {
    /// Connects to `addr` with [`DEFAULT_GRPC_CLIENT_CONNECT_TIMEOUT`].
    ///
    /// Must be called from a worker shard ([`MultiCoreRuntime::start_on`] or a
    /// `spawn_local` task); the connection task is admitted with `spawn_local`.
    pub async fn connect(
        runtime: &Arc<MultiCoreRuntime>,
        addr: std::net::SocketAddr,
    ) -> Result<Self, MinissGrpcClientError> {
        Self::connect_with_timeout(runtime, addr, DEFAULT_GRPC_CLIENT_CONNECT_TIMEOUT).await
    }

    /// Connects to `addr`, bounding the whole establish (TCP connect + HTTP/2
    /// handshake) with the miniss timer wheel.
    ///
    /// `Ok` means the HTTP/2 handshake **completed**: our preface was flushed and
    /// the peer answered with its mandatory SETTINGS frame
    /// ([`crate::hyper_rt::HandshakeRole::Client`]). A peer that accepts TCP but
    /// does not speak HTTP/2 (a wrong port, an HTTP/1.1 or TLS listener) therefore
    /// fails here with [`MinissGrpcClientError::Handshake`] naming the address and
    /// the cause, instead of connecting and failing the first RPC with a bare
    /// `Code::Cancelled` (findings #69 / UX-2).
    ///
    /// On success the HTTP/2 connection future is admitted on the calling shard
    /// and keeps running; dropping every clone of the transport closes Hyper's
    /// dispatch channel and the connection task then finishes on its own, logging
    /// any driver error with the peer address.
    pub async fn connect_with_timeout(
        runtime: &Arc<MultiCoreRuntime>,
        addr: std::net::SocketAddr,
        timeout: Duration,
    ) -> Result<Self, MinissGrpcClientError> {
        if crate::cpu::current_core_id().is_none() {
            return Err(MinissGrpcClientError::NotOnWorkerShard);
        }

        let establish = async {
            let stream = crate::net::AsyncTcpStream::connect(addr)
                .await
                .map_err(|source| MinissGrpcClientError::Connect { addr, source })?;
            // Hyper's h2 client handshake returns once *our* preface is flushed;
            // the peer's SETTINGS frame is the other half of the handshake, so
            // the gate observes it on the stream Hyper is given.
            let (stream, handshake) = crate::hyper_rt::gate_http2_handshake(
                stream,
                crate::hyper_rt::HandshakeRole::Client,
            );
            let (sender, connection) = hyper::client::conn::http2::handshake(
                MinissLocalHyperExecutor::new(runtime.clone()),
                stream,
            )
            .await
            .map_err(|cause| MinissGrpcClientError::Handshake {
                addr,
                cause: Box::new(cause),
            })?;
            // `Ok` from `connect_with_timeout` means the HTTP/2 handshake really
            // completed — including the peer's mandatory first frame — not merely
            // that TCP connected (findings #69). Bounded by the caller's timeout,
            // which wraps this whole establish future.
            handshake
                .completed()
                .await
                .map_err(|cause| MinissGrpcClientError::Handshake {
                    addr,
                    cause: Box::new(cause),
                })?;
            Ok::<_, MinissGrpcClientError>((sender, connection))
        };

        // The bound covers the connect and the handshake together: the miniss
        // timer wheel cancels the pending establish instead of parking the
        // shard thread (no `block_on`, no `spawn_blocking`).
        let (sender, connection) = match crate::timer::timeout(timeout, establish).await {
            Ok(established) => established?,
            Err(_elapsed) => return Err(MinissGrpcClientError::ConnectTimeout { addr, timeout }),
        };

        // Hyper only makes progress while the connection future is polled; it
        // holds the stream, so it is a shard-local task, never a shipped one.
        //
        // The driver's error is *not* discarded (findings #69): dropping it left
        // the operator with a `Cancelled` on the next RPC and nothing in the log.
        runtime
            .spawn_local(async move {
                if let Err(error) = connection.await {
                    tracing::warn!(
                        addr = %addr,
                        error = %error,
                        "gRPC client connection driver ended with an error; in-flight and later \
                         RPCs on this transport will fail"
                    );
                }
            })
            .map_err(|error| MinissGrpcClientError::Admission(error.to_string()))?;

        Ok(Self {
            sender,
            origin: format!("http://{addr}")
                .parse()
                .expect("a socket address always forms a valid HTTP origin"),
            _shard_affine: PhantomData,
        })
    }

    /// The endpoint origin (`http://host:port`) every request URI is completed
    /// with.
    pub fn origin(&self) -> &http::Uri {
        &self.origin
    }

    /// Hyper's h2 client needs an authority to emit `:authority`. Tonic's
    /// origin-less path (`Grpc::new`) leaves the request URI relative, so fill
    /// the scheme and authority in from the endpoint we dialed.
    fn complete_uri(
        &self,
        mut request: http::Request<tonic::body::BoxBody>,
    ) -> http::Request<tonic::body::BoxBody> {
        if request.uri().scheme().is_some() && request.uri().authority().is_some() {
            return request;
        }
        let path = request
            .uri()
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| http::uri::PathAndQuery::from_static("/"));
        let mut parts = self.origin.clone().into_parts();
        parts.path_and_query = Some(path);
        if let Ok(uri) = http::Uri::from_parts(parts) {
            *request.uri_mut() = uri;
        }
        request
    }
}

impl tonic::client::GrpcService<tonic::body::BoxBody> for MinissGrpcTransport {
    type ResponseBody = hyper::body::Incoming;
    type Error = hyper::Error;
    type Future =
        Pin<Box<dyn Future<Output = Result<http::Response<hyper::body::Incoming>, hyper::Error>>>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.sender.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<tonic::body::BoxBody>) -> Self::Future {
        let request = self.complete_uri(request);
        // Hyper's `send_request` future type is opaque, so the tonic
        // `GrpcService::Future` associated type has to box it. The box is
        // deliberately not `Send`: the response future is polled on the shard
        // that owns the connection.
        Box::pin(self.sender.send_request(request))
    }
}

// ---------------------------------------------------------------------------
// MinissGrpcServer facade
// ---------------------------------------------------------------------------

/// Handle to a running [`MinissGrpcServer`], enabling graceful shutdown.
///
/// Dropping the handle signals shutdown (non-blocking). To wait for the drain
/// to complete, use [`MinissServerHandle::shutdown_with_timeout`] (blocking,
/// control plane) or await [`MinissServerHandle::wait_stopped`] (async).
pub struct MinissServerHandle {
    addr: std::net::SocketAddr,
    stop_tx: tokio::sync::broadcast::Sender<()>,
    /// Completion ownership covers accept loops, connections and Hyper child
    /// tasks. The watch closes only after all of their futures have dropped.
    done_rx: tokio::sync::watch::Receiver<()>,
}

impl MinissServerHandle {
    /// Returns the concrete local address the server is listening on.
    ///
    /// If the configured address used port 0, the ephemeral port is resolved
    /// once at startup and every shard binds that same concrete port; this
    /// method then returns the resolved address, never `:0`.
    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.addr
    }

    /// Signals all worker cores to stop accepting new connections and to drain
    /// in-flight connections within the configured `drain_timeout`.
    ///
    /// This is non-blocking. Use [`Self::shutdown_with_timeout`] (blocking) or
    /// await [`Self::wait_stopped`] (async) to also wait for the drain.
    pub fn shutdown(&self) {
        let _ = self.stop_tx.send(());
    }

    /// Signals shutdown and then blocks until all accept, connection and
    /// Hyper child tasks have exited, or `timeout` elapses. Returns `true`
    /// only when every server task drained before the deadline. Idempotent: calling it again after a completed
    /// drain keeps returning `true`.
    ///
    /// Blocks the calling thread for at most `timeout`; must not be called
    /// from a worker shard thread (the shard's own accept task could not make
    /// progress, so the wait could never observe it exit). Async callers
    /// should prefer `shutdown()` followed by awaiting
    /// [`crate::timer::timeout`] over [`Self::wait_stopped`].
    pub fn shutdown_with_timeout(&self, timeout: Duration) -> bool {
        assert_not_on_worker_shard("MinissServerHandle::shutdown_with_timeout");
        self.shutdown();
        drain_started_cores(&self.done_rx, timeout)
    }

    /// Resolves once every accept, connection and Hyper child task has exited — after a runtime
    /// shutdown (e.g. `install_graceful_signal_handler`), after [`Self::shutdown`], or
    /// once every accept loop has terminated on its own.
    ///
    /// Waker-driven and non-blocking: safe to await from any thread, including
    /// a worker shard. Each exited worker changes the watch value; the future
    /// completes when the watch closes (last completion owner dropped).
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
    /// | --- | --- | --- | --- |
    /// | Server completion | All server futures dropped, including Hyper children | Waker-driven; no blocking wait | `scoped_child_holds_completion_until_cancelled` (mechanism) + `engine_shutdown_waits_for_inflight_handler_drop` (wiring; design model: `server_completion_waits_for_hyper_children`) |
    pub async fn wait_stopped(&self) {
        let mut done = self.done_rx.clone();
        // Each worker's DoneGuard sends one value; once the last sender drops,
        // `changed()` resolves with `Err(Closed)`.
        while done.changed().await.is_ok() {}
    }
}

/// Blocking control-plane waits must not run on a worker shard: the shard
/// event loop is the only driver of that shard's accept task, so blocking it
/// can prevent the very exit the caller is waiting for.
pub(crate) fn assert_not_on_worker_shard(what: &str) {
    if crate::cpu::current_core_id().is_some() {
        panic!("{what} called from a worker shard thread; it blocks the shard event loop and can deadlock. Call it from the control plane instead.");
    }
}

impl Drop for MinissServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Default drain window for in-flight connections during server shutdown.
pub(crate) const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// High-level builder to configure and launch a thread-per-core Tonic gRPC server.
///
/// Every worker core binds its own `SO_REUSEPORT` listener, and the `factory`
/// closure is invoked **once per core on that core's worker thread**. The service
/// stack it builds is therefore shard-local by construction: no cross-core locks,
/// no shared mutable state, no Tokio runtime.
///
/// ```no_run
/// use std::time::Duration;
/// use rust_miniss::{MultiCoreRuntime, Runtime};
/// use rust_miniss::grpc::{MinissGrpcServer, MinissTimeoutLayer, ShardConcurrencyLimitLayer};
/// # use rust_miniss::grpc::{DefaultEcho, EchoServer};
/// # let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
/// # let addr = "127.0.0.1:0".parse().unwrap();
/// let server = MinissGrpcServer::new(runtime.clone(), addr);
/// let handle = server.serve(|| {
///     tower::ServiceBuilder::new()
///         .layer(MinissTimeoutLayer::new(Duration::from_secs(1)))
///         .layer(ShardConcurrencyLimitLayer::new(64))
///         .service(tonic::service::Routes::new(EchoServer::new(DefaultEcho)))
/// }).unwrap();
/// handle.shutdown();
/// ```
pub struct MinissGrpcServer {
    runtime: Arc<MultiCoreRuntime>,
    addr: std::net::SocketAddr,
    drain_timeout: Duration,
}

impl MinissGrpcServer {
    /// Creates a new gRPC server builder bound to the given runtime and address.
    pub fn new(runtime: Arc<MultiCoreRuntime>, addr: std::net::SocketAddr) -> Self {
        Self {
            runtime,
            addr,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
        }
    }

    /// Configures the maximum drain window for in-flight connections during shutdown.
    pub fn drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Starts one `SO_REUSEPORT` accept loop per worker core.
    ///
    /// The `factory` is called once per core on that core's worker thread, so every
    /// shard gets an independent service stack. Any shard-local state (for example
    /// [`ShardLocal`] registry entries or the layers in this module) must be created
    /// **inside** `factory`, on the worker thread that will own it.
    ///
    /// The call blocks the caller for the bounded startup handshake: per-core
    /// accept-loop delivery (a deterministic `start_on` try_send per shard)
    /// plus the binding + readiness ACK from each core (5 s overall deadline).
    /// It must not
    /// be called from a worker shard thread — that would block the shard event
    /// loop for the handshake and deadlock its own accept task. If a later shard
    /// fails to spawn or bind, every already-started shard is signalled to stop
    /// and drained within the bounded window before the error is returned — the
    /// window can legitimately expire with connection tasks still tearing down,
    /// so "drained" here is best-effort. No listener task is leaked.
    ///
    /// A configured port of 0 is resolved once on the calling thread and every shard
    /// is bound to that concrete port; [`MinissServerHandle::local_addr`] returns the
    /// resolved address.
    pub fn serve<F, S>(&self, factory: F) -> std::io::Result<MinissServerHandle>
    where
        F: Fn() -> S + Send + Sync + 'static,
        S: tower_service::Service<
                http::Request<tonic::body::BoxBody>,
                Response = http::Response<tonic::body::BoxBody>,
            > + Clone
            + Send
            + 'static,
        S::Future: Send + 'static,
        S::Error: IntoGrpcResponse + Send + 'static,
    {
        assert_not_on_worker_shard(
            "MinissGrpcServer::serve (startup handshake blocks the calling thread)",
        );
        let cores = self.runtime.cpu_count();
        if cores == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "runtime has 0 cores",
            ));
        }

        // Resolve port 0 exactly once so every shard joins the same concrete
        // port. Binding shard 0's listener here (on the calling thread) both
        // discovers the ephemeral port and keeps it held until that shard takes
        // ownership, so there is no bind/drop/rebind race.
        let (bind_addr, prebound) = if self.addr.port() == 0 {
            let listener = crate::net::AsyncTcpListener::bind_reuse_port(self.addr)?;
            let resolved = listener.local_addr()?;
            (resolved, Some(listener))
        } else {
            (self.addr, None)
        };
        // Only shard 0 may take the listener bound on the calling thread; the
        // other shards bind their own SO_REUSEPORT listener inside their task.
        let mut listeners: Vec<Option<crate::net::AsyncTcpListener>> =
            (0..cores).map(|_| None).collect();
        listeners[0] = prebound;
        self.serve_inner(bind_addr, listeners, factory)
    }

    /// Like [`Self::serve`], but runs on caller-provided per-core listeners
    /// instead of binding its own `SO_REUSEPORT` listeners.
    ///
    /// `listeners` must hold exactly one [`crate::net::AsyncTcpListener`] per
    /// worker core, ordered by core id (`listeners[core_id]` is handed to that
    /// core's accept loop). The handle's [`MinissServerHandle::local_addr`] is
    /// `listeners[0].local_addr()`, so a caller that needs an ephemeral port
    /// resolves it on the listener before calling.
    ///
    /// Everything else — the bounded startup handshake, the per-core service
    /// factory, drain, and the fatal-accept sibling stop — is [`Self::serve`]'s
    /// behaviour unchanged.
    ///
    /// Semantics mapping:
    ///
    /// | source semantics | miniss semantics | blocking/wait difference | pinning test |
    /// |---|---|---|---|
    /// | `serve` with per-core listeners supplied by the embedder | one caller-provided listener per core; no bind/listen is issued | same bounded startup handshake (blocks the calling thread for at most 5 s, never on a worker shard) | `fatal_accept_error_on_one_shard_stops_the_siblings` |
    pub fn serve_with_listeners<F, S>(
        &self,
        listeners: Vec<crate::net::AsyncTcpListener>,
        factory: F,
    ) -> std::io::Result<MinissServerHandle>
    where
        F: Fn() -> S + Send + Sync + 'static,
        S: tower_service::Service<
                http::Request<tonic::body::BoxBody>,
                Response = http::Response<tonic::body::BoxBody>,
            > + Clone
            + Send
            + 'static,
        S::Future: Send + 'static,
        S::Error: IntoGrpcResponse + Send + 'static,
    {
        assert_not_on_worker_shard(
            "MinissGrpcServer::serve_with_listeners (startup handshake blocks the calling thread)",
        );
        let cores = self.runtime.cpu_count();
        if cores == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "runtime has 0 cores",
            ));
        }
        if listeners.len() != cores {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "serve_with_listeners needs one listener per worker core: got {} for {cores} cores",
                    listeners.len()
                ),
            ));
        }
        let bind_addr = listeners[0].local_addr()?;
        let listeners: Vec<Option<crate::net::AsyncTcpListener>> =
            listeners.into_iter().map(Some).collect();
        self.serve_inner(bind_addr, listeners, factory)
    }

    fn serve_inner<F, S>(
        &self,
        bind_addr: std::net::SocketAddr,
        mut listeners: Vec<Option<crate::net::AsyncTcpListener>>,
        factory: F,
    ) -> std::io::Result<MinissServerHandle>
    where
        F: Fn() -> S + Send + Sync + 'static,
        S: tower_service::Service<
                http::Request<tonic::body::BoxBody>,
                Response = http::Response<tonic::body::BoxBody>,
            > + Clone
            + Send
            + 'static,
        S::Future: Send + 'static,
        S::Error: IntoGrpcResponse + Send + 'static,
    {
        let cores = self.runtime.cpu_count();
        let (stop_tx, _) = tokio::sync::broadcast::channel(1);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::watch::channel(());
        let factory = Arc::new(factory);
        let drain_timeout = self.drain_timeout;

        for (core_id, listener_slot) in listeners.iter_mut().enumerate().take(cores) {
            let worker_runtime = self.runtime.clone();
            let ready_tx_core = ready_tx.clone();
            let done = DoneGuard(done_tx.clone());
            let mut stop_rx = stop_tx.subscribe();
            let core_factory = factory.clone();
            let stop_tx_core = stop_tx.clone();
            // A caller-provided listener (or shard 0's prebound one) is handed
            // to its core here; `None` means the task binds its own.
            let listener = listener_slot.take();

            let spawn_res = self.runtime.start_on(core_id, move || async move {
                // Signals `serve` when this worker task has fully exited, on
                // every return path (including a failed bind).
                let _done = done;

                let mut listener = match listener {
                    Some(listener) => listener,
                    None => match crate::net::AsyncTcpListener::bind_reuse_port(bind_addr) {
                        Ok(listener) => listener,
                        Err(err) => {
                            let _ = ready_tx_core.send(Err(err));
                            return;
                        }
                    },
                };

                let service = core_factory();
                let _ = ready_tx_core.send(Ok(core_id));

                loop {
                    // Subscribed BEFORE the accept: a broadcast receiver only
                    // observes sends made after it was created, so a stop sent
                    // any time during this iteration is still observed by this
                    // iteration's connection. (Subscribing after `accept`
                    // would strand post-signal connections — adversarial
                    // review R3.)
                    let mut stop_rx_conn = stop_tx_core.subscribe();
                    let backoff = {
                        let accept_res = tokio::select! {
                            _ = stop_rx.recv() => break,
                            res = listener.accept() => res,
                        };

                        match accept_res {
                            Ok((stream, _)) => {
                                // Completion is shared with every Hyper child
                                // task, not just the accept loop. Connection
                                // exit closes cancellation; watch completion
                                // stays live until those child futures drop.
                                let conn_done = DoneGuard(_done.0.clone());
                                let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(());
                                let executor = MinissHyperExecutor::scoped(
                                    worker_runtime.clone(),
                                    _done.0.clone(),
                                    cancel_rx,
                                );
                                let builder = configured_grpc_builder(executor);
                                // Observe the client's mandatory first frame so
                                // an unfinished handshake can be bounded
                                // (findings #70): keep-alive only starts once the
                                // handshake completed, so a slow-loris would
                                // otherwise hold this task and its descriptor
                                // forever.
                                let (stream, handshake) = crate::hyper_rt::gate_http2_handshake(
                                    stream,
                                    crate::hyper_rt::HandshakeRole::Server,
                                );
                                let mut conn = builder.serve_connection(stream, TonicRoutesService::new(service.clone()));

                                let spawn_res = worker_runtime.spawn_local(async move {
                                    let _done = conn_done;
                                    let cancel = cancel_tx;
                                    tokio::select! {
                                        _ = stop_rx_conn.recv() => {
                                            Pin::new(&mut conn).graceful_shutdown();
                                            // Bounded grace: hyper's graceful
                                            // shutdown waits for in-flight
                                            // streams, so an idle keep-alive or
                                            // a wedged handler must not hold
                                            // the drain open past the window —
                                            // close the connection when it
                                            // expires (adversarial review R2).
                                            tokio::select! {
                                                _ = &mut conn => {}
                                                _ = crate::timer::sleep(drain_timeout) => {
                                                    tracing::warn!(
                                                        core_id,
                                                        "gRPC connection drain window exceeded; closing connection"
                                                    );
                                                }
                                            }
                                        }
                                        res = &mut conn => {
                                            let _ = res;
                                        }
                                        // Bounded handshake deadline: this arm
                                        // stays pending for the rest of the
                                        // connection's life once the peer's
                                        // SETTINGS frame is seen, so it closes
                                        // an unfinished handshake only.
                                        _ = crate::hyper_rt::handshake_deadline_expired(
                                            &handshake,
                                            crate::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE,
                                        ) => {
                                            tracing::warn!(
                                                core_id,
                                                deadline = ?crate::hyper_rt::DEFAULT_HTTP2_HANDSHAKE_DEADLINE,
                                                "HTTP/2 handshake did not complete within the \
                                                 handshake deadline; closing the connection \
                                                 (findings #70)"
                                            );
                                        }
                                    }
                                    drop(conn);
                                    drop(cancel);
                                });

                                if let Err(e) = spawn_res {
                                    tracing::warn!(
                                        core_id,
                                        error = %e,
                                        "failed to spawn gRPC connection task on worker shard; shedding connection"
                                    );
                                }
                                false
                            }
                            Err(err) => {
                                let is_resource = err.raw_os_error().is_some_and(|code| {
                                    code == libc::EMFILE
                                        || code == libc::ENFILE
                                        || code == libc::ENOBUFS
                                        || code == libc::ENOMEM
                                });

                                let is_transient = is_resource
                                    || matches!(
                                        err.kind(),
                                        std::io::ErrorKind::ConnectionRefused
                                            | std::io::ErrorKind::ConnectionReset
                                            | std::io::ErrorKind::ConnectionAborted
                                            | std::io::ErrorKind::Interrupted
                                    );

                                if is_transient {
                                    tracing::warn!(
                                        core_id,
                                        error = %err,
                                        "transient error in gRPC listener accept loop"
                                    );
                                    is_resource
                                } else {
                                    tracing::error!(
                                        core_id,
                                        error = %err,
                                        "fatal error in gRPC listener accept loop; terminating worker accept loop"
                                    );
                                    break;
                                }
                            }
                        }
                    };

                    if backoff {
                        crate::timer::sleep(Duration::from_millis(10)).await;
                    }
                }

                // Fatal accept exits must stop siblings/connections too.
                // No accept-loop deadline may impersonate connection completion:
                // their guards keep the done watch open until actual teardown.
                let _ = stop_tx_core.send(());
            });

            match spawn_res {
                Ok(_) => {}
                Err(err) => {
                    // A later core failed to spawn: stop and drain every core
                    // that already started before returning a bounded error.
                    let _ = stop_tx.send(());
                    drop(ready_tx);
                    drop(done_tx);
                    drain_started_cores(&done_rx, drain_timeout);
                    return Err(std::io::Error::other(format!(
                        "failed to spawn worker {core_id}: {err}"
                    )));
                }
            }
        }
        drop(ready_tx);

        // Bound the whole startup handshake so one wedged core cannot hang `serve`.
        let ready_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut ready_error = None;
        for _ in 0..cores {
            let remaining = ready_deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                ready_error = Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for worker startup",
                ));
                break;
            }
            match ready_rx.recv_timeout(remaining) {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    ready_error = Some(err);
                    break;
                }
                Err(err) => {
                    ready_error = Some(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("worker startup timed out: {err}"),
                    ));
                    break;
                }
            }
        }

        if let Some(err) = ready_error {
            // A shard failed to bind or ack: tear down every started shard.
            let _ = stop_tx.send(());
            drop(done_tx);
            drain_started_cores(&done_rx, drain_timeout);
            return Err(err);
        }

        Ok(MinissServerHandle {
            addr: bind_addr,
            stop_tx,
            done_rx,
        })
    }
}

// ---------------------------------------------------------------------------
// Tokio-compatible Server & ServerBuilder Façade
// ---------------------------------------------------------------------------

/// High-level Tokio-compatible gRPC server entry point.
///
/// Designed as a direct drop-in replacement for `tonic::transport::Server`:
///
/// ```no_run
/// use rust_miniss::grpc::Server;
/// use std::time::Duration;
/// # use rust_miniss::grpc::{DefaultEcho, EchoServer};
/// # async fn doc_example() -> Result<(), Box<dyn std::error::Error>> {
/// let addr = "127.0.0.1:50051".parse()?;
/// Server::builder()
///     .timeout(Duration::from_secs(5))
///     .concurrency_limit_per_connection(100)
///     .add_service(EchoServer::new(DefaultEcho))
///     .serve(addr)
///     .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Server;

impl Server {
    /// Creates a new `ServerBuilder` matching `tonic::transport::Server::builder()`.
    pub fn builder() -> ServerBuilder {
        ServerBuilder::default()
    }
}

/// Builder configuring a thread-per-core gRPC server with Tokio-compatible ergonomics.
#[derive(Clone, Default)]
pub struct ServerBuilder {
    runtime: Option<Arc<MultiCoreRuntime>>,
    timeout: Option<Duration>,
    concurrency_limit: Option<usize>,
    drain_timeout: Option<Duration>,
}

impl ServerBuilder {
    /// Explicitly binds the server to a specific `MultiCoreRuntime`.
    ///
    /// If not called, `serve` will automatically use or instantiate a default multi-core runtime.
    pub fn with_runtime(mut self, runtime: Arc<MultiCoreRuntime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Configures the request timeout using miniss native timer wheel (no Tokio timer required).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the maximum concurrent requests per shard using shard-local zero-atomic counters.
    pub fn concurrency_limit_per_connection(mut self, limit: usize) -> Self {
        self.concurrency_limit = Some(limit);
        self
    }

    /// Alias for [`Self::concurrency_limit_per_connection`].
    pub fn concurrency_limit(mut self, limit: usize) -> Self {
        self.concurrency_limit = Some(limit);
        self
    }

    /// Sets the graceful shutdown drain timeout for in-flight requests.
    pub fn drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = Some(timeout);
        self
    }

    /// Adds a Tonic gRPC service, matching `tonic::transport::Server::builder().add_service(svc)`.
    pub fn add_service<S>(self, service: S) -> Router
    where
        S: tower_service::Service<
                http::Request<tonic::body::BoxBody>,
                Response = http::Response<tonic::body::BoxBody>,
                Error = Infallible,
            > + tonic::server::NamedService
            + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
    {
        let factory = Arc::new(move || tonic::service::Routes::new(service.clone()));
        Router {
            builder: self,
            routes_factory: factory,
        }
    }

    /// Adds a service factory invoked per worker core on that core's worker thread.
    ///
    /// Essential when microservice stores use shard-local non-Send state (like [`ShardLocal`] or `Rc<RefCell<T>>`).
    pub fn add_service_factory<F, S>(self, factory: F) -> Router
    where
        F: Fn() -> S + Send + Sync + 'static,
        S: tower_service::Service<
                http::Request<tonic::body::BoxBody>,
                Response = http::Response<tonic::body::BoxBody>,
                Error = Infallible,
            > + tonic::server::NamedService
            + Clone
            + Send
            + 'static,
        S::Future: Send + 'static,
    {
        let factory = Arc::new(move || tonic::service::Routes::new(factory()));
        Router {
            builder: self,
            routes_factory: factory,
        }
    }
}

/// A configured gRPC service router ready to serve incoming connections.
#[derive(Clone)]
pub struct Router {
    builder: ServerBuilder,
    routes_factory: Arc<dyn Fn() -> tonic::service::Routes + Send + Sync + 'static>,
}

impl Router {
    /// Adds another Tonic service to this router.
    pub fn add_service<S>(self, service: S) -> Self
    where
        S: tower_service::Service<
                http::Request<tonic::body::BoxBody>,
                Response = http::Response<tonic::body::BoxBody>,
                Error = Infallible,
            > + tonic::server::NamedService
            + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
    {
        let prev = self.routes_factory;
        let factory = Arc::new(move || prev().add_service(service.clone()));
        Self {
            builder: self.builder,
            routes_factory: factory,
        }
    }

    /// Launches the server and returns a [`MinissServerHandle`].
    ///
    /// Blocks the caller for the bounded startup handshake (per-core admission
    /// plus readiness ACK, see [`MinissGrpcServer::serve`]); must not be called
    /// from a worker shard thread.
    pub fn serve_handle(self, addr: std::net::SocketAddr) -> std::io::Result<MinissServerHandle> {
        let runtime = match self.builder.runtime {
            Some(rt) => rt,
            None => {
                MultiCoreRuntime::new(None) // arch-audit: allow server startup convenience when runtime is omitted
                    .map_err(|e| std::io::Error::other(e.to_string()))?
            }
        };
        let mut server = MinissGrpcServer::new(runtime, addr);
        if let Some(drain) = self.builder.drain_timeout {
            server = server.drain_timeout(drain);
        }

        let timeout = self.builder.timeout;
        let limit = self.builder.concurrency_limit;
        let routes_factory = self.routes_factory;

        server.serve(move || {
            let routes = routes_factory();
            // `MinissTimeoutLayer::optional(None)` and
            // `ShardConcurrencyLimitLayer::unlimited()` are pass-throughs: a
            // server with no timeout/limit configured pays no per-request
            // timer-wheel registration or permit bookkeeping.
            tower::ServiceBuilder::new()
                .layer(MinissTimeoutLayer::optional(timeout))
                .layer(match limit {
                    Some(limit) => ShardConcurrencyLimitLayer::new(limit),
                    None => ShardConcurrencyLimitLayer::unlimited(),
                })
                .service(routes)
        })
    }

    /// Serves incoming gRPC requests until the server stops, then returns.
    ///
    /// Resolves to `Ok(())` once every worker accept loop has exited — after
    /// a shutdown signal reaches the runtime (e.g. `install_graceful_signal_handler`)
    /// or a control-plane shutdown, or once every accept loop has terminated
    /// on its own (e.g. a fatal accept error on every shard). This previously
    /// never resolved on its own: the shutdown signal future it awaited was
    /// backed by a oneshot whose sender lived for the whole call.
    ///
    /// The worker-exit wait is waker-driven (`watch`-based) — no thread is
    /// parked, so this future is safe to await anywhere. Startup itself still
    /// blocks the polling thread for the bounded per-core handshake (see
    /// [`MinissGrpcServer::serve`]).
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
    /// | --- | --- | --- | --- |
    /// | Serve until stopped | Return after all server tasks exit | Startup blocks control plane; completion awaits watch | `engine_serve_returns_after_runtime_shutdown` |
    pub async fn serve(self, addr: std::net::SocketAddr) -> std::io::Result<()> {
        let handle = self.serve_handle(addr)?;
        handle.wait_stopped().await;
        Ok(())
    }

    /// Serves incoming requests until `signal` resolves, then performs a
    /// graceful shutdown and **waits for the drain to complete** before
    /// returning: every worker accept loop has stopped accepting and every
    /// in-flight connection finished, or its connection task closed it at the
    /// drain timeout (default 5 s — see [`ServerBuilder::drain_timeout`]).
    ///
    /// The drain wait is waker-driven (`watch`-based). Each connection enforces
    /// its native-timer grace window, then cancels its Hyper children. There
    /// is no outer deadline that can report success before completion. Startup
    /// still blocks the control-plane caller and rejects worker-shard callers.
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
    /// | --- | --- | --- | --- |
    /// | Graceful shutdown after signal | Close connections after grace and await child teardown | Startup blocks; signal/drain are asynchronous | `engine_shutdown_waits_for_inflight_handler_drop` |
    /// | Completion, not timeout success | Watch closes only after all server futures drop | Frozen shard delays completion, never false `Ok` | `scoped_child_holds_completion_until_cancelled` (mechanism) + `engine_shutdown_waits_for_inflight_handler_drop` (handler-drop oracle; design model: `server_completion_waits_for_hyper_children`) |
    pub async fn serve_with_shutdown<F>(
        self,
        addr: std::net::SocketAddr,
        signal: F,
    ) -> std::io::Result<()>
    where
        F: Future<Output = ()>,
    {
        let handle = self.serve_handle(addr)?;
        signal.await;
        handle.shutdown();
        handle.wait_stopped().await;
        Ok(())
    }
}

/// Signals watchers that the owning worker task has fully exited.
///
/// Shared by the server facades (`MinissGrpcServer`, `HttpServer`): each
/// accept loop and connection task holds one so the completion watch closes
/// exactly when every server future dropped.
pub(crate) struct DoneGuard(pub(crate) tokio::sync::watch::Sender<()>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Waits (bounded, blocking) for every started worker task to exit. Returns
/// `true` only when the done watch closed — i.e. every worker exited — before
/// the deadline.
///
/// Watch close is the definitive end signal: the original sender plus one
/// completion owner per accept/connection/Hyper child task are the only senders,
/// so the watch closes exactly when all server tasks have exited. Waiting for close —
/// instead of counting worker signals — also stays correct when the wait runs
/// more than once or starts after the workers already exited.
pub(crate) fn drain_started_cores(
    done_rx: &tokio::sync::watch::Receiver<()>,
    timeout: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        // `Err(Closed)` is permanent: all senders dropped = all workers exited.
        if done_rx.has_changed().is_err() {
            return true;
        }
        if deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// MinissTimeoutLayer & MinissTimeout
// ---------------------------------------------------------------------------

/// Tower layer that enforces request timeouts using miniss's native timer wheel.
///
/// Avoids `tower::timeout` panicking due to a missing Tokio runtime reactor.
///
/// A `None` timeout is a pure pass-through: requests are **not** wrapped in a
/// timer registration, so callers that never configure a timeout pay no
/// per-request timer-wheel insert/cancel cost.
#[derive(Clone, Copy, Debug)]
pub struct MinissTimeoutLayer {
    timeout: Option<Duration>,
}

impl MinissTimeoutLayer {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout: Some(timeout),
        }
    }

    /// Builds the layer from an optional timeout; `None` disables timeouts.
    pub fn optional(timeout: Option<Duration>) -> Self {
        Self { timeout }
    }
}

impl<S> tower_layer::Layer<S> for MinissTimeoutLayer {
    type Service = MinissTimeout<S>;

    fn layer(&self, inner: S) -> Self::Service {
        MinissTimeout::optional(inner, self.timeout)
    }
}

/// Tower service middleware enforcing a timeout on each call via miniss native timer.
///
/// With `timeout: None` the middleware is a zero-cost pass-through (no
/// `Timeout` future, no timer-wheel registration, no cancel on drop).
#[derive(Clone, Debug)]
pub struct MinissTimeout<S> {
    inner: S,
    timeout: Option<Duration>,
}

impl<S> MinissTimeout<S> {
    pub fn new(inner: S, timeout: Duration) -> Self {
        Self {
            inner,
            timeout: Some(timeout),
        }
    }

    /// Builds the middleware from an optional timeout; `None` is a pass-through.
    pub fn optional(inner: S, timeout: Option<Duration>) -> Self {
        Self { inner, timeout }
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    pub fn into_inner(self) -> S {
        self.inner
    }
}

/// Error produced when a [`MinissTimeout`] service call times out or fails.
#[derive(Debug)]
pub enum MinissTimeoutError<E> {
    Timeout,
    Inner(E),
}

impl<E: std::fmt::Display> std::fmt::Display for MinissTimeoutError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "request timed out"),
            Self::Inner(err) => write!(f, "inner service error: {err}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for MinissTimeoutError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Timeout => None,
            Self::Inner(err) => Some(err),
        }
    }
}

impl From<MinissTimeoutError<tonic::Status>> for tonic::Status {
    fn from(err: MinissTimeoutError<tonic::Status>) -> Self {
        match err {
            MinissTimeoutError::Timeout => tonic::Status::deadline_exceeded("request timed out"),
            MinissTimeoutError::Inner(status) => status,
        }
    }
}

impl From<MinissTimeoutError<Infallible>> for tonic::Status {
    fn from(err: MinissTimeoutError<Infallible>) -> Self {
        match err {
            MinissTimeoutError::Timeout => tonic::Status::deadline_exceeded("request timed out"),
            MinissTimeoutError::Inner(infallible) => match infallible {},
        }
    }
}

pin_project! {
    /// Future produced by [`MinissTimeout`].
    pub struct MinissTimeoutFuture<F: Future> {
        #[pin]
        inner: MinissTimeoutInner<F>,
    }
}

pin_project! {
    /// `Timed` wraps the inner future in the native timer-wheel timeout;
    /// `Direct` is the zero-cost pass-through used when no timeout is set.
    #[project = MinissTimeoutInnerProj]
    enum MinissTimeoutInner<F: Future> {
        Timed {
            #[pin]
            inner: crate::timer::Timeout<F>,
        },
        Direct {
            #[pin]
            inner: F,
        },
    }
}

impl<F, T, E> Future for MinissTimeoutFuture<F>
where
    F: Future<Output = Result<T, E>>,
{
    type Output = Result<T, MinissTimeoutError<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project().inner.project() {
            MinissTimeoutInnerProj::Timed { inner } => match inner.poll(cx) {
                Poll::Ready(Ok(Ok(response))) => Poll::Ready(Ok(response)),
                Poll::Ready(Ok(Err(inner_err))) => {
                    Poll::Ready(Err(MinissTimeoutError::Inner(inner_err)))
                }
                Poll::Ready(Err(_timeout_err)) => Poll::Ready(Err(MinissTimeoutError::Timeout)),
                Poll::Pending => Poll::Pending,
            },
            MinissTimeoutInnerProj::Direct { inner } => match inner.poll(cx) {
                Poll::Ready(Ok(response)) => Poll::Ready(Ok(response)),
                Poll::Ready(Err(inner_err)) => {
                    Poll::Ready(Err(MinissTimeoutError::Inner(inner_err)))
                }
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

impl<S, Request> tower_service::Service<Request> for MinissTimeout<S>
where
    S: tower_service::Service<Request>,
{
    type Response = S::Response;
    type Error = MinissTimeoutError<S::Error>;
    type Future = MinissTimeoutFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(MinissTimeoutError::Inner)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        let inner = match self.timeout {
            Some(timeout) => MinissTimeoutInner::Timed {
                inner: crate::timer::Timeout::new(self.inner.call(req), timeout),
            },
            None => MinissTimeoutInner::Direct {
                inner: self.inner.call(req),
            },
        };
        MinissTimeoutFuture { inner }
    }
}

// ---------------------------------------------------------------------------
// ShardConcurrencyLimit & ShardConcurrencyLimitLayer
// ---------------------------------------------------------------------------

/// State held in a [`ShardLocal`] registry entry for one worker shard.
#[derive(Debug, Default)]
struct ShardLimitState {
    current: Cell<usize>,
    waiters: RefCell<VecDeque<Waker>>,
    /// Permits released by an owner-routed message from another thread.
    ///
    /// A shard-local counter (never an atomic): it is written and read by the
    /// owning shard only, and its sole purpose is the MUST #9 accounting half —
    /// "the release happened, and it took the foreign-thread route".
    routed_releases: Cell<u64>,
}

thread_local! {
    /// Permits this thread dropped with no route back to their owning shard.
    ///
    /// A thread-local `Cell` for the same reason the readiness-arm counter is:
    /// the value describes what *this* thread did, the data plane never reads
    /// it, and a shared counter would be a cross-core atomic on a cleanup path
    /// (AGENTS.md MUST #3/#6). Non-zero is a defect signal, paired with the
    /// shard-side oracle for the same event (the owning shard's `current()`
    /// stays above zero, so its next `poll_ready` never returns `Ready`).
    static UNROUTED_SHARD_PERMIT_RELEASES: Cell<u64> = const { Cell::new(0) };
}

/// Concurrency permits this thread dropped without a route to their owning shard.
///
/// `0` on a clean thread. A non-zero value means a permit-holding
/// [`ShardConcurrencyLimit`]/[`ShardConcurrencyGuard`] was dropped on a thread
/// that is neither the owning shard nor one that captured a [`CoreHandle`] when
/// the permit was taken (a limit created outside a multicore worker, e.g. from a
/// `block_on`-style compatibility wrapper). The slot stays occupied on the owner,
/// which is what makes the defect visible instead of silent (AGENTS.md MUST #9).
#[inline]
pub fn unrouted_shard_permit_releases() -> u64 {
    UNROUTED_SHARD_PERMIT_RELEASES.with(Cell::get)
}

/// The shard a concurrency permit must be released by, captured when it was
/// taken.
///
/// Same shape as `crate::io::readiness::ArmOwner`: thread identity is the shard
/// identity (AGENTS.md MUST #2 installs exactly one runtime context per worker
/// thread for its whole life), so "same thread" is the only safe in-place case.
/// A drop on any other thread must route, otherwise it would touch another
/// thread's registry entry — or, as the S6/findings #68 defect did, silently
/// skip the release.
#[derive(Debug, Clone)]
struct PermitOwner {
    thread: std::thread::ThreadId,
    shard: Option<CoreHandle>,
}

impl PermitOwner {
    /// Capture the current thread as the permit's owner.
    ///
    /// Called where the permit is **taken** (`poll_ready`), never at
    /// construction: a limit handle may be cloned or moved, but the obligation
    /// always belongs to the shard that incremented the counter.
    #[inline]
    fn capture() -> Self {
        Self {
            thread: std::thread::current().id(),
            shard: crate::multicore::current_core_handle(),
        }
    }
}

/// Release one permit of `state`, routing the release to the owning shard when
/// the drop happens elsewhere.
///
/// Three routes, mirroring the readiness arm's table (AGENTS.md MUST #9):
///
/// | dropped on | route | accounting |
/// |---|---|---|
/// | the shard that took the permit | `release_state_permit` in place | `current()` drops by one |
/// | another thread, shard captured | bounded [`CoreMessage::OwnerRelease`] post; the owner runs the same release | `routed_releases()` increments on the owner |
/// | another thread, no shard handle | [`unrouted_shard_permit_releases`] counter + `tracing::error!`, slot left occupied | the owner's `current()` stays high |
///
/// Never blocks: the foreign route is a `try_send` on the shard's bounded inbox,
/// so an overloaded inbox is reported (and recorded) rather than waited on.
fn release_permit_slot(state: ShardLocal<ShardLimitState>, owner: PermitOwner) {
    if owner.thread == std::thread::current().id() {
        state.with_mut(release_state_permit);
        return;
    }
    if let Some(shard) = owner.shard {
        let posted = shard.post(CoreMessage::OwnerRelease {
            release: Box::new(move || {
                state.with_mut(|state| {
                    release_state_permit(state);
                    state.routed_releases.set(state.routed_releases.get() + 1);
                })
            }),
        });
        if posted {
            return;
        }
    }
    UNROUTED_SHARD_PERMIT_RELEASES.with(|count| count.set(count.get() + 1));
    tracing::error!(
        "shard concurrency permit dropped with no route to its owning shard; the \
         slot stays occupied on that shard and every later request will be \
         rejected by the limiter (AGENTS.md MUST #9)"
    );
}

/// Shard-local concurrency limiter built with zero atomics.
///
/// The `Cell<usize>` counter and `VecDeque<Waker>` queue live in a [`ShardLocal`]
/// registry entry owned by the worker shard. Clones share that entry, so a shard's
/// concurrency limit requires no cross-thread atomic operations or locks, and the
/// limiter itself is a genuinely `Send` handle (no `unsafe impl`).
///
/// # Semantics mapping (AGENTS.md MUST #10)
///
/// | promise | miniss semantics | blocking / wait difference | pinning test |
/// |---|---|---|---|
/// | a permit is one slot on the shard that took it | `poll_ready` increments the shard's `Cell<usize>`; `call` moves the obligation into the response future's guard | never waits: at capacity `poll_ready` returns `Pending` and registers a waker | `shard_concurrency_limit_tracks_slots_and_drop_releases` (unit) |
/// | dropping the permit on the owning shard releases it in place | `release_state_permit` on the shard's registry entry, waking every queued waiter | no wait, no message | `shard_concurrency_limit_layer_coordinates_across_instances` (unit) |
/// | dropping the permit on a **foreign** thread still releases it | bounded [`CoreMessage::OwnerRelease`] post; the owner runs the same release and counts it in `routed_releases()` | bounded `try_send`, never blocks; the owner releases on its next message turn | `chaos_harness_grpc::grpc_foreign_thread_permit_drop_witness` |
/// | an unroutable drop is observable, never silent | `unrouted_shard_permit_releases()` counter + `tracing::error!`; the slot stays occupied on the owner | never blocks and never lies: the owner's `current()` stays high | `chaos_harness_grpc::grpc_foreign_thread_permit_drop_witness` (asserts the counter does *not* move when a route exists) |
#[derive(Debug)]
pub struct ShardConcurrencyLimit<S> {
    inner: Option<S>,
    /// `None` is the facade's "unlimited" configuration: bypass the permit
    /// machinery entirely (no shard-local registry access, no waiter
    /// bookkeeping, no permit state). Replaces the retired `usize::MAX`
    /// sentinel (AGENTS.md 2026-11-08 audit item).
    max: Option<usize>,
    state: ShardLocal<ShardLimitState>,
    has_permit: bool,
    /// The shard that owns the currently held permit; re-captured every time a
    /// permit is taken, so a foreign-thread drop can route its release home.
    owner: PermitOwner,
}

impl<S: Clone> Clone for ShardConcurrencyLimit<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            max: self.max,
            state: self.state,
            has_permit: false,
            owner: PermitOwner::capture(),
        }
    }
}

impl<S> ShardConcurrencyLimit<S> {
    /// Construct a new concurrency limiter with shard-local state.
    pub fn new(inner: S, max: usize) -> Self {
        assert!(max > 0, "max concurrency must be greater than zero");
        Self {
            inner: Some(inner),
            max: Some(max),
            state: ShardLocal::new(ShardLimitState::default()),
            has_permit: false,
            owner: PermitOwner::capture(),
        }
    }

    /// Construct a limiter sharing an existing shard-local state handle.
    fn with_state(inner: S, max: Option<usize>, state: ShardLocal<ShardLimitState>) -> Self {
        assert_ne!(max, Some(0), "max concurrency must be greater than zero");
        Self {
            inner: Some(inner),
            max,
            state,
            has_permit: false,
            owner: PermitOwner::capture(),
        }
    }

    /// Number of concurrent requests currently in-flight on this shard.
    pub fn current(&self) -> usize {
        self.state.with(|state| state.current.get())
    }

    /// Permits on this shard that were released by an owner-routed message from
    /// another thread (AGENTS.md MUST #9 accounting half).
    ///
    /// Read on the owning shard, like [`current`](Self::current).
    pub fn routed_releases(&self) -> u64 {
        self.state.with(|state| state.routed_releases.get())
    }

    /// Maximum concurrency allowed on this shard; `None` when unlimited.
    pub fn max(&self) -> Option<usize> {
        self.max
    }

    /// Available concurrency slots on this shard; `None` when unlimited.
    pub fn available(&self) -> Option<usize> {
        self.max.map(|max| max.saturating_sub(self.current()))
    }

    pub fn get_ref(&self) -> &S {
        self.inner.as_ref().expect("service already consumed")
    }

    pub fn get_mut(&mut self) -> &mut S {
        self.inner.as_mut().expect("service already consumed")
    }

    pub fn into_inner(mut self) -> S {
        self.release_permit();
        self.inner.take().expect("service already consumed")
    }

    fn release_permit(&mut self) {
        if self.has_permit {
            self.has_permit = false;
            release_permit_slot(self.state, self.owner.clone());
        }
    }
}

impl<S> Drop for ShardConcurrencyLimit<S> {
    fn drop(&mut self) {
        // The permit is a shard-affine obligation: release it in place on the
        // owning shard, or route the release home. Dropping the handle itself
        // is always safe (the `ShardLocal` handle owns no value).
        if self.has_permit {
            self.has_permit = false;
            release_permit_slot(self.state, self.owner.clone());
        }
    }
}

/// Releases one permit and wakes every queued waiter without holding a `RefMut`
/// borrow across the wake calls.
///
/// Addresses two key concurrency issues:
/// 1. F-02: Drops the `RefMut` borrow before calling `waker.wake()`, preventing
///    `AlreadyBorrowed` panics if a synchronous wake callback triggers `poll_ready()`.
/// 2. F-01: Wakes all waiting tasks so cancelled requests with dead wakers do not
///    swallow the wake signal and permanently starve active downstream requests.
#[inline]
fn release_state_permit(state: &mut ShardLimitState) {
    let cur = state.current.get();
    if cur > 0 {
        state.current.set(cur - 1);
    }
    let wakers: smallvec::SmallVec<[Waker; 8]> = state.waiters.borrow_mut().drain(..).collect();
    for waker in wakers {
        waker.wake();
    }
}

/// Guard held by the in-flight request future to release the concurrency permit on drop.
#[derive(Debug)]
pub struct ShardConcurrencyGuard {
    state: ShardLocal<ShardLimitState>,
    owner: PermitOwner,
}

impl Drop for ShardConcurrencyGuard {
    fn drop(&mut self) {
        // Same affine-release route as `ShardConcurrencyLimit::drop`: in place on
        // the owning shard, owner-routed message from any other thread, and a
        // loud record when no route exists (AGENTS.md MUST #9).
        release_permit_slot(self.state, self.owner.clone());
    }
}

// ---------------------------------------------------------------------------
// ShardLocal: shard-local state behind a genuinely `Send` handle
// ---------------------------------------------------------------------------

thread_local! {
    /// Per-worker-shard registry of shard-local values.
    ///
    /// Each entry is owned by the thread that created it and is dropped when that
    /// thread (the worker shard) exits. A [`ShardLocal`] handle is only an index
    /// into this registry plus the owning `ThreadId`; the value itself never leaves
    /// the shard.
    static SHARD_LOCAL_REGISTRY: RefCell<Vec<Box<dyn Any>>> = const { RefCell::new(Vec::new()) };
}

/// A `Send + Sync` handle to state that lives on exactly one worker shard.
///
/// `ShardLocal<T>` is the safe replacement for an `unsafe impl Send` thread-affinity
/// wrapper. `T` is stored in a thread-local registry on the shard where the handle is
/// created; the handle contains only the owning [`std::thread::ThreadId`] and a
/// registry index, so it is **automatically** `Send + Sync` even when `T` is not
/// (for example `Rc<RefCell<_>>`). No `unsafe impl` is involved.
///
/// Accessing the value ([`with`](Self::with), [`with_mut`](Self::with_mut)) first
/// asserts that the current thread is the owning shard. A handle moved to another
/// thread therefore aborts with a panic before the value is touched, and dropping a
/// handle never touches the value at all (there is no `Rc` refcount to race on).
///
/// # Contract
///
/// A `ShardLocal` must be constructed on the worker shard that will own the value.
/// In the [`MinissGrpcServer`] facade that means constructing it inside the per-core
/// `factory` closure, which runs on the worker thread.
#[derive(Debug)]
pub struct ShardLocal<T: 'static> {
    owner: std::thread::ThreadId,
    index: usize,
    _marker: PhantomData<fn() -> T>,
}

impl<T: 'static> Clone for ShardLocal<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: 'static> Copy for ShardLocal<T> {}

impl<T: 'static> ShardLocal<T> {
    /// Registers `value` in the current shard's registry and returns a handle.
    pub fn new(value: T) -> Self {
        let owner = std::thread::current().id();
        let index = SHARD_LOCAL_REGISTRY.with(|registry| {
            let mut registry = registry.borrow_mut();
            registry.push(Box::new(value));
            registry.len() - 1
        });
        Self {
            owner,
            index,
            _marker: PhantomData,
        }
    }

    /// Returns the owning worker shard's thread id.
    pub fn owner(&self) -> std::thread::ThreadId {
        self.owner
    }

    /// Returns `true` if called on the owning worker shard.
    pub fn is_local(&self) -> bool {
        self.owner == std::thread::current().id()
    }

    #[inline]
    fn assert_local(&self) {
        assert_eq!(
            self.owner,
            std::thread::current().id(),
            "ShardLocal accessed from a thread other than its owning worker shard"
        );
    }

    #[inline]
    fn with_entry<R>(&self, f: impl FnOnce(&Box<dyn Any>) -> R) -> R {
        self.assert_local();
        SHARD_LOCAL_REGISTRY.with(|registry| {
            let registry = registry.borrow();
            f(&registry[self.index])
        })
    }

    #[inline]
    fn with_entry_mut<R>(&self, f: impl FnOnce(&mut Box<dyn Any>) -> R) -> R {
        self.assert_local();
        SHARD_LOCAL_REGISTRY.with(|registry| {
            let mut registry = registry.borrow_mut();
            f(&mut registry[self.index])
        })
    }

    /// Runs `f` with a shared reference to the shard-local value.
    ///
    /// Panics if called from a thread other than the owning worker shard. The
    /// registry borrow is held for the duration of `f`, so `f` must not call
    /// [`with_mut`](Self::with_mut) re-entrantly on this shard.
    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        self.with_entry(|entry| {
            let value = entry
                .downcast_ref::<T>()
                .expect("ShardLocal<T> type mismatch");
            f(value)
        })
    }

    /// Runs `f` with a mutable reference to the shard-local value.
    ///
    /// Panics if called from a thread other than the owning worker shard, or if
    /// another registry access is already active on this thread.
    #[inline]
    pub fn with_mut<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        self.with_entry_mut(|entry| {
            let value = entry
                .downcast_mut::<T>()
                .expect("ShardLocal<T> type mismatch");
            f(value)
        })
    }
}

impl<T: 'static + Default> Default for ShardLocal<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

pin_project! {
    /// Future produced by [`ShardConcurrencyLimit`].
    pub struct ShardConcurrencyFuture<F> {
        #[pin]
        inner: F,
        guard: Option<ShardConcurrencyGuard>,
    }
}

impl<F: Future> Future for ShardConcurrencyFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let res = this.inner.poll(cx);
        if res.is_ready() {
            let _ = this.guard.take();
        }
        res
    }
}

impl<S, Request> tower_service::Service<Request> for ShardConcurrencyLimit<S>
where
    S: tower_service::Service<Request>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = ShardConcurrencyFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // `None` is the facade's "unlimited" configuration: bypass the
        // permit machinery entirely (no shard-local registry access, no
        // waiter bookkeeping, no permit state).
        let Some(max) = self.max else {
            return self
                .inner
                .as_mut()
                .expect("service already consumed")
                .poll_ready(cx);
        };
        if !self.has_permit {
            let acquired = self.state.with_mut(|state| {
                let cur = state.current.get();
                if cur >= max {
                    let mut queue = state.waiters.borrow_mut();
                    if !queue.iter().any(|w| w.will_wake(cx.waker())) {
                        queue.push_back(cx.waker().clone());
                    }
                    false
                } else {
                    state.current.set(cur + 1);
                    true
                }
            });
            if !acquired {
                return Poll::Pending;
            }
            self.has_permit = true;
            // Capture the owner where the obligation is created: the permit now
            // belongs to this shard, whatever thread drops the handle later.
            self.owner = PermitOwner::capture();
        }

        match self
            .inner
            .as_mut()
            .expect("service already consumed")
            .poll_ready(cx)
        {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(e)) => {
                self.release_permit();
                Poll::Ready(Err(e))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn call(&mut self, req: Request) -> Self::Future {
        if self.max.is_none() {
            let inner_fut = self
                .inner
                .as_mut()
                .expect("service already consumed")
                .call(req);
            return ShardConcurrencyFuture {
                inner: inner_fut,
                guard: None,
            };
        }
        assert!(
            self.has_permit,
            "ShardConcurrencyLimit::poll_ready must be called and return Ready before call"
        );
        self.has_permit = false;
        let guard = ShardConcurrencyGuard {
            state: self.state,
            owner: self.owner.clone(),
        };
        let inner_fut = self
            .inner
            .as_mut()
            .expect("service already consumed")
            .call(req);
        ShardConcurrencyFuture {
            inner: inner_fut,
            guard: Some(guard),
        }
    }
}

/// Tower layer creating [`ShardConcurrencyLimit`] middleware sharing shard-local state.
#[derive(Debug)]
pub struct ShardConcurrencyLimitLayer {
    max: Option<usize>,
    state: ShardLocal<ShardLimitState>,
}

impl Clone for ShardConcurrencyLimitLayer {
    fn clone(&self) -> Self {
        Self {
            max: self.max,
            state: self.state,
        }
    }
}

impl ShardConcurrencyLimitLayer {
    pub fn new(max: usize) -> Self {
        assert!(max > 0, "max concurrency must be greater than zero");
        Self {
            max: Some(max),
            state: ShardLocal::new(ShardLimitState::default()),
        }
    }

    /// An unlimited layer: requests bypass the limiter entirely (no permit
    /// state, no registry access on the request path). This is what the
    /// facade uses when no concurrency limit is configured.
    pub fn unlimited() -> Self {
        // The registry entry is unused on the request path; it exists only
        // so `Layer::layer` can hand [`ShardConcurrencyLimit`] a state handle.
        Self {
            max: None,
            state: ShardLocal::new(ShardLimitState::default()),
        }
    }

    pub fn current(&self) -> usize {
        self.state.with(|state| state.current.get())
    }

    /// Permits released through the owner-shard route (a foreign-thread drop).
    pub fn routed_releases(&self) -> u64 {
        self.state.with(|state| state.routed_releases.get())
    }

    /// Maximum concurrency per shard; `None` when unlimited.
    pub fn max(&self) -> Option<usize> {
        self.max
    }

    /// Available concurrency slots on this shard; `None` when unlimited.
    pub fn available(&self) -> Option<usize> {
        self.max.map(|max| max.saturating_sub(self.current()))
    }
}

impl<S> tower_layer::Layer<S> for ShardConcurrencyLimitLayer {
    type Service = ShardConcurrencyLimit<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ShardConcurrencyLimit::with_state(inner, self.max, self.state)
    }
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;
    use tower_service::Service;

    #[derive(Clone)]
    struct MockService;

    impl tower_service::Service<&'static str> for MockService {
        type Response = String;
        type Error = Infallible;
        type Future = std::future::Ready<Result<String, Infallible>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: &'static str) -> Self::Future {
            std::future::ready(Ok(format!("mock: {req}")))
        }
    }

    #[test]
    fn shard_local_tower_service_bridges_to_hyper() {
        let runtime = crate::Runtime::new();
        runtime.block_on(async {
            let tower_svc = MockService;
            let hyper_svc = ShardLocalTowerService::new(tower_svc);
            let fut = hyper::service::Service::call(&hyper_svc, "hello");
            let resp = fut.await.unwrap();
            assert_eq!(resp, "mock: hello");
        });
    }

    /// A fallible mock: `call` always returns an error, so the timeout
    /// middleware's error mapping is observable.
    struct FailService;

    impl tower_service::Service<&'static str> for FailService {
        type Response = String;
        type Error = String;
        type Future = std::future::Ready<Result<String, String>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: &'static str) -> Self::Future {
            std::future::ready(Err("boom".to_string()))
        }
    }

    #[test]
    fn server_completion_waits_for_hyper_children() {
        let (done_tx, done_rx) = tokio::sync::watch::channel(());
        let handle = MinissServerHandle {
            addr: "127.0.0.1:1".parse().unwrap(),
            stop_tx: tokio::sync::broadcast::channel(1).0,
            done_rx,
        };
        // Design-model pin of the watch-close protocol (not executor wiring):
        // real completion representation, no runtime/socket/clock — models an
        // accept guard, connection guard and Hyper executor child ownership.
        // It pins "the watch closes only when every sender clone drops" and is
        // GREEN on the pre-patch implementation by design (MiMo review R1).
        // The wiring pin is
        // `grpc_engine_matrix::engine_shutdown_waits_for_inflight_handler_drop`.
        let accept = DoneGuard(done_tx.clone());
        let connection = DoneGuard(done_tx.clone());
        let child = done_tx.clone();
        drop(done_tx);
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut wait = Box::pin(handle.wait_stopped());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        drop(accept);
        drop(connection);
        assert!(
            wait.as_mut().poll(&mut cx).is_pending(),
            "accept/connection exit must not hide a live Hyper child"
        );
        drop(child);
        assert!(wait.as_mut().poll(&mut cx).is_ready());
    }

    #[test]
    fn miniss_timeout_none_is_a_pure_passthrough() {
        let runtime = crate::Runtime::new();
        runtime.block_on(async {
            let mut svc = MinissTimeout::optional(FailService, None);
            assert!(futures::future::poll_fn(|cx| svc.poll_ready(cx))
                .await
                .is_ok());
            match svc.call("x").await {
                // `None` timeout must not turn the inner error into a timeout.
                Err(MinissTimeoutError::Inner(err)) => assert_eq!(err, "boom"),
                other => panic!("expected MinissTimeoutError::Inner, got {other:?}"),
            }
        });
    }

    #[test]
    fn shard_concurrency_limit_tracks_slots_and_drop_releases() {
        let runtime = crate::Runtime::new();
        runtime.block_on(async {
            let mut svc = ShardConcurrencyLimit::new(MockService, 2);
            assert_eq!(svc.current(), 0);
            assert_eq!(svc.available(), Some(2));

            // Reserve slot 1
            assert!(futures::future::poll_fn(|cx| svc.poll_ready(cx))
                .await
                .is_ok());
            assert_eq!(svc.current(), 1);
            assert_eq!(svc.available(), Some(1));

            // Call consumes reserved slot into the returned future
            let fut1 = svc.call("call1");
            assert_eq!(svc.current(), 1);

            // Reserve slot 2
            assert!(futures::future::poll_fn(|cx| svc.poll_ready(cx))
                .await
                .is_ok());
            assert_eq!(svc.current(), 2);
            assert_eq!(svc.available(), Some(0));
            let fut2 = svc.call("call2");

            // Slot capacity is full: poll_ready must return Pending
            let is_pending = futures::future::poll_fn(|cx| match svc.poll_ready(cx) {
                Poll::Pending => Poll::Ready(true),
                Poll::Ready(_) => Poll::Ready(false),
            })
            .await;
            assert!(is_pending, "poll_ready should be pending when at capacity");

            // Complete fut1: drops guard and frees 1 slot
            assert_eq!(fut1.await.unwrap(), "mock: call1");
            assert_eq!(svc.current(), 1);
            assert_eq!(svc.available(), Some(1));

            // Now poll_ready can succeed
            assert!(futures::future::poll_fn(|cx| svc.poll_ready(cx))
                .await
                .is_ok());
            assert_eq!(svc.current(), 2);
            let fut3 = svc.call("call3");

            // Drop fut2 without polling: drops guard and frees slot
            drop(fut2);
            assert_eq!(svc.current(), 1);
            assert_eq!(svc.available(), Some(1));

            // Drop fut3
            drop(fut3);
            assert_eq!(svc.current(), 0);
            assert_eq!(svc.available(), Some(2));
        });
    }

    #[test]
    fn shard_concurrency_limit_layer_coordinates_across_instances() {
        let runtime = crate::Runtime::new();
        runtime.block_on(async {
            use tower_layer::Layer;
            let layer = ShardConcurrencyLimitLayer::new(1);
            let mut svc1 = layer.layer(MockService);
            let mut svc2 = layer.layer(MockService);

            assert_eq!(layer.current(), 0);

            // Acquire on svc1
            svc1.ready().await.unwrap();
            let fut1 = svc1.call("first");
            assert_eq!(layer.current(), 1);
            assert_eq!(layer.available(), Some(0));

            // svc2 should see capacity exhausted
            let is_pending = futures::future::poll_fn(|cx| match svc2.poll_ready(cx) {
                Poll::Pending => Poll::Ready(true),
                Poll::Ready(_) => Poll::Ready(false),
            })
            .await;
            assert!(is_pending);

            // Complete fut1
            assert_eq!(fut1.await.unwrap(), "mock: first");
            assert_eq!(layer.current(), 0);

            // Now svc2 can proceed
            svc2.ready().await.unwrap();
            let fut2 = svc2.call("second");
            assert_eq!(layer.current(), 1);
            assert_eq!(fut2.await.unwrap(), "mock: second");
            assert_eq!(layer.current(), 0);
        });
    }

    #[test]
    fn pure_rust_echo_server_routes_unary_rpc() {
        let runtime = crate::Runtime::new();
        runtime.block_on(async {
            use prost::Message;
            let echo = EchoServer::new(DefaultEcho);
            let mut routes = tonic::service::Routes::new(echo);

            // 1. Valid Echo call
            let req_msg = EchoRequest {
                message: "miniss-grpc-test".to_string(),
            };
            let mut payload = Vec::new();
            payload.push(0u8); // uncompressed
            payload.extend_from_slice(&(req_msg.encoded_len() as u32).to_be_bytes());
            req_msg.encode(&mut payload).unwrap();

            let http_req = http::Request::builder()
                .method("POST")
                .uri("/echo.Echo/Echo")
                .header("content-type", "application/grpc")
                .body(tonic::body::boxed(http_body_util::Full::new(
                    bytes::Bytes::from(payload),
                )))
                .unwrap();

            routes.ready().await.unwrap();
            let http_res = routes.call(http_req).await.unwrap();
            assert_eq!(http_res.status(), http::StatusCode::OK);

            use http_body_util::BodyExt;
            let body_bytes = http_res.into_body().collect().await.unwrap().to_bytes();
            assert!(body_bytes.len() >= 5);
            let resp_msg = EchoResponse::decode(&body_bytes[5..]).unwrap();
            assert_eq!(resp_msg.message, "miniss-grpc-test");

            // 2. Unregistered route -> 404 or UNIMPLEMENTED
            let invalid_req = http::Request::builder()
                .method("POST")
                .uri("/unknown.Service/Method")
                .header("content-type", "application/grpc")
                .body(tonic::body::empty_body())
                .unwrap();

            routes.ready().await.unwrap();
            let http_res = routes.call(invalid_req).await.unwrap();
            // Axum router inside tonic routes returns 404 or grpc-status 12
            assert!(
                http_res.status() == http::StatusCode::NOT_FOUND
                    || http_res
                        .headers()
                        .get("grpc-status")
                        .map(|v| v == "12")
                        .unwrap_or(false)
            );
        });
    }
}
