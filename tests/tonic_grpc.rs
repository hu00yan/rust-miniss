//! Integration and DST tests for Tonic gRPC over rust-miniss thread-per-core runtime.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures::channel::oneshot;
use futures::future;
use http::Request;
use prost::Message;

use rust_miniss::compat::FuturesAsyncReadCompatExt;
use rust_miniss::grpc::{
    serve_grpc_connection, DefaultEcho, Echo, EchoRequest, EchoResponse, EchoServer,
    MinissTimeoutLayer,
};
use rust_miniss::net::fault::{FaultInjector, FaultTcpStream, SocketFault};
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
use rust_miniss::{MultiCoreRuntime, Runtime};

fn encode_grpc_message<M: Message>(msg: &M) -> Bytes {
    let mut buf = BytesMut::new();
    buf.put_u8(0); // 0 = uncompressed
    buf.put_u32(msg.encoded_len() as u32);
    msg.encode(&mut buf).expect("encode protobuf");
    buf.freeze()
}

fn decode_grpc_message<M: Message + Default>(mut buf: Bytes) -> Result<M, prost::DecodeError> {
    if buf.len() < 5 {
        return Err(prost::DecodeError::new("buffer too short for gRPC frame"));
    }
    let _compressed = buf.get_u8();
    let len = buf.get_u32() as usize;
    M::decode(&buf[..len])
}

/// RAII guard ensuring panic-safe cleanup of the runtime and worker threads.
struct ServerGuard {
    runtime: Arc<MultiCoreRuntime>,
    stop_tx: Option<tokio::sync::broadcast::Sender<()>>,
}

impl ServerGuard {
    fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self {
            runtime,
            stop_tx: None,
        }
    }

    fn with_stop_tx(mut self, stop_tx: tokio::sync::broadcast::Sender<()>) -> Self {
        self.stop_tx = Some(stop_tx);
        self
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        let _ = self.runtime.shutdown_with_timeout(Duration::from_secs(2));
        let _ = self.runtime.join();
    }
}

// ---------------------------------------------------------------------------
// Test 1: Unary gRPC call (Request -> Echo Response) over AsyncTcpStream and HTTP/2
// ---------------------------------------------------------------------------
#[test]
fn tonic_grpc_unary_echo_over_miniss() {
    let io_runtime = MultiCoreRuntime::new(Some(1)).expect("io runtime");
    let _guard = ServerGuard::new(io_runtime.clone());
    let app_runtime = Runtime::new();

    app_runtime.block_on(async move {
        let (server_ready_tx, server_ready_rx) = oneshot::channel();
        let (client_done_tx, client_done_rx) = oneshot::channel();

        // 1. Start Server on Worker Shard
        let worker_runtime = io_runtime.clone();
        io_runtime
            .start_on(0, move || async move {
                let mut listener =
                    AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                        .expect("bind listener");
                let addr = listener.local_addr().expect("local addr");
                let _ = server_ready_tx.send(addr);

                let (stream, _) = listener.accept().await.expect("accept connection");
                let routes = tonic::service::Routes::new(EchoServer::new(DefaultEcho));
                let conn = serve_grpc_connection(worker_runtime.clone(), stream, routes);

                // Run connection on this shard via spawn_local until client terminates
                worker_runtime
                    .spawn_local(async move {
                        let _ = future::select(Box::pin(conn), client_done_rx).await;
                    })
                    .expect("spawn_local connection");
            })
            .expect("spawn server");

        let addr = server_ready_rx.await.expect("receive server addr");

        // 2. Client connecting via AsyncTcpStream and h2
        let stream = AsyncTcpStream::connect(addr)
            .await
            .expect("connect to gRPC server");
        let (mut sender, conn) = h2::client::Builder::new()
            .handshake::<_, Bytes>(stream.compat())
            .await
            .expect("HTTP/2 handshake");

        // Run client connection driver in background
        let conn_task = async move {
            let _ = conn.await;
        };

        let request_task = async move {
            for i in 0..5 {
                let payload = format!("tonic-miniss-msg-{i}");
                let req_msg = EchoRequest {
                    message: payload.clone(),
                };
                let body_bytes = encode_grpc_message(&req_msg);

                let request = Request::builder()
                    .method("POST")
                    .uri("http://localhost/echo.Echo/Echo")
                    .header("content-type", "application/grpc")
                    .header("te", "trailers")
                    .body(())
                    .unwrap();

                let (resp_fut, mut send_stream) =
                    sender.send_request(request, false).expect("send request");
                send_stream.send_data(body_bytes, true).expect("send data");

                let response = rust_miniss::timer::timeout(Duration::from_secs(3), resp_fut)
                    .await
                    .expect("response timed out")
                    .expect("response future");
                assert_eq!(response.status().as_u16(), 200);

                let mut body = response.into_body();
                let mut resp_buf = BytesMut::new();
                while let Some(chunk) = body.data().await {
                    let chunk = chunk.expect("read chunk");
                    body.flow_control().release_capacity(chunk.len()).unwrap();
                    resp_buf.extend_from_slice(&chunk);
                }

                if let Some(trailers) = body.trailers().await.expect("trailers") {
                    if let Some(status) = trailers.get("grpc-status") {
                        assert_eq!(status, "0", "grpc-status should be 0 (OK)");
                    }
                }

                let decoded: EchoResponse =
                    decode_grpc_message(resp_buf.freeze()).expect("decode response");
                assert_eq!(decoded.message, payload);
            }

            let _ = client_done_tx.send(());
        };

        future::join(conn_task, request_task).await;
    });
}

// ---------------------------------------------------------------------------
// Test 2: Injected fault via FaultTcpStream (verifying timeout or connection reset handling)
// ---------------------------------------------------------------------------
#[test]
fn tonic_grpc_injected_fault_reset_and_timeout() {
    let io_runtime = MultiCoreRuntime::new(Some(1)).expect("io runtime");
    let _guard = ServerGuard::new(io_runtime.clone());
    let app_runtime = Runtime::new();

    app_runtime.block_on(async move {
        // --- Sub-test A: SocketFault::Reset injection ---
        {
            let (ready_tx, ready_rx) = oneshot::channel();
            let worker_runtime = io_runtime.clone();

            io_runtime
                .start_on(0, move || async move {
                    let mut listener =
                        AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                            .expect("bind listener");
                    let addr = listener.local_addr().expect("local addr");
                    let _ = ready_tx.send(addr);

                    let (stream, _) = listener.accept().await.expect("accept connection");
                    let shard_runtime = worker_runtime.clone();
                    worker_runtime
                        .spawn_local(async move {
                            // Inject a connection reset fault immediately on the server's TCP stream
                            let injector = FaultInjector::from_sequence(vec![SocketFault::Reset]);
                            let fault_stream = FaultTcpStream::new(stream, injector);

                            let routes = tonic::service::Routes::new(EchoServer::new(DefaultEcho));
                            let conn = serve_grpc_connection(shard_runtime, fault_stream, routes);

                            // Connection should handle the reset fault cleanly without panicking
                            let _ = conn.await;
                        })
                        .expect("spawn local fault conn");
                })
                .expect("spawn fault server");

            let addr = ready_rx.await.expect("receive server addr");

            // Client attempts to connect
            let client_res = async move {
                let stream = AsyncTcpStream::connect(addr).await.expect("connect");
                let handshake = h2::client::Builder::new().handshake::<_, Bytes>(stream.compat());
                match rust_miniss::timer::timeout(Duration::from_secs(2), handshake).await {
                    Ok(Ok((mut sender, conn))) => {
                        let conn_task = async move {
                            let _ = conn.await;
                        };
                        let req_task = async move {
                            let req = Request::builder()
                                .method("POST")
                                .uri("http://localhost/echo.Echo/Echo")
                                .header("content-type", "application/grpc")
                                .body(())
                                .unwrap();
                            if let Ok((resp_fut, mut send)) = sender.send_request(req, false) {
                                let _ = send.send_data(Bytes::from_static(b"00000"), true);
                                let _ = resp_fut.await;
                            }
                        };
                        let _ = future::join(conn_task, req_task).await;
                    }
                    _ => {
                        // Reset observed during handshake
                    }
                }
            };
            rust_miniss::timer::timeout(Duration::from_secs(3), client_res)
                .await
                .expect("reset sub-test did not hang");
        }

        // --- Sub-test B: Server Timeout via MinissTimeoutLayer ---
        {
            #[derive(Clone)]
            struct SlowEcho;

            impl Echo for SlowEcho {
                async fn echo(
                    &self,
                    request: tonic::Request<EchoRequest>,
                ) -> Result<tonic::Response<EchoResponse>, tonic::Status> {
                    // Sleep for 300ms, which exceeds the 50ms timeout layer
                    rust_miniss::timer::sleep(Duration::from_millis(300)).await;
                    Ok(tonic::Response::new(EchoResponse {
                        message: request.into_inner().message,
                    }))
                }
            }

            let (ready_tx, ready_rx) = oneshot::channel();
            let (done_tx, done_rx) = oneshot::channel();
            let worker_runtime = io_runtime.clone();

            io_runtime
                .start_on(0, move || async move {
                    let mut listener =
                        AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                            .expect("bind listener");
                    let addr = listener.local_addr().expect("local addr");
                    let _ = ready_tx.send(addr);

                    let (stream, _) = listener.accept().await.expect("accept");
                    let shard_runtime = worker_runtime.clone();
                    worker_runtime
                        .spawn_local(async move {
                            use tower_layer::Layer;
                            let timeout_layer = MinissTimeoutLayer::new(Duration::from_millis(50));
                            let timed_echo = timeout_layer.layer(EchoServer::new(SlowEcho));

                            let builder =
                                rust_miniss::grpc::grpc_http2_builder(shard_runtime.clone());
                            let svc = rust_miniss::grpc::TonicRoutesService::new(timed_echo);
                            let conn = builder.serve_connection(stream, svc);

                            let _ = future::select(Box::pin(conn), done_rx).await;
                        })
                        .expect("spawn local timed conn");
                })
                .expect("spawn slow server");

            let addr = ready_rx.await.expect("addr");
            let stream = AsyncTcpStream::connect(addr).await.expect("connect");
            let (mut sender, conn) = h2::client::Builder::new()
                .handshake::<_, Bytes>(stream.compat())
                .await
                .expect("handshake");

            let client_task = async move {
                let req_msg = EchoRequest {
                    message: "will timeout".into(),
                };
                let body_bytes = encode_grpc_message(&req_msg);

                let request = Request::builder()
                    .method("POST")
                    .uri("http://localhost/echo.Echo/Echo")
                    .header("content-type", "application/grpc")
                    .header("te", "trailers")
                    .body(())
                    .unwrap();

                let (resp_fut, mut send_stream) = sender.send_request(request, false).unwrap();
                send_stream.send_data(body_bytes, true).unwrap();

                let resp_res = rust_miniss::timer::timeout(Duration::from_secs(2), resp_fut)
                    .await
                    .expect("response arrived before client timeout");

                let response = resp_res.expect("gRPC timeout response should arrive");
                assert_eq!(response.status(), 200);
                let mut status_seen = false;
                if let Some(status) = response.headers().get("grpc-status") {
                    assert_eq!(
                        status, "4",
                        "expected DEADLINE_EXCEEDED (4) in headers, got {status:?}"
                    );
                    status_seen = true;
                }
                let mut body = response.into_body();
                while let Some(chunk) = body.data().await {
                    let chunk = chunk.expect("chunk");
                    body.flow_control().release_capacity(chunk.len()).unwrap();
                }

                if let Some(trailers) = body.trailers().await.expect("trailers") {
                    if let Some(status) = trailers.get("grpc-status") {
                        assert_eq!(
                            status, "4",
                            "expected DEADLINE_EXCEEDED (4) in trailers, got {status:?}"
                        );
                        status_seen = true;
                    }
                }
                assert!(
                    status_seen,
                    "DEADLINE_EXCEEDED (grpc-status: 4) status header or trailer must be present"
                );
                let _ = done_tx.send(());
            };

            future::join(
                async move {
                    let _ = conn.await;
                },
                client_task,
            )
            .await;
        }
    });
}

#[test]
fn tonic_grpc_injected_fault_delay_recovery() {
    let io_runtime = MultiCoreRuntime::new(Some(1)).expect("io runtime");
    let _guard = ServerGuard::new(io_runtime.clone());
    let app_runtime = Runtime::new();

    app_runtime.block_on(async move {
        let (ready_tx, ready_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        let worker_runtime = io_runtime.clone();

        io_runtime
            .start_on(0, move || async move {
                let mut listener =
                    AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                        .expect("bind listener");
                let addr = listener.local_addr().expect("local addr");
                let _ = ready_tx.send(addr);

                let (stream, _) = listener.accept().await.expect("accept");
                let shard_runtime = worker_runtime.clone();
                worker_runtime
                    .spawn_local(async move {
                        let injector = FaultInjector::from_sequence(vec![
                            SocketFault::Delay(Duration::from_millis(10)),
                            SocketFault::None,
                            SocketFault::Delay(Duration::from_millis(10)),
                        ]);
                        let fault_stream = FaultTcpStream::new(stream, injector);
                        let routes = tonic::service::Routes::new(EchoServer::new(DefaultEcho));
                        let conn = serve_grpc_connection(shard_runtime, fault_stream, routes);
                        let _ = future::select(Box::pin(conn), done_rx).await;
                    })
                    .expect("spawn local fault conn");
            })
            .expect("spawn server");

        let addr = ready_rx.await.expect("addr");
        let stream = AsyncTcpStream::connect(addr).await.expect("connect");
        let (mut sender, conn) = h2::client::Builder::new()
            .handshake::<_, Bytes>(stream.compat())
            .await
            .expect("handshake");

        let client_task = async move {
            let req_msg = EchoRequest {
                message: "delayed-recovery-test".into(),
            };
            let body_bytes = encode_grpc_message(&req_msg);

            let request = Request::builder()
                .method("POST")
                .uri("http://localhost/echo.Echo/Echo")
                .header("content-type", "application/grpc")
                .header("te", "trailers")
                .body(())
                .unwrap();

            let (resp_fut, mut send_stream) = sender.send_request(request, false).unwrap();
            send_stream.send_data(body_bytes, true).unwrap();

            let response = rust_miniss::timer::timeout(Duration::from_secs(3), resp_fut)
                .await
                .expect("response arrived before timeout")
                .expect("response ok");
            assert_eq!(response.status().as_u16(), 200);

            let mut body = response.into_body();
            let mut resp_buf = BytesMut::new();
            while let Some(chunk) = body.data().await {
                let chunk = chunk.expect("chunk");
                body.flow_control().release_capacity(chunk.len()).unwrap();
                resp_buf.extend_from_slice(&chunk);
            }

            let decoded: EchoResponse =
                decode_grpc_message(resp_buf.freeze()).expect("decode response");
            assert_eq!(decoded.message, "delayed-recovery-test");
            let _ = done_tx.send(());
        };

        future::join(
            async move {
                let _ = conn.await;
            },
            client_task,
        )
        .await;
    });
}

// ---------------------------------------------------------------------------
// Test 3: Multi-core SO_REUSEPORT accept loop driving Tonic gRPC
// ---------------------------------------------------------------------------
#[test]
fn tonic_grpc_multicore_reuseport_accept_loop() {
    let cores = 2;
    let io_runtime = MultiCoreRuntime::new(Some(cores)).expect("io runtime");
    let (stop_tx, _) = tokio::sync::broadcast::channel::<()>(1);
    let _guard = ServerGuard::new(io_runtime.clone()).with_stop_tx(stop_tx.clone());
    let app_runtime = Runtime::new();

    app_runtime.block_on(async move {
        // Pick an available port
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
        let addr = probe.local_addr().expect("probe addr");
        drop(probe);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();

        for core_id in 0..cores {
            let worker_runtime = io_runtime.clone();
            let ready_tx = ready_tx.clone();
            let mut stop_rx = stop_tx.subscribe();

            io_runtime
                .start_on(core_id, move || async move {
                    let mut listener = match AsyncTcpListener::bind_reuse_port(addr) {
                        Ok(l) => {
                            let _ = ready_tx.send(Ok(core_id));
                            l
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e.to_string()));
                            return;
                        }
                    };

                    loop {
                        tokio::select! {
                            _ = stop_rx.recv() => break,
                            accept_res = listener.accept() => {
                                match accept_res {
                                    Ok((stream, _)) => {
                                        let routes = tonic::service::Routes::new(EchoServer::new(DefaultEcho));
                                        let conn = serve_grpc_connection(worker_runtime.clone(), stream, routes);
                                        let _ = worker_runtime.spawn_local(async move {
                                            let _ = conn.await;
                                        });
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                })
                .expect("spawn worker accept loop");
        }
        drop(ready_tx);

        // Wait for both worker cores to bind SO_REUSEPORT
        for _ in 0..cores {
            ready_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("receive core ack")
                .expect("core bind failed");
        }

        // Run multiple concurrent gRPC client requests against the multi-core server
        let request_count = 12;
        let mut client_futs = Vec::new();

        for i in 0..request_count {
            let fut = async move {
                let stream = AsyncTcpStream::connect(addr)
                    .await
                    .expect("client connect");
                let (mut sender, conn) = h2::client::Builder::new()
                    .handshake::<_, Bytes>(stream.compat())
                    .await
                    .expect("client handshake");

                let conn_driver = async move {
                    let _ = conn.await;
                };

                let rpc = async move {
                    let msg_content = format!("multicore-payload-{i}");
                    let req_msg = EchoRequest {
                        message: msg_content.clone(),
                    };
                    let body = encode_grpc_message(&req_msg);

                    let request = Request::builder()
                        .method("POST")
                        .uri("http://localhost/echo.Echo/Echo")
                        .header("content-type", "application/grpc")
                        .header("te", "trailers")
                        .body(())
                        .unwrap();

                    let (resp_fut, mut send_stream) = sender.send_request(request, false).unwrap();
                    send_stream.send_data(body, true).unwrap();

                    let response = rust_miniss::timer::timeout(Duration::from_secs(3), resp_fut)
                        .await
                        .expect("response arrived")
                        .expect("response ok");
                    assert_eq!(response.status().as_u16(), 200);

                    let mut body = response.into_body();
                    let mut resp_buf = BytesMut::new();
                    while let Some(chunk) = body.data().await {
                        let chunk = chunk.expect("chunk");
                        body.flow_control().release_capacity(chunk.len()).unwrap();
                        resp_buf.extend_from_slice(&chunk);
                    }

                    let decoded: EchoResponse =
                        decode_grpc_message(resp_buf.freeze()).expect("decode response");
                    assert_eq!(decoded.message, msg_content);
                };

                future::join(conn_driver, rpc).await;
            };
            client_futs.push(fut);
        }

        future::join_all(client_futs).await;
        let _ = stop_tx.send(());
    });
}

#[test]
#[should_panic(expected = "intentional panic testing tonic_grpc ServerGuard drop safety")]
fn tonic_grpc_server_guard_panic_safety_cleanup() {
    let io_runtime = MultiCoreRuntime::new(Some(1)).expect("io runtime");
    let (stop_tx, _) = tokio::sync::broadcast::channel::<()>(1);
    let _guard = ServerGuard::new(io_runtime.clone()).with_stop_tx(stop_tx.clone());

    // Intentionally panic: _guard must cleanly signal stop_tx, shutdown, and join worker threads
    panic!("intentional panic testing tonic_grpc ServerGuard drop safety");
}

#[test]
fn test_hyper_executor_load_shed_on_spawn_failure() {
    let io_runtime = MultiCoreRuntime::new(Some(1)).expect("io runtime");
    let executor = rust_miniss::hyper_rt::MinissHyperExecutor::new(io_runtime.clone());

    // Shut down runtime so spawn fails
    io_runtime
        .shutdown_with_timeout(Duration::from_millis(50))
        .expect("shutdown");
    io_runtime.join().expect("join");

    // Executing future when runtime cannot admit must log warning and drop future (shed load) without panicking
    use hyper::rt::Executor;
    executor.execute(async {});
}

#[test]
fn miniss_timeout_layer_times_out_slow_requests() {
    use std::convert::Infallible;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tower::ServiceExt;
    use tower_layer::Layer;
    use tower_service::Service;

    #[derive(Clone)]
    struct SlowService;

    impl tower_service::Service<()> for SlowService {
        type Response = ();
        type Error = Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<(), Infallible>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: ()) -> Self::Future {
            Box::pin(async {
                rust_miniss::timer::sleep(Duration::from_millis(150)).await;
                Ok(())
            })
        }
    }

    let runtime = MultiCoreRuntime::new(Some(1)).expect("runtime");
    runtime.block_on(async {
        let layer = MinissTimeoutLayer::new(Duration::from_millis(10));
        let mut svc = layer.layer(SlowService);

        svc.ready().await.unwrap();
        let err = svc.call(()).await.unwrap_err();
        assert!(matches!(
            err,
            rust_miniss::grpc::MinissTimeoutError::Timeout
        ));

        // Verify conversion to tonic::Status
        let status: tonic::Status = err.into();
        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
    });
    runtime.shutdown().unwrap();
}
