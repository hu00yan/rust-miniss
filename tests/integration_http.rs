use futures::future;
use futures::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(target_os = "linux")]
use rust_miniss::Buffer;
use rust_miniss::{
    net::{AsyncTcpListener, AsyncTcpStream},
    HttpConnection, Request, Response, Runtime, StatusCode,
};
use std::io;
use std::net::SocketAddr;

async fn read_response(stream: &mut AsyncTcpStream) -> io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        let (n, response) = stream.read_rent(Buffer::with_capacity(4096)).await?;
        let bytes = response[..n].to_vec();
        response.recycle();
        Ok(bytes)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut response = [0u8; 4096];
        let n = stream.read(&mut response).await?;
        Ok(response[..n].to_vec())
    }
}

#[test]
fn test_http_echo_integration() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut listener = AsyncTcpListener::bind(addr).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            let result = rust_miniss::timer::timeout(
                std::time::Duration::from_secs(1),
                connection.read_request(),
            )
            .await
            .expect("malformed request handling timed out");
            assert!(result.is_err());
        };
        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream.write_all(b"GET\r\n\r\n").await.unwrap();
        };

        future::join(server, client).await;
    });
}

#[test]
fn test_http_partial_request_eof_is_reported_and_connection_finishes() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            let result = rust_miniss::timer::timeout(
                std::time::Duration::from_secs(1),
                connection.read_request(),
            )
            .await
            .expect("partial HTTP request handling timed out");
            assert!(result.is_err(), "partial request EOF was accepted");
        };
        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream
                .write_all(b"GET /incomplete HTTP/1.1\r\nhost: localhost\r\n")
                .await
                .unwrap();
            stream.close().await.unwrap();
        };

        rust_miniss::timer::timeout(
            std::time::Duration::from_secs(2),
            futures::future::join(server, client),
        )
        .await
        .expect("partial HTTP request lifecycle timed out");
    });
}

#[test]
fn test_http_bare_lf_header_is_rejected_while_connection_stays_open() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        let (server_released_tx, server_released_rx) = futures::channel::oneshot::channel();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            let result = rust_miniss::timer::timeout(
                std::time::Duration::from_secs(1),
                connection.read_request(),
            )
            .await;
            match result {
                Ok(Err(error)) => assert_eq!(error.kind(), io::ErrorKind::InvalidData),
                Ok(Ok(_)) => panic!("bare-LF request was accepted"),
                Err(_) => panic!("bare-LF request was not rejected while the socket stayed open"),
            }
            server_released_tx
                .send(())
                .expect("client is waiting for the server result");
        };
        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream
                .write_all(b"GET / HTTP/1.1\nHost: localhost\n")
                .await
                .unwrap();
            // Keep the connection open until read_request returns so this
            // detects implementations that only reject the malformed head at EOF.
            let _ = server_released_rx.await;
        };

        future::join(server, client).await;
    });
}

#[test]
fn test_http_oversized_headers_are_rejected_and_connection_finishes() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            let result = rust_miniss::timer::timeout(
                std::time::Duration::from_secs(1),
                connection.read_request(),
            )
            .await
            .expect("oversized header handling timed out");
            assert!(result.is_err(), "oversized headers were accepted");
        };
        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            let request = format!(
                "GET / HTTP/1.1\r\nx-overflow: {}\r\n\r\n",
                "x".repeat(64 * 1024)
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            stream.close().await.unwrap();
        };

        rust_miniss::timer::timeout(
            std::time::Duration::from_secs(2),
            futures::future::join(server, client),
        )
        .await
        .expect("oversized HTTP header lifecycle timed out");
    });
}

#[test]
fn test_http_conflicting_content_length_is_rejected_and_connection_finishes() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            let result = rust_miniss::timer::timeout(
                std::time::Duration::from_secs(1),
                connection.read_request(),
            )
            .await
            .expect("conflicting Content-Length handling timed out");
            assert!(result.is_err(), "conflicting Content-Length was accepted");
        };
        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    b"POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 1\r\ncontent-length: 2\r\n\r\na",
                )
                .await
                .unwrap();
            stream.close().await.unwrap();
        };

        rust_miniss::timer::timeout(
            std::time::Duration::from_secs(2),
            futures::future::join(server, client),
        )
        .await
        .expect("conflicting Content-Length lifecycle timed out");
    });
}

#[test]
fn test_http_incomplete_body_eof_is_rejected_and_connection_finishes() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            let error = rust_miniss::timer::timeout(
                std::time::Duration::from_secs(1),
                connection.read_request(),
            )
            .await
            .expect("incomplete HTTP body handling timed out")
            .expect_err("incomplete body was accepted");
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        };
        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream
                .write_all(b"POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 5\r\n\r\nabc")
                .await
                .unwrap();
            stream.close().await.unwrap();
        };

        rust_miniss::timer::timeout(
            std::time::Duration::from_secs(2),
            futures::future::join(server, client),
        )
        .await
        .expect("incomplete HTTP body lifecycle timed out");
    });
}

#[test]
fn test_http_transfer_encoding_is_rejected_and_connection_finishes() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            let error = rust_miniss::timer::timeout(
                std::time::Duration::from_secs(1),
                connection.read_request(),
            )
            .await
            .expect("Transfer-Encoding handling timed out")
            .expect_err("unsupported Transfer-Encoding was accepted");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        };
        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    b"POST / HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
                )
                .await
                .unwrap();
            stream.close().await.unwrap();
        };

        rust_miniss::timer::timeout(
            std::time::Duration::from_secs(2),
            futures::future::join(server, client),
        )
        .await
        .expect("Transfer-Encoding lifecycle timed out");
    });
}

#[test]
fn test_http_invalid_header_name_is_rejected_before_body_wait() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            let error = rust_miniss::timer::timeout(
                std::time::Duration::from_secs(1),
                connection.read_request(),
            )
            .await
            .expect("invalid header handling timed out")
            .expect_err("invalid header name was accepted");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        };
        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream
                .write_all(b"POST / HTTP/1.1\r\nbad name: 1\r\ncontent-length: 100\r\n\r\n")
                .await
                .unwrap();
            stream.close().await.unwrap();
        };

        rust_miniss::timer::timeout(
            std::time::Duration::from_secs(2),
            futures::future::join(server, client),
        )
        .await
        .expect("invalid header lifecycle timed out");
    });
}

#[test]
fn test_futures_io_hyper_compat() {
    let request = Request::parse(b"GET /health HTTP/1.1\r\nhost: localhost\r\n\r\n").unwrap();
    let response = Response::new(StatusCode::OK).with_body("ok").to_bytes();

    assert_eq!(request.path, "/health");
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(response.ends_with(b"\r\n\r\nok"));
}

#[test]
fn test_http_send_response_vectored() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut listener = AsyncTcpListener::bind(addr).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut conn = HttpConnection::new(stream);
            for index in 0..2 {
                let request = conn.read_request().await.unwrap();
                if index == 0 {
                    assert_eq!(request.path, "/one");
                    assert_eq!(request.body, b"abc");
                } else {
                    assert_eq!(request.path, "/two");
                }
                conn.send_response(
                    Response::new(StatusCode::OK)
                        .with_header("content-type", "text/plain")
                        .with_body("hello"),
                )
                .await
                .unwrap();
            }
        };

        let client = async move {
            let mut stream = rust_miniss::net::AsyncTcpStream::connect(addr)
                .await
                .unwrap();
            stream
                .write_all(b"POST /one HTTP/1.1\r\nhost: localhost\r\ncontent-length: 3\r\n\r\nabc")
                .await
                .unwrap();
            let response = read_response(&mut stream).await.unwrap();
            assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
            assert!(response.ends_with(b"\r\n\r\nhello"));

            stream
                .write_all(b"GET /two HTTP/1.1\r\nhost: localhost\r\n\r\n")
                .await
                .unwrap();
            let response = read_response(&mut stream).await.unwrap();
            assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
            assert!(response.ends_with(b"\r\n\r\nhello"));
        };

        rust_miniss::timer::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join(server, client),
        )
        .await
        .expect("HTTP connection exchange timed out");
    });
}

#[test]
fn test_http_pipelined_requests_are_drained_from_one_connection() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut listener = AsyncTcpListener::bind(addr).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = HttpConnection::new(stream);
            for expected_path in ["/one", "/two"] {
                let request = rust_miniss::timer::timeout(
                    std::time::Duration::from_secs(1),
                    connection.read_request(),
                )
                .await
                .expect("pipelined request handling timed out")
                .unwrap();
                assert_eq!(request.path, expected_path);
                connection
                    .send_response(Response::new(StatusCode::OK).with_body("hello"))
                    .await
                    .unwrap();
            }
        };

        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    b"GET /one HTTP/1.1\r\nhost: localhost\r\n\r\n\
                      GET /two HTTP/1.1\r\nhost: localhost\r\n\r\n",
                )
                .await
                .unwrap();
            stream.close().await.unwrap();

            let mut responses = Vec::new();
            stream.read_to_end(&mut responses).await.unwrap();
            assert_eq!(
                responses
                    .windows(5)
                    .filter(|part| *part == b"hello")
                    .count(),
                2
            );
        };

        rust_miniss::timer::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join(server, client),
        )
        .await
        .expect("pipelined HTTP lifecycle timed out");
    });
}

mod hyper_compat {
    use bytes::Bytes;
    use futures::channel::oneshot;
    use futures::future::{self, Either};
    use futures::io::{AsyncReadExt, AsyncWriteExt};
    use http::{Request, Response};
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::server::conn::{http1, http2};
    use hyper::service::service_fn;
    use rust_miniss::compat::FuturesAsyncReadCompatExt;
    use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
    use rust_miniss::{MinissHyperExecutor, MinissHyperTimer, MultiCoreRuntime, Runtime};
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::sync::Arc;

    #[test]
    fn hyper_http1_connection_runs_on_miniss() {
        let runtime = Runtime::new();
        runtime.block_on(async {
            let mut listener =
                AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let addr = listener.local_addr().unwrap();

            let server = async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut http = http1::Builder::new();
                http.keep_alive(true);

                let service = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"hello"))))
                });

                http.serve_connection(stream, service).await.unwrap();
            };

            let client = async move {
                let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
                stream
                    .write_all(
                        b"GET /one HTTP/1.1\r\nhost: localhost\r\nconnection: keep-alive\r\n\r\n",
                    )
                    .await
                    .unwrap();
                stream
                    .write_all(b"GET /two HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
                    .await
                    .unwrap();
                stream.flush().await.unwrap();

                let mut response = Vec::new();
                stream.read_to_end(&mut response).await.unwrap();
                assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
                assert_eq!(
                    response.windows(5).filter(|part| *part == b"hello").count(),
                    2
                );
            };

            rust_miniss::timer::timeout(
                std::time::Duration::from_secs(5),
                future::join(server, client),
            )
            .await
            .expect("HTTP/1.1 keep-alive exchange timed out");
        });
    }

    #[test]
    fn hyper_http2_connection_runs_on_miniss() {
        let io_runtime = MultiCoreRuntime::new(Some(1)).expect("io runtime");
        let shutdown_runtime = io_runtime.clone();
        let app_runtime = Runtime::new();

        app_runtime.block_on(async move {
            let executor = MinissHyperExecutor::new(io_runtime.clone());
            let timer = MinissHyperTimer;
            let (client_done_tx, client_done_rx) = oneshot::channel();
            let (cancel_seen_tx, cancel_seen_rx) = oneshot::channel();
            let cancel_seen = Arc::new(parking_lot::Mutex::new(Some(cancel_seen_tx)));
            let mut listener =
                AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
            let addr = listener.local_addr().unwrap();

            let server = async move {
                let (stream, _) = listener.accept().await.unwrap();
                let cancel_seen = cancel_seen.clone();
                let service = service_fn(move |req: Request<Incoming>| {
                    let path = req.uri().path().to_owned();
                    let cancel_seen = cancel_seen.clone();
                    async move {
                        assert!(matches!(
                            path.as_str(),
                            "/h2/one" | "/h2/two" | "/h2/large" | "/h2/error" | "/h2/cancel"
                        ));
                        if path == "/h2/cancel" {
                            let _ = req.into_body().collect().await;
                            if let Some(tx) = cancel_seen.lock().take() {
                                let _ = tx.send(());
                            }
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(204)
                                    .body(Full::new(Bytes::new()))
                                    .unwrap(),
                            );
                        }
                        let body = if path == "/h2/large" {
                            Bytes::from(vec![b'x'; 32 * 1024])
                        } else if path == "/h2/error" {
                            Bytes::from_static(b"expected error")
                        } else {
                            Bytes::from_static(b"hello h2")
                        };
                        let status = if path == "/h2/error" { 500 } else { 200 };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(status)
                                .body(Full::new(body))
                                .unwrap(),
                        )
                    }
                });
                let mut builder = http2::Builder::new(executor);
                builder.timer(timer);
                let mut connection = Box::pin(builder.serve_connection(stream, service));
                let _ = future::select(connection.as_mut(), client_done_rx).await;
            };

            let client = async move {
                let stream = AsyncTcpStream::connect(addr).await.unwrap();
                let mut client_builder = h2::client::Builder::new();
                client_builder
                    .initial_window_size(16 * 1024)
                    .initial_connection_window_size(64 * 1024);
                let (mut sender, connection) = client_builder
                    .handshake::<_, Bytes>(stream.compat())
                    .await
                    .unwrap();
                let request = |mut sender: h2::client::SendRequest<Bytes>,
                               path: &'static str,
                               status: u16,
                               expected: Bytes| async move {
                    let request = Request::builder().uri(path).body(()).unwrap();
                    let (response_future, _) = sender.send_request(request, true).unwrap();
                    let response = rust_miniss::timer::timeout(
                        std::time::Duration::from_secs(2),
                        response_future,
                    )
                    .await
                    .expect("HTTP/2 response headers timed out")
                    .unwrap();
                    assert_eq!(response.status().as_u16(), status);
                    let mut body = response.into_body();
                    let mut data = Vec::new();
                    while let Some(chunk) = body.data().await {
                        let chunk = chunk.unwrap();
                        let len = chunk.len();
                        data.extend_from_slice(&chunk);
                        body.flow_control().release_capacity(len).unwrap();
                    }
                    assert_eq!(data, expected);
                };
                let first = request(
                    sender.clone(),
                    "https://localhost/h2/one",
                    200,
                    Bytes::from_static(b"hello h2"),
                );
                let second = request(
                    sender.clone(),
                    "https://localhost/h2/two",
                    200,
                    Bytes::from_static(b"hello h2"),
                );
                let large = Bytes::from(vec![b'x'; 32 * 1024]);
                let third = request(sender.clone(), "https://localhost/h2/large", 200, large);
                let fourth = request(
                    sender.clone(),
                    "https://localhost/h2/error",
                    500,
                    Bytes::from_static(b"expected error"),
                );
                let request_task = async move {
                    future::join4(first, second, third, fourth).await;
                    let request = Request::builder()
                        .uri("https://localhost/h2/cancel")
                        .body(())
                        .unwrap();
                    let (response, mut cancel_stream) =
                        sender.send_request(request, false).unwrap();
                    cancel_stream.send_reset(h2::Reason::CANCEL);
                    assert!(response.await.is_err(), "reset stream returned a response");
                    rust_miniss::timer::timeout(std::time::Duration::from_secs(2), cancel_seen_rx)
                        .await
                        .expect("HTTP/2 cancellation was not observed")
                        .expect("HTTP/2 cancellation notification dropped");
                    let _ = client_done_tx.send(());
                };
                let mut connection = Box::pin(connection);
                match future::select(connection.as_mut(), Box::pin(request_task)).await {
                    Either::Left((_connection, request_task)) => {
                        request_task.await;
                        let _ = rust_miniss::timer::timeout(
                            std::time::Duration::from_secs(2),
                            connection,
                        )
                        .await
                        .expect("HTTP/2 peer close was not observed by the client");
                    }
                    Either::Right((_request_task, connection)) => {
                        let _ = rust_miniss::timer::timeout(
                            std::time::Duration::from_secs(2),
                            connection,
                        )
                        .await
                        .expect("HTTP/2 peer close was not observed by the client");
                    }
                }
            };

            rust_miniss::timer::timeout(
                std::time::Duration::from_secs(5),
                future::join(server, client),
            )
            .await
            .expect("HTTP/2 exchange timed out");
        });

        shutdown_runtime
            .shutdown_with_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        Arc::try_unwrap(shutdown_runtime)
            .expect("runtime still referenced")
            .join()
            .expect("worker join");
    }

    /// Pin for the `HttpServer` facade (`rust_miniss::HttpServer`): the factory
    /// runs once per shard on that shard's thread (it hands out `!Send`
    /// `Rc<Cell<_>>` state), port 0 is resolved once to a concrete shared
    /// port, and `shutdown_with_timeout` blocks until an in-flight request has
    /// been answered and its keep-alive connection closed gracefully: the
    /// helper thread measures that the drain waited out the handler's sleep
    /// (a shutdown that returned without draining fails the lower bound), and
    /// the client reads the full `200 OK` response after the shutdown call.
    #[test]
    fn http_server_serves_and_drains_inflight_requests() {
        use rust_miniss::HttpServer;
        use std::cell::Cell;
        use std::io::{Read as _, Write as _};
        use std::rc::Rc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let runtime = MultiCoreRuntime::new(Some(2)).expect("runtime");
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let slow_started = Arc::new(AtomicBool::new(false));
        let total_hits = Arc::new(AtomicUsize::new(0));

        let factory_calls_shard = factory_calls.clone();
        let slow_started_shard = slow_started.clone();
        let total_hits_shard = total_hits.clone();
        let server = HttpServer::new(runtime.clone(), "127.0.0.1:0".parse().unwrap())
            .drain_timeout(Duration::from_secs(5))
            .serve(move || {
                factory_calls_shard.fetch_add(1, Ordering::AcqRel);
                // Shard-local state: `!Send`, created on the worker thread.
                let hits = Rc::new(Cell::new(0u64));
                let slow_started = slow_started_shard.clone();
                let total_hits = total_hits_shard.clone();
                service_fn(move |req: Request<Incoming>| {
                    let hits = hits.clone();
                    let slow_started = slow_started.clone();
                    let total_hits = total_hits.clone();
                    async move {
                        hits.set(hits.get() + 1);
                        total_hits.fetch_add(1, Ordering::AcqRel);
                        if req.uri().path() == "/slow" {
                            slow_started.store(true, Ordering::Release);
                            rust_miniss::timer::sleep(Duration::from_millis(200)).await;
                        }
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    }
                })
            })
            .expect("HttpServer::serve");
        let addr = server.local_addr();
        assert_ne!(addr.port(), 0, "port 0 must resolve to a concrete port");
        assert_eq!(
            factory_calls.load(Ordering::Acquire),
            2,
            "the factory runs once per shard"
        );

        // The helper thread performs the graceful shutdown as soon as the
        // slow handler is running, and reports how long the drain took.
        let slow_for_shutdown = slow_started.clone();
        let shutdown = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !slow_for_shutdown.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "the slow request never reached the shard service"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            let begin = Instant::now();
            let drained = server.shutdown_with_timeout(Duration::from_secs(5));
            (drained, begin.elapsed())
        });

        // Slow in-flight request on a plain std client with bounded socket
        // timeouts, so a hang is a failure, not a stuck test.
        let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .expect("connect to HttpServer");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nhost: localhost\r\nconnection: keep-alive\r\n\r\n")
            .expect("write request");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("read response");
        let text = String::from_utf8_lossy(&response);
        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "in-flight request must complete during drain: {text:?}"
        );
        assert!(text.ends_with("ok"), "response body: {text:?}");

        let (drained, waited) = shutdown.join().expect("shutdown thread");
        assert!(
            drained,
            "shutdown_with_timeout must report a drained server"
        );
        assert!(
            waited >= Duration::from_millis(150),
            "shutdown_with_timeout returned before the in-flight request finished: waited {waited:?}"
        );
        assert_eq!(
            total_hits.load(Ordering::Acquire),
            1,
            "exactly the in-flight request was served"
        );

        runtime
            .shutdown_with_timeout(Duration::from_secs(5))
            .expect("runtime shutdown");
        runtime
            .join_with_timeout(Duration::from_secs(5))
            .expect("worker join");
    }
    /// Pin for `HttpServer::http2()` (h2c, prior knowledge): the server's
    /// scoped `!Send` executor carries a shard-local `Rc<Cell<_>>` service
    /// over HTTP/2, a slow in-flight stream is served to completion, and
    /// `shutdown_with_timeout` blocks until it has been answered — a shutdown
    /// that did not wait fails the lower bound.
    #[test]
    fn http_server_http2_serves_and_drains_inflight_requests() {
        use rust_miniss::HttpServer;
        use std::cell::Cell;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let runtime = MultiCoreRuntime::new(Some(2)).expect("runtime");
        let slow_started = Arc::new(AtomicBool::new(false));
        let total_hits = Arc::new(AtomicUsize::new(0));
        let slow_started_shard = slow_started.clone();
        let total_hits_shard = total_hits.clone();
        let server = HttpServer::new(runtime.clone(), "127.0.0.1:0".parse().unwrap())
            .drain_timeout(Duration::from_secs(5))
            .http2()
            .serve(move || {
                let hits = Rc::new(Cell::new(0u64));
                let slow_started = slow_started_shard.clone();
                let total_hits = total_hits_shard.clone();
                service_fn(move |req: Request<Incoming>| {
                    let hits = hits.clone();
                    let slow_started = slow_started.clone();
                    let total_hits = total_hits.clone();
                    async move {
                        hits.set(hits.get() + 1);
                        total_hits.fetch_add(1, Ordering::AcqRel);
                        if req.uri().path() == "/slow" {
                            slow_started.store(true, Ordering::Release);
                            rust_miniss::timer::sleep(Duration::from_millis(200)).await;
                        }
                        Ok::<_, Infallible>(
                            Response::builder()
                                .header("content-type", "text/plain")
                                .body(Full::new(Bytes::from_static(b"ok")))
                                .unwrap(),
                        )
                    }
                })
            })
            .expect("HttpServer::serve (h2c)");
        let addr = server.local_addr();

        let shutdown = {
            let slow_started = slow_started.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !slow_started.load(Ordering::Acquire) {
                    assert!(
                        Instant::now() < deadline,
                        "the slow request never reached the shard service"
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
                let begin = Instant::now();
                let drained = server.shutdown_with_timeout(Duration::from_secs(5));
                (drained, begin.elapsed())
            })
        };

        // h2 prior-knowledge client on its own local runtime.
        let client_runtime = Runtime::new();
        client_runtime.block_on(async {
            let stream = AsyncTcpStream::connect(addr).await.expect("connect");
            let (mut sender, connection) = h2::client::Builder::new()
                .handshake::<_, Bytes>(stream.compat())
                .await
                .expect("h2 handshake");
            let request = Request::builder()
                .method("GET")
                .uri("https://localhost/slow")
                .body(())
                .unwrap();
            let (response_fut, _send) = sender.send_request(request, true).expect("send request");
            let request_fut = async {
                let response = response_fut.await.expect("response");
                assert_eq!(response.status().as_u16(), 200);
                let mut body = response.into_body();
                let mut data = Vec::new();
                while let Some(chunk) = body.data().await {
                    let chunk = chunk.expect("body chunk");
                    data.extend_from_slice(&chunk);
                    body.flow_control().release_capacity(chunk.len()).unwrap();
                }
                assert_eq!(data, b"ok");
            };
            rust_miniss::timer::timeout(Duration::from_secs(5), async {
                futures::pin_mut!(request_fut);
                futures::pin_mut!(connection);
                match future::select(request_fut, connection).await {
                    Either::Left(((), _connection)) => {}
                    Either::Right((_, request_fut)) => request_fut.await,
                }
            })
            .await
            .expect("HTTP/2 client flow timed out");
        });

        let (drained, waited) = shutdown.join().expect("shutdown thread");
        assert!(
            drained,
            "shutdown_with_timeout must report a drained server"
        );
        assert!(
            waited >= Duration::from_millis(150),
            "shutdown_with_timeout returned before the in-flight stream finished: waited {waited:?}"
        );
        assert_eq!(
            total_hits.load(Ordering::Acquire),
            1,
            "exactly the in-flight stream was served"
        );

        runtime
            .shutdown_with_timeout(Duration::from_secs(5))
            .expect("runtime shutdown");
        runtime
            .join_with_timeout(Duration::from_secs(5))
            .expect("worker join");
    }

    /// Pin for `HttpServer::tls(...)` (feature `tls`): a rustls client
    /// completes a TLS 1.3 handshake with the per-shard server config, the
    /// slow in-flight request is answered, and `shutdown_with_timeout` waits
    /// for it before returning — a server that ignored the TLS config would
    /// fail the client handshake, and one that did not wait would fail the
    /// lower bound.
    #[cfg(feature = "tls")]
    #[test]
    fn http_server_tls_serves_and_drains_inflight_requests() {
        use rcgen::generate_simple_self_signed;
        use rust_miniss::tls::TlsStream;
        use rust_miniss::{HttpServer, Runtime};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use std::cell::Cell;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let cert = generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let certificate: CertificateDer<'static> = cert.cert.into();
        let key = PrivateKeyDer::Pkcs8(cert.key_pair.serialize_der().into());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.clone()).unwrap();
        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let runtime = MultiCoreRuntime::new(Some(2)).expect("runtime");
        let slow_started = Arc::new(AtomicBool::new(false));
        let slow_started_shard = slow_started.clone();
        let server = HttpServer::new(runtime.clone(), "127.0.0.1:0".parse().unwrap())
            .drain_timeout(Duration::from_secs(5))
            .tls(Arc::new(server_config))
            .serve(move || {
                let hits = Rc::new(Cell::new(0u64));
                let slow_started = slow_started_shard.clone();
                service_fn(move |req: Request<Incoming>| {
                    let hits = hits.clone();
                    let slow_started = slow_started.clone();
                    async move {
                        hits.set(hits.get() + 1);
                        if req.uri().path() == "/slow" {
                            slow_started.store(true, Ordering::Release);
                            rust_miniss::timer::sleep(Duration::from_millis(200)).await;
                        }
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    }
                })
            })
            .expect("HttpServer::serve (tls)");
        let addr = server.local_addr();

        let shutdown = {
            let slow_started = slow_started.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !slow_started.load(Ordering::Acquire) {
                    assert!(
                        Instant::now() < deadline,
                        "the slow request never reached the shard service"
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
                let begin = Instant::now();
                let drained = server.shutdown_with_timeout(Duration::from_secs(5));
                (drained, begin.elapsed())
            })
        };

        let client_runtime = Runtime::new();
        client_runtime.block_on(async {
            let tcp = AsyncTcpStream::connect(addr).await.expect("connect");
            let mut tls = TlsStream::connect_with_config("localhost", tcp, client_config)
                .await
                .expect("tls handshake");
            tls.write_all(
                b"GET /slow HTTP/1.1\r\nhost: localhost\r\nconnection: keep-alive\r\n\r\n",
            )
            .await
            .expect("write request");
            let mut response = Vec::new();
            rust_miniss::timer::timeout(Duration::from_secs(5), tls.read_to_end(&mut response))
                .await
                .expect("TLS response timed out")
                .expect("read response");
            let text = String::from_utf8_lossy(&response);
            assert!(
                text.starts_with("HTTP/1.1 200 OK"),
                "in-flight TLS request must complete during drain: {text:?}"
            );
            assert!(text.ends_with("ok"), "TLS response body: {text:?}");
        });

        let (drained, waited) = shutdown.join().expect("shutdown thread");
        assert!(
            drained,
            "shutdown_with_timeout must report a drained server"
        );
        assert!(
            waited >= Duration::from_millis(150),
            "shutdown_with_timeout returned before the in-flight request finished: waited {waited:?}"
        );

        runtime
            .shutdown_with_timeout(Duration::from_secs(5))
            .expect("runtime shutdown");
        runtime
            .join_with_timeout(Duration::from_secs(5))
            .expect("worker join");
    }
    /// Pin for the combined HTTP/2-over-TLS facade:
    /// `HttpServer::http2().tls(...)` runs the h2 prior-knowledge framing
    /// inside the TLS session (the caller's `ServerConfig` carries ALPN
    /// `h2`). A slow in-flight stream is answered to completion and
    /// `shutdown_with_timeout` waits for it. A server that dropped either
    /// builder would fail the TLS handshake/ALPN, the HTTP/2 preface, or the
    /// drain lower bound.
    #[cfg(feature = "tls")]
    #[test]
    fn http_server_tls_http2_serves_and_drains_inflight_requests() {
        use rcgen::generate_simple_self_signed;
        use rust_miniss::tls::TlsStream;
        use rust_miniss::{HttpServer, Runtime};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use std::cell::Cell;
        use std::rc::Rc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let cert = generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let certificate: CertificateDer<'static> = cert.cert.into();
        let key = PrivateKeyDer::Pkcs8(cert.key_pair.serialize_der().into());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .unwrap();
        server_config.alpn_protocols = vec![b"h2".to_vec()];
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.clone()).unwrap();
        let mut client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_config.alpn_protocols = vec![b"h2".to_vec()];

        let runtime = MultiCoreRuntime::new(Some(2)).expect("runtime");
        let slow_started = Arc::new(AtomicBool::new(false));
        let slow_started_shard = slow_started.clone();
        let server = HttpServer::new(runtime.clone(), "127.0.0.1:0".parse().unwrap())
            .drain_timeout(Duration::from_secs(5))
            .http2()
            .tls(Arc::new(server_config))
            .serve(move || {
                let hits = Rc::new(Cell::new(0u64));
                let slow_started = slow_started_shard.clone();
                service_fn(move |req: Request<Incoming>| {
                    let hits = hits.clone();
                    let slow_started = slow_started.clone();
                    async move {
                        hits.set(hits.get() + 1);
                        if req.uri().path() == "/slow" {
                            slow_started.store(true, Ordering::Release);
                            rust_miniss::timer::sleep(Duration::from_millis(200)).await;
                        }
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    }
                })
            })
            .expect("HttpServer::serve (tls + http2)");
        let addr = server.local_addr();

        let shutdown = {
            let slow_started = slow_started.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !slow_started.load(Ordering::Acquire) {
                    assert!(
                        Instant::now() < deadline,
                        "the slow request never reached the shard service"
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
                let begin = Instant::now();
                let drained = server.shutdown_with_timeout(Duration::from_secs(5));
                (drained, begin.elapsed())
            })
        };

        let client_runtime = Runtime::new();
        client_runtime.block_on(async {
            let tcp = AsyncTcpStream::connect(addr).await.expect("connect");
            let tls = TlsStream::connect_with_config("localhost", tcp, client_config)
                .await
                .expect("tls handshake");
            let (mut sender, connection) = h2::client::Builder::new()
                .handshake::<_, Bytes>(tls.compat())
                .await
                .expect("h2 handshake over TLS");
            let request = Request::builder()
                .method("GET")
                .uri("https://localhost/slow")
                .body(())
                .unwrap();
            let (response_fut, _send) = sender.send_request(request, true).expect("send request");
            let request_fut = async {
                let response = response_fut.await.expect("response");
                assert_eq!(response.status().as_u16(), 200);
                let mut body = response.into_body();
                let mut data = Vec::new();
                while let Some(chunk) = body.data().await {
                    let chunk = chunk.expect("body chunk");
                    data.extend_from_slice(&chunk);
                    body.flow_control().release_capacity(chunk.len()).unwrap();
                }
                assert_eq!(data, b"ok");
            };
            rust_miniss::timer::timeout(Duration::from_secs(5), async {
                futures::pin_mut!(request_fut);
                futures::pin_mut!(connection);
                match future::select(request_fut, connection).await {
                    Either::Left(((), _connection)) => {}
                    Either::Right((_, request_fut)) => request_fut.await,
                }
            })
            .await
            .expect("HTTP/2-over-TLS client flow timed out");
        });

        let (drained, waited) = shutdown.join().expect("shutdown thread");
        assert!(
            drained,
            "shutdown_with_timeout must report a drained server"
        );
        assert!(
            waited >= Duration::from_millis(150),
            "shutdown_with_timeout returned before the in-flight stream finished: waited {waited:?}"
        );

        runtime
            .shutdown_with_timeout(Duration::from_secs(5))
            .expect("runtime shutdown");
        runtime
            .join_with_timeout(Duration::from_secs(5))
            .expect("worker join");
    }
}
