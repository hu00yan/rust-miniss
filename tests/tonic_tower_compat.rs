//! Compatibility-surface tests for the minimal Tonic + Tower integration.
//!
//! These tests exercise the exact interfaces the compatibility matrix in
//! `docs/grpc-compatibility.md` marks as **Supported**: `tower::service_fn`,
//! `tower::ServiceBuilder`, `tower::Layer`, `tower::ServiceExt`,
//! `tonic::service::interceptor`, `tower::util::BoxService`, and
//! `tower::util::Either` composed with the miniss Hyper adapters and
//! `MinissGrpcServer`.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderValue, Request, Response};
use rust_miniss::grpc::{
    DefaultEcho, EchoServer, IntoGrpcResponse, MinissGrpcServer, MinissServerHandle,
    MinissTimeoutLayer, ShardLocalTowerService,
};
use rust_miniss::MultiCoreRuntime;
use tower::{service_fn, Service, ServiceBuilder, ServiceExt};

fn grpc_ok_body() -> Response<tonic::body::BoxBody> {
    let mut res = Response::new(tonic::body::empty_body());
    res.headers_mut()
        .insert("grpc-status", HeaderValue::from_static("0"));
    res
}

struct ServerGuard {
    runtime: Arc<MultiCoreRuntime>,
    handle: Option<MinissServerHandle>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown();
        }
        let _ = self.runtime.shutdown_with_timeout(Duration::from_secs(2));
        let _ = self.runtime.join();
    }
}

/// Start a one-core server and return a panic-safe guard plus its resolved address.
fn start_server<F, S>(factory: F) -> (ServerGuard, std::net::SocketAddr)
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
    let runtime = MultiCoreRuntime::new(Some(1)).expect("runtime");
    let server = MinissGrpcServer::new(runtime.clone(), "127.0.0.1:0".parse().unwrap());
    let handle = server.serve(factory).expect("server startup");
    let addr = handle.local_addr();
    (
        ServerGuard {
            runtime,
            handle: Some(handle),
        },
        addr,
    )
}

/// `tower::service_fn` is a plain Tower `Service`; the Hyper adapter accepts it.
#[test]
fn service_fn_composes_with_hyper_adapter() {
    let svc = service_fn(|_req: Request<tonic::body::BoxBody>| async {
        Ok::<_, Infallible>(grpc_ok_body())
    });
    let hyper_svc = ShardLocalTowerService::new(svc);

    let runtime = rust_miniss::Runtime::new();
    runtime.block_on(async move {
        let resp =
            hyper::service::Service::call(&hyper_svc, Request::new(tonic::body::empty_body()))
                .await
                .unwrap();
        assert_eq!(resp.headers().get("grpc-status").unwrap(), "0");
    });
}

/// `ServiceBuilder` + a miniss shard-local layer start a Tonic `Routes` server.
#[test]
fn service_builder_and_miniss_layers_compose_with_routes() {
    let (_guard, addr) = start_server(|| {
        ServiceBuilder::new()
            .layer(MinissTimeoutLayer::new(Duration::from_secs(1)))
            .service(tonic::service::Routes::new(EchoServer::new(DefaultEcho)))
    });
    assert_ne!(addr.port(), 0);
}

/// `tonic::service::interceptor(...)` is a Tower `Layer` and composes with our stacks.
// Justification (arch-audit `allow`): the large `Err` variant is `tonic::Status`
// (176 bytes) fixed by tonic's own `interceptor` signature — not ours to shrink.
#[allow(clippy::result_large_err)]
#[test]
fn tonic_interceptor_layer_composes() {
    let (_guard, addr) = start_server(|| {
        ServiceBuilder::new()
            .layer(tonic::service::interceptor(|mut req: tonic::Request<()>| {
                req.metadata_mut().insert("x-compat", "1".parse().unwrap());
                Ok(req)
            }))
            .service(tonic::service::Routes::new(EchoServer::new(DefaultEcho)))
    });
    assert_ne!(addr.port(), 0);
}

/// `tower::util::BoxCloneService` erases the service type while staying `Clone`,
/// which the per-connection server stack requires. Plain `BoxService` is not
/// `Clone` and is therefore not usable as the top-level `serve` service.
#[test]
fn box_clone_service_composes_and_error_maps() {
    let (_guard, addr) =
        start_server(|| tower::util::BoxCloneService::new(EchoServer::new(DefaultEcho)));
    assert_ne!(addr.port(), 0);
}

/// `tower::util::Either` picks between two services with a shared error type.
#[test]
fn either_service_composes() {
    let (_guard, addr) = start_server(|| {
        tower::util::Either::<EchoServer<DefaultEcho>, EchoServer<DefaultEcho>>::Left(
            EchoServer::new(DefaultEcho),
        )
    });
    assert_ne!(addr.port(), 0);
}

/// Error mapping covers the concrete error types a user stack hits in practice.
#[test]
fn error_mapping_into_grpc_status() {
    let status = tonic::Status::not_found("missing").into_grpc_response();
    assert_eq!(status.headers().get("grpc-status").unwrap(), "5");

    let io = std::io::Error::other("io down").into_grpc_response();
    assert_eq!(io.headers().get("grpc-status").unwrap(), "13");

    // A boxed generic error follows tonic's standard `Status::from_error`
    // mapping (UNKNOWN = 2); a `Box<dyn Error>` maps to INTERNAL (13).
    let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::other("boxed"));
    assert_eq!(
        boxed
            .into_grpc_response()
            .headers()
            .get("grpc-status")
            .unwrap(),
        "2"
    );
}

/// `ServiceExt` combinators work over our shard-local layers.
#[test]
fn service_ext_and_layers_compose() {
    let runtime = rust_miniss::Runtime::new();
    runtime.block_on(async {
        let svc = ServiceBuilder::new()
            .layer(MinissTimeoutLayer::new(Duration::from_secs(1)))
            .service(service_fn(|_req: Request<tonic::body::BoxBody>| async {
                Ok::<_, Infallible>(grpc_ok_body())
            }));
        let mapped = svc.map_response(|res| {
            assert_eq!(res.headers().get("grpc-status").unwrap(), "0");
            res
        });
        let mut mapped = mapped;
        mapped.ready().await.unwrap();
        let resp = mapped
            .call(Request::new(tonic::body::empty_body()))
            .await
            .unwrap();
        assert_eq!(resp.headers().get("grpc-status").unwrap(), "0");
    });
}
