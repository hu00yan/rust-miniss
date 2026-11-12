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
}
