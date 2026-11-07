//! Real-world microservice experiment evaluating functional completeness and developer ergonomics.
//!
//! Models a realistic Thread-per-Core microservice ("InventoryService") using pure Rust
//! protobuf messages, Tonic gRPC routing, and Tower middleware (`MinissTimeoutLayer` and
//! `ShardConcurrencyLimitLayer`), launched via the high-level [`MinissGrpcServer`] facade.

use std::cell::RefCell;
use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures::future;
use hyper::header::{HeaderValue, CONTENT_TYPE};
use hyper::Request;
use prost::Message;
use rust_miniss::compat::FuturesAsyncReadCompatExt;
use rust_miniss::grpc::{
    MinissGrpcServer, MinissTimeoutLayer, ShardConcurrencyLimitLayer, ShardLocal,
};
use rust_miniss::net::AsyncTcpStream;
use rust_miniss::{MultiCoreRuntime, Runtime};

// ---------------------------------------------------------------------------
// 1. Data Contracts (Protobuf Message Definitions via prost::Message)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Message)]
pub struct GetItemRequest {
    #[prost(uint64, tag = "1")]
    pub item_id: u64,
    #[prost(bool, tag = "2")]
    pub simulate_delay: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct ItemResponse {
    #[prost(uint64, tag = "1")]
    pub item_id: u64,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(uint32, tag = "3")]
    pub stock: u32,
    #[prost(uint32, tag = "4")]
    pub price_cents: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct UpdateStockRequest {
    #[prost(uint64, tag = "1")]
    pub item_id: u64,
    #[prost(int32, tag = "2")]
    pub delta: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct UpdateStockResponse {
    #[prost(uint64, tag = "1")]
    pub item_id: u64,
    #[prost(uint32, tag = "2")]
    pub new_stock: u32,
}

// ---------------------------------------------------------------------------
// 2. Microservice Business Logic (Shard-Local, Zero Lock Contention)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ItemRecord {
    pub name: String,
    pub stock: u32,
    pub price_cents: u32,
}

/// Shard-local in-memory inventory store.
/// Under thread-per-core, each physical core owns its shard partition
/// without requiring cross-core mutexes or rwlocks (`AGENTS.md` MUST #1, #3).
///
/// The `HashMap` lives in a [`ShardLocal`] registry entry owned by the worker
/// shard; the store handle is genuinely `Send` and touches the map only after
/// proving thread affinity. No `unsafe` is involved.
#[derive(Clone, Debug, Default)]
pub struct LocalInventoryStore {
    items: ShardLocal<RefCell<HashMap<u64, ItemRecord>>>,
}

#[allow(clippy::result_large_err)]
impl LocalInventoryStore {
    pub fn sample() -> Self {
        let store = Self::default();
        store.seed(1, "Ergonomic Mechanical Keyboard", 50, 12900);
        store.seed(2, "Ultra-Low-Latency Network Card", 20, 49900);
        store.seed(3, "Thread-Per-Core Architecture Book", 100, 5900);
        store
    }

    pub fn seed(&self, id: u64, name: &str, stock: u32, price_cents: u32) {
        self.items.with_mut(|items| {
            items.borrow_mut().insert(
                id,
                ItemRecord {
                    name: name.to_string(),
                    stock,
                    price_cents,
                },
            );
        });
    }

    pub fn get(&self, id: u64) -> Result<ItemRecord, tonic::Status> {
        self.items.with(|items| {
            items
                .borrow()
                .get(&id)
                .cloned()
                .ok_or_else(|| tonic::Status::not_found(format!("item {id} not found")))
        })
    }

    pub fn update_stock(&self, id: u64, delta: i32) -> Result<u32, tonic::Status> {
        self.items.with_mut(|items| {
            let mut map = items.borrow_mut();
            let item = map
                .get_mut(&id)
                .ok_or_else(|| tonic::Status::not_found(format!("item {id} not found")))?;

            let current = item.stock as i64;
            let next = current + delta as i64;
            if next < 0 {
                return Err(tonic::Status::invalid_argument(format!(
                    "insufficient stock: requested delta {delta}, available {current}"
                )));
            }
            item.stock = next as u32;
            Ok(item.stock)
        })
    }
}

// ---------------------------------------------------------------------------
// 3. gRPC Service Implementation & NamedService Adapter
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct InventoryServer {
    store: LocalInventoryStore,
}

impl InventoryServer {
    pub fn new(store: LocalInventoryStore) -> Self {
        Self { store }
    }
}

impl tonic::server::NamedService for InventoryServer {
    const NAME: &'static str = "inventory.InventoryService";
}

struct GetItemUnary {
    store: LocalInventoryStore,
}

impl tonic::server::UnaryService<GetItemRequest> for GetItemUnary {
    type Response = ItemResponse;
    type Future = Pin<
        Box<
            dyn Future<Output = Result<tonic::Response<Self::Response>, tonic::Status>>
                + Send
                + 'static,
        >,
    >;

    fn call(&mut self, req: tonic::Request<GetItemRequest>) -> Self::Future {
        let inner = req.into_inner();
        let store = self.store.clone();

        Box::pin(async move {
            if inner.simulate_delay {
                // Simulate slow microservice query to trigger timeout middleware
                rust_miniss::timer::sleep(Duration::from_millis(300)).await;
            }

            let record = store.get(inner.item_id)?;
            Ok(tonic::Response::new(ItemResponse {
                item_id: inner.item_id,
                name: record.name,
                stock: record.stock,
                price_cents: record.price_cents,
            }))
        })
    }
}

struct UpdateStockUnary {
    store: LocalInventoryStore,
}

impl tonic::server::UnaryService<UpdateStockRequest> for UpdateStockUnary {
    type Response = UpdateStockResponse;
    type Future = Pin<
        Box<
            dyn Future<Output = Result<tonic::Response<Self::Response>, tonic::Status>>
                + Send
                + 'static,
        >,
    >;

    fn call(&mut self, req: tonic::Request<UpdateStockRequest>) -> Self::Future {
        let inner = req.into_inner();
        let store = self.store.clone();

        Box::pin(async move {
            let new_stock = store.update_stock(inner.item_id, inner.delta)?;
            Ok(tonic::Response::new(UpdateStockResponse {
                item_id: inner.item_id,
                new_stock,
            }))
        })
    }
}

impl tower_service::Service<http::Request<tonic::body::BoxBody>> for InventoryServer {
    type Response = http::Response<tonic::body::BoxBody>;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<tonic::body::BoxBody>) -> Self::Future {
        let path = req.uri().path().to_owned();
        let store = self.store.clone();

        Box::pin(async move {
            match path.as_str() {
                "/inventory.InventoryService/GetItem" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                    let method = GetItemUnary { store };
                    let response = grpc.unary(method, req).await;
                    Ok(response)
                }
                "/inventory.InventoryService/UpdateStock" => {
                    let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::default());
                    let method = UpdateStockUnary { store };
                    let response = grpc.unary(method, req).await;
                    Ok(response)
                }
                _ => {
                    let mut res = http::Response::new(tonic::body::empty_body());
                    *res.status_mut() = http::StatusCode::OK;
                    res.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/grpc"),
                    );
                    res.headers_mut().insert(
                        "grpc-status",
                        HeaderValue::from_static("12"), // UNIMPLEMENTED
                    );
                    res.headers_mut().insert(
                        "grpc-message",
                        HeaderValue::from_static("method not implemented"),
                    );
                    Ok(res)
                }
            }
        })
    }
}

// ---------------------------------------------------------------------------
// 4. Test Helper: gRPC Client Wire Framing
// ---------------------------------------------------------------------------

fn encode_grpc_message<M: Message>(msg: &M) -> Bytes {
    let len = msg.encoded_len();
    let mut buf = BytesMut::with_capacity(5 + len);
    buf.put_u8(0); // compressed flag: 0 = uncompressed
    buf.put_u32(len as u32);
    msg.encode(&mut buf).expect("encode protobuf");
    buf.freeze()
}

fn decode_grpc_message<M: Message + Default>(mut buf: Bytes) -> Result<M, String> {
    if buf.len() < 5 {
        return Err("insufficient data for gRPC header".into());
    }
    let compressed = buf.get_u8();
    let len = buf.get_u32() as usize;
    if compressed != 0 {
        return Err("compression not supported in test client".into());
    }
    if buf.len() < len {
        return Err(format!("expected payload length {len}, got {}", buf.len()));
    }
    M::decode(&buf[..len]).map_err(|e| e.to_string())
}

async fn send_grpc_unary<Req: Message, Resp: Message + Default>(
    sender: &mut h2::client::SendRequest<Bytes>,
    path: &str,
    request: &Req,
) -> Result<(u16, Option<String>, Option<Resp>), String> {
    let payload = encode_grpc_message(request);
    let http_req = Request::builder()
        .method("POST")
        .uri(format!("https://localhost{path}"))
        .header(CONTENT_TYPE, "application/grpc")
        .header("te", "trailers")
        .body(())
        .map_err(|e| e.to_string())?;

    let (resp_fut, mut send_stream) = sender
        .send_request(http_req, false)
        .map_err(|e| e.to_string())?;
    send_stream
        .send_data(payload, true)
        .map_err(|e| e.to_string())?;

    let response = rust_miniss::timer::timeout(Duration::from_secs(3), resp_fut)
        .await
        .map_err(|_| "client response timed out".to_string())?
        .map_err(|e| e.to_string())?;

    let status_code = response.status().as_u16();
    let header_grpc_status = response
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let mut body = response.into_body();
    let mut received_bytes = BytesMut::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        received_bytes.extend_from_slice(&chunk);
        body.flow_control()
            .release_capacity(chunk.len())
            .map_err(|e| e.to_string())?;
    }

    let trailer_grpc_status = match body.trailers().await {
        Ok(Some(trailers)) => trailers
            .get("grpc-status")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string()),
        _ => None,
    };

    let effective_grpc_status = header_grpc_status.or(trailer_grpc_status);

    if effective_grpc_status.as_deref() == Some("0") || effective_grpc_status.is_none() {
        let parsed = decode_grpc_message::<Resp>(received_bytes.freeze())?;
        Ok((status_code, effective_grpc_status, Some(parsed)))
    } else {
        Ok((status_code, effective_grpc_status, None))
    }
}

// ---------------------------------------------------------------------------
// 5. Verification Test Suite: Functionality & User Experience
// ---------------------------------------------------------------------------

/// RAII guard ensuring panic-safe cleanup of the runtime and worker threads.
struct ServerGuard {
    runtime: Arc<MultiCoreRuntime>,
    server_handle: Option<rust_miniss::grpc::MinissServerHandle>,
}

impl ServerGuard {
    fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self {
            runtime,
            server_handle: None,
        }
    }

    fn with_server_handle(mut self, handle: rust_miniss::grpc::MinissServerHandle) -> Self {
        self.server_handle = Some(handle);
        self
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.server_handle.take() {
            handle.shutdown();
        }
        let _ = self.runtime.shutdown_with_timeout(Duration::from_secs(2));
        let _ = self.runtime.join();
    }
}

#[test]
fn test_microservice_developer_experience_and_functionality() {
    let cores = 2;
    let io_runtime = MultiCoreRuntime::new(Some(cores)).expect("create multi-core runtime");
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
    let addr = probe.local_addr().expect("probe addr");
    drop(probe);

    // -------------------------------------------------------------------
    // User Perspective: 3 lines to start a multi-core microservice!
    // -------------------------------------------------------------------
    let server = MinissGrpcServer::new(io_runtime.clone(), addr);
    let server_handle = server
        .serve(|| {
            // Shard-local service & middleware pipeline composition
            let base_service = InventoryServer::new(LocalInventoryStore::sample());
            tower::ServiceBuilder::new()
                .layer(MinissTimeoutLayer::new(Duration::from_millis(150)))
                .layer(ShardConcurrencyLimitLayer::new(10))
                .service(tonic::service::Routes::new(base_service))
        })
        .expect("server startup should succeed");

    assert_eq!(server_handle.local_addr(), addr);
    let _guard = ServerGuard::new(io_runtime.clone()).with_server_handle(server_handle);

    let app_runtime = Runtime::new();
    app_runtime.block_on(async move {
        // -------------------------------------------------------------------
        // Client Connection Setup
        // -------------------------------------------------------------------
        let stream = AsyncTcpStream::connect(addr).await.expect("client connect");
        let client_builder = h2::client::Builder::new();
        let (mut sender, connection) = client_builder
            .handshake::<_, Bytes>(stream.compat())
            .await
            .expect("h2 handshake");

        let client_task = async move {
            // Test 1: Query existing item (Happy Path)
            let (status, grpc_status, resp) = send_grpc_unary::<GetItemRequest, ItemResponse>(
                &mut sender,
                "/inventory.InventoryService/GetItem",
                &GetItemRequest {
                    item_id: 1,
                    simulate_delay: false,
                },
            )
            .await
            .expect("rpc call");

            assert_eq!(status, 200);
            assert_eq!(grpc_status.as_deref(), Some("0"));
            let item = resp.expect("valid item");
            assert_eq!(item.item_id, 1);
            assert_eq!(item.name, "Ergonomic Mechanical Keyboard");
            assert_eq!(item.stock, 50);
            assert_eq!(item.price_cents, 12900);

            // Test 2: Update stock
            let (status, grpc_status, resp) =
                send_grpc_unary::<UpdateStockRequest, UpdateStockResponse>(
                    &mut sender,
                    "/inventory.InventoryService/UpdateStock",
                    &UpdateStockRequest {
                        item_id: 1,
                        delta: -15,
                    },
                )
                .await
                .expect("update rpc");

            assert_eq!(status, 200);
            assert_eq!(grpc_status.as_deref(), Some("0"));
            let update = resp.expect("valid update");
            assert_eq!(update.new_stock, 35);

            // Verify stock updated on subsequent query
            let (_, _, resp) = send_grpc_unary::<GetItemRequest, ItemResponse>(
                &mut sender,
                "/inventory.InventoryService/GetItem",
                &GetItemRequest {
                    item_id: 1,
                    simulate_delay: false,
                },
            )
            .await
            .expect("query rpc");
            assert_eq!(resp.unwrap().stock, 35);

            // Test 3: Business Error - Not Found (Status 5)
            let (status, grpc_status, resp) = send_grpc_unary::<GetItemRequest, ItemResponse>(
                &mut sender,
                "/inventory.InventoryService/GetItem",
                &GetItemRequest {
                    item_id: 9999,
                    simulate_delay: false,
                },
            )
            .await
            .expect("not found rpc");

            assert_eq!(status, 200);
            assert_eq!(grpc_status.as_deref(), Some("5"), "expected NOT_FOUND (5)");
            assert!(resp.is_none());

            // Test 4: Business Error - Invalid Argument (Status 3)
            let (status, grpc_status, resp) =
                send_grpc_unary::<UpdateStockRequest, UpdateStockResponse>(
                    &mut sender,
                    "/inventory.InventoryService/UpdateStock",
                    &UpdateStockRequest {
                        item_id: 1,
                        delta: -1000, // exceeds available stock
                    },
                )
                .await
                .expect("invalid argument rpc");

            assert_eq!(status, 200);
            assert_eq!(
                grpc_status.as_deref(),
                Some("3"),
                "expected INVALID_ARGUMENT (3)"
            );
            assert!(resp.is_none());

            // Test 5: Tower Middleware Timeout - Deadline Exceeded (Status 4)
            let (status, grpc_status, resp) = send_grpc_unary::<GetItemRequest, ItemResponse>(
                &mut sender,
                "/inventory.InventoryService/GetItem",
                &GetItemRequest {
                    item_id: 2,
                    simulate_delay: true, // delays 300ms, exceeding 150ms timeout
                },
            )
            .await
            .expect("timeout rpc");

            assert_eq!(status, 200);
            assert_eq!(
                grpc_status.as_deref(),
                Some("4"),
                "expected DEADLINE_EXCEEDED (4)"
            );
            assert!(resp.is_none());
        };

        let conn_task = async move {
            let _ = connection.await;
        };

        future::join(client_task, conn_task).await;
    });
}

#[test]
fn test_microservice_concurrent_multicore_traffic() {
    let cores = 2;
    let io_runtime = MultiCoreRuntime::new(Some(cores)).expect("create multi-core runtime");
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
    let addr = probe.local_addr().expect("probe addr");
    drop(probe);

    let server = MinissGrpcServer::new(io_runtime.clone(), addr);
    let server_handle = server
        .serve(|| {
            let base_service = InventoryServer::new(LocalInventoryStore::sample());
            tower::ServiceBuilder::new()
                .layer(MinissTimeoutLayer::new(Duration::from_secs(1)))
                .layer(ShardConcurrencyLimitLayer::new(20))
                .service(tonic::service::Routes::new(base_service))
        })
        .expect("server startup");

    let _guard = ServerGuard::new(io_runtime.clone()).with_server_handle(server_handle);

    let app_runtime = Runtime::new();
    app_runtime.block_on(async move {
        // Concurrent client requests across separate connections hitting the multi-core SO_REUSEPORT listener
        let mut client_futs = Vec::new();
        for i in 0..16 {
            let item_id = (i % 3) + 1;
            client_futs.push(async move {
                let stream = AsyncTcpStream::connect(addr).await.expect("client connect");
                let client_builder = h2::client::Builder::new();
                let (mut sender, connection) = client_builder
                    .handshake::<_, Bytes>(stream.compat())
                    .await
                    .expect("h2 handshake");

                let client_task = async move {
                    let (_, grpc_status, resp) = send_grpc_unary::<GetItemRequest, ItemResponse>(
                        &mut sender,
                        "/inventory.InventoryService/GetItem",
                        &GetItemRequest {
                            item_id,
                            simulate_delay: false,
                        },
                    )
                    .await
                    .expect("unary call");

                    assert_eq!(grpc_status.as_deref(), Some("0"));
                    assert_eq!(resp.unwrap().item_id, item_id);
                };

                let conn_task = async move {
                    let _ = connection.await;
                };

                future::join(client_task, conn_task).await;
            });
        }

        future::join_all(client_futs).await;
    });
}

#[test]
fn test_microservice_concurrency_limit_saturation() {
    // Single core so both requests hit the exact same shard-local limiter
    let io_runtime = MultiCoreRuntime::new(Some(1)).expect("create runtime");
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
    let addr = probe.local_addr().expect("probe addr");
    drop(probe);

    let server = MinissGrpcServer::new(io_runtime.clone(), addr);
    let server_handle = server
        .serve(|| {
            let base_service = InventoryServer::new(LocalInventoryStore::sample());
            tower::ServiceBuilder::new()
                .layer(MinissTimeoutLayer::new(Duration::from_secs(2)))
                // Limit concurrency to strictly 1 request at a time
                .layer(ShardConcurrencyLimitLayer::new(1))
                .service(tonic::service::Routes::new(base_service))
        })
        .expect("server startup");

    let _guard = ServerGuard::new(io_runtime.clone()).with_server_handle(server_handle);

    let app_runtime = Runtime::new();
    app_runtime.block_on(async move {
        let stream = AsyncTcpStream::connect(addr).await.expect("client connect");
        let client_builder = h2::client::Builder::new();
        let (mut sender, connection) = client_builder
            .handshake::<_, Bytes>(stream.compat())
            .await
            .expect("h2 handshake");

        let conn_task = async move {
            let _ = connection.await;
        };

        let requests_task = async move {
            let start = std::time::Instant::now();

            // Fire Request A (takes ~300ms due to simulate_delay)
            let mut sender_b = sender.clone();
            let req_a = async move {
                send_grpc_unary::<GetItemRequest, ItemResponse>(
                    &mut sender,
                    "/inventory.InventoryService/GetItem",
                    &GetItemRequest {
                        item_id: 1,
                        simulate_delay: true,
                    },
                )
                .await
                .expect("req a")
            };

            // Fire Request B immediately after (no delay, but must wait in ShardConcurrencyLimit queue)
            let req_b = async move {
                // Yield briefly to let Request A acquire the single permit first
                rust_miniss::timer::sleep(Duration::from_millis(20)).await;
                send_grpc_unary::<GetItemRequest, ItemResponse>(
                    &mut sender_b,
                    "/inventory.InventoryService/GetItem",
                    &GetItemRequest {
                        item_id: 2,
                        simulate_delay: false,
                    },
                )
                .await
                .expect("req b")
            };

            let ((_, status_a, resp_a), (_, status_b, resp_b)) = future::join(req_a, req_b).await;
            let elapsed = start.elapsed();

            assert_eq!(status_a.as_deref(), Some("0"));
            assert_eq!(status_b.as_deref(), Some("0"));
            assert_eq!(resp_a.unwrap().item_id, 1);
            assert_eq!(resp_b.unwrap().item_id, 2);

            // Because concurrency limit was 1, Request B had to wait for Request A (~300ms).
            // Both finishing together must have taken >= 280ms.
            assert!(
                elapsed >= Duration::from_millis(280),
                "expected queued request to wait behind in-flight request, elapsed: {elapsed:?}"
            );
        };

        future::select(Box::pin(requests_task), Box::pin(conn_task)).await;
    });
}

#[test]
#[should_panic(expected = "ShardLocal accessed from a thread other than its owning worker shard")]
fn test_inventory_store_foreign_thread_access_panics() {
    // The store is a genuinely `Send` handle; only access is thread-affine.
    let store = LocalInventoryStore::sample();
    std::thread::spawn(move || {
        let _ = store.get(1); // Access on a foreign thread must abort
    })
    .join()
    .map_err(|e| std::panic::resume_unwind(e))
    .unwrap();
}

#[test]
#[should_panic(expected = "intentional panic testing ServerGuard drop safety")]
fn test_microservice_server_guard_panic_safety_cleanup() {
    let io_runtime = MultiCoreRuntime::new(Some(1)).expect("create runtime");
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
    let addr = probe.local_addr().expect("probe addr");
    drop(probe);

    let server = MinissGrpcServer::new(io_runtime.clone(), addr);
    let server_handle = server
        .serve(|| {
            let base_service = InventoryServer::new(LocalInventoryStore::sample());
            tonic::service::Routes::new(base_service)
        })
        .expect("server startup");

    let _guard = ServerGuard::new(io_runtime.clone()).with_server_handle(server_handle);

    // Intentionally panic: _guard must execute on drop and join workers cleanly without hanging
    panic!("intentional panic testing ServerGuard drop safety");
}
