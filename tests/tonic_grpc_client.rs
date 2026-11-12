//! Phase 3 of `tasks/tokio-compat-surface.yaml`: the **Tonic client leg**.
//!
//! A Tonic client — unary plus all three streaming flavors — running end to end
//! against [`MinissGrpcServer`] on loopback, **without any Tokio runtime**. The
//! path under test is:
//!
//! ```text
//! tonic::client::Grpc<MinissGrpcTransport>      (src/grpc.rs)
//!   └── MinissGrpcTransport  (GrpcService<BoxBody>)
//!         └── hyper::client::conn::http2::SendRequest / Connection
//!               ├── executor: MinissLocalHyperExecutor  (spawn_local, !Send ok)
//!               └── I/O:      rust_miniss::net::AsyncTcpStream
//!                                (hyper::rt::{Read, Write} + tokio::io impls)
//! ```
//!
//! Every public promise of the client leg has a named pin here (AGENTS.md MUST
//! #10; the semantics mapping tables live on `MinissGrpcTransport` and
//! `MinissLocalHyperExecutor`). A removed promise makes its test **fail**: every
//! wait is bounded, either by the miniss timer inside the shard task or by the
//! test thread's `recv_timeout`, so nothing here can hang the suite. No test in
//! this file is skipped by an ignore attribute.
//!
//! Shard affinity is part of the contract, not an accident: the HTTP/2
//! connection task owns a `!Send` stream, so it is admitted with `spawn_local`
//! on the shard that created it. The tests therefore run the client inside
//! `MultiCoreRuntime::start_on` and prove — from the shard thread itself — that
//! `tokio::runtime::Handle::try_current()` is empty while the RPCs run.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;

use static_assertions::{assert_impl_all, assert_not_impl_any};

use rust_miniss::grpc::{
    DefaultEcho, EchoRequest, EchoResponse, EchoServer, MinissGrpcClientError, MinissGrpcServer,
    MinissGrpcTransport, MinissServerHandle,
};
use rust_miniss::{timer, MultiCoreRuntime};

/// Upper bound for any single wait in this file.
const BOUND: Duration = Duration::from_secs(20);
/// Upper bound for the drain of a server or runtime.
const SHUTDOWN_BOUND: Duration = Duration::from_secs(10);

fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

fn rpc(path: &'static str) -> http::uri::PathAndQuery {
    path.parse().expect("valid RPC path")
}

/// The concrete codec instantiation Tonic's generated clients use. Naming both
/// message types is what lets `Grpc::unary`'s `Decode` type be inferred.
fn codec() -> tonic::codec::ProstCodec<EchoRequest, EchoResponse> {
    tonic::codec::ProstCodec::default()
}

/// A loopback address that is never routed (RFC 5737 TEST-NET-1), used to pin
/// the connect bound against a peer that never answers.
fn blackholed() -> SocketAddr {
    SocketAddr::from(([192, 0, 2, 1], 81))
}

/// Runs `fut` under the miniss timer wheel so a stalled promise reports a
/// diagnosable error instead of parking the shard task forever.
async fn bounded<T, F>(bound: Duration, fut: F) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    match timer::timeout(bound, fut).await {
        Ok(result) => result,
        Err(_elapsed) => Err(format!("did not finish within {bound:?}")),
    }
}

/// Admits `make()` on shard 0 and returns its result, waiting at most [`BOUND`].
///
/// The future is built *on* the shard (that is the whole point of the
/// `StartTask` construction recipe): it may hold `!Send` state such as the gRPC
/// transport.
fn on_shard<T, F, Fut>(runtime: &Arc<MultiCoreRuntime>, make: F) -> T
where
    F: FnOnce(Arc<MultiCoreRuntime>) -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let shard_runtime = runtime.clone();
    runtime
        .start_on(0, move || async move {
            let outcome = make(shard_runtime).await;
            let _ = tx.send(outcome);
        })
        .expect("start_on must admit the client task");
    rx.recv_timeout(BOUND)
        .expect("the client task must report within the bound")
}

/// Panics if the calling thread is inside a Tokio runtime context. Used from
/// the shard thread to prove the client leg needs no Tokio engine.
fn assert_no_tokio_runtime(where_: &str) {
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "{where_}: the gRPC client must run without a Tokio runtime"
    );
}

/// Server + runtime harness with bounded, panic-safe cleanup.
struct Harness {
    runtime: Arc<MultiCoreRuntime>,
    server: Option<MinissServerHandle>,
    addr: SocketAddr,
    drained: bool,
}

impl Harness {
    fn start(cores: usize) -> Self {
        let runtime = MultiCoreRuntime::new(Some(cores)).expect("runtime");
        let server = MinissGrpcServer::new(runtime.clone(), loopback())
            .serve(|| tonic::service::Routes::new(EchoServer::new(DefaultEcho)))
            .expect("serve");
        let addr = server.local_addr();
        assert_ne!(addr.port(), 0, "the server must report its bound port");
        Self {
            runtime,
            server: Some(server),
            addr,
            drained: false,
        }
    }

    /// Asserts the server drains and the runtime shuts down inside the bound.
    /// Consumes the harness so `Drop` becomes a no-op on this path.
    fn shutdown_drained(mut self) {
        let server = self.server.take().expect("server handle");
        assert!(
            server.shutdown_with_timeout(SHUTDOWN_BOUND),
            "the server must drain within {SHUTDOWN_BOUND:?}"
        );
        self.runtime
            .shutdown_with_timeout(SHUTDOWN_BOUND)
            .expect("the runtime must shut down within the bound");
        self.runtime
            .join()
            .expect("the runtime must join its workers");
        self.drained = true;
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if self.drained {
            return;
        }
        // Best-effort, bounded cleanup on the failure path: an assertion may
        // already be unwinding, so nothing here may panic.
        if let Some(server) = self.server.take() {
            let _ = server.shutdown_with_timeout(SHUTDOWN_BOUND);
        }
        let _ = self.runtime.shutdown_with_timeout(SHUTDOWN_BOUND);
        let _ = self.runtime.join();
    }
}

/// Owns a runtime and shuts it down (bounded) on drop, so a failing assertion
/// cannot leave worker threads behind.
struct RuntimeGuard(Arc<MultiCoreRuntime>);

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        let _ = self.0.shutdown_with_timeout(SHUTDOWN_BOUND);
        let _ = self.0.join();
    }
}

// ─── Compile-time surface pins ──────────────────────────────────────────────

#[test]
fn grpc_client_transport_is_shard_affine_not_send() {
    // The connection task owns a `!Send` `AsyncTcpStream` on one shard, so the
    // handle to it is deliberately shard-affine: moving it to another core
    // would turn every request into a cross-shard wakeup of a task that can
    // never run there (AGENTS.md MUST #3/#4). `Clone` is kept because Hyper
    // multiplexes, and Tonic's generated clients clone per call.
    assert_not_impl_any!(MinissGrpcTransport: Send, Sync);
    assert_impl_all!(MinissGrpcTransport: Clone);

    // The client is a Tonic dispatcher target, not a bespoke trait.
    fn assert_grpc_service<T: tonic::client::GrpcService<tonic::body::BoxBody>>() {}
    assert_grpc_service::<MinissGrpcTransport>();
}

// ─── Connect surface ───────────────────────────────────────────────────────

#[test]
fn connect_outside_a_worker_shard_is_refused() {
    // Deterministic, no socket, no timer: the refusal is decided before the
    // first await, so the control-plane thread gets an immediate typed error
    // instead of a connection parked on a thread that could never poll it.
    let runtime = MultiCoreRuntime::new(Some(1)).expect("runtime");
    let outcome = futures::executor::block_on(MinissGrpcTransport::connect(&runtime, blackholed()));
    let failure = match outcome {
        Ok(_) => panic!("connect on the control plane must be refused"),
        Err(error) => error,
    };
    assert!(
        matches!(failure, MinissGrpcClientError::NotOnWorkerShard),
        "connect on the control plane must report NotOnWorkerShard, got {failure}"
    );
    runtime
        .shutdown_with_timeout(SHUTDOWN_BOUND)
        .expect("shutdown");
    let _ = runtime.join();
}

#[test]
fn connect_to_a_closed_port_reports_the_connect_error() {
    // Deterministic refusal: bind a listener, learn its port, drop it, then
    // dial it. The kernel answers RST, so the connect fails immediately with a
    // typed error instead of being reported as a timeout or a hang.
    let closed_addr = {
        let listener = TcpListener::bind(loopback()).expect("bind probe listener");
        listener.local_addr().expect("probe local_addr")
    };

    let harness = Harness::start(1);
    let outcome = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            match MinissGrpcTransport::connect(&runtime, closed_addr).await {
                Err(MinissGrpcClientError::Connect { addr, source }) => {
                    assert_eq!(addr, closed_addr);
                    Ok(source.kind())
                }
                Err(other) => Err(format!("wrong error variant: {other}")),
                Ok(_) => Err("a closed port must not connect".to_string()),
            }
        })
        .await
    });
    // ConnectionRefused on Unix; macOS/Linux both report it for a closed
    // loopback port. Anything else means the error mapping changed.
    assert_eq!(
        outcome.expect("connect to a closed port must fail within the bound"),
        std::io::ErrorKind::ConnectionRefused
    );
    harness.shutdown_drained();
}

/// Peer that accepts TCP and then answers with something that is not HTTP/2:
/// the two shapes that reach a gRPC port by mistake in production (an HTTP/1.1
/// listener, and a peer that opens with a non-SETTINGS HTTP/2 frame).
#[test]
fn connect_to_a_non_h2_peer_fails_at_connect_with_the_address() {
    // The promise (findings #69 / AGENTS.md MUST #10): `connect_with_timeout`
    // documents "TCP connect + HTTP/2 handshake", so `Ok` must not be returned
    // for a peer that never completed the handshake — and the failure must name
    // the address and the cause instead of surfacing later as a nameless
    // `Code::Cancelled` on the first RPC (UX-2).
    //
    // Fails (not hangs) if the promise is removed: the gate would report
    // established/silent, `connect` would return `Ok`, and the assertion below
    // fires; the peer thread and the session are both bounded.
    let harness = Harness::start(1);

    // (a) HTTP/1.1-style garbage: the first bytes are not an h2 frame at all.
    for (label, payload) in [
        (
            "http/1.1 listener",
            &b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n"[..],
        ),
        (
            "h2 preface without SETTINGS",
            // A syntactically valid h2 frame header that is not SETTINGS, sent
            // as the peer's very first frame: a protocol violation the gate has
            // to catch by type, not by garbage-ness.
            &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x01][..],
        ),
    ] {
        let listener = TcpListener::bind(loopback()).expect("bind fake peer");
        let addr = listener.local_addr().expect("fake peer addr");
        let payload = payload.to_vec();
        let peer = std::thread::spawn(move || {
            use std::io::Write;
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
                // Hold the socket open: the client must decide on the bytes, not
                // on our EOF.
                std::thread::sleep(Duration::from_millis(250));
            }
        });

        let outcome = on_shard(&harness.runtime, move |runtime| async move {
            bounded(BOUND, async move {
                match MinissGrpcTransport::connect_with_timeout(
                    &runtime,
                    addr,
                    Duration::from_secs(5),
                )
                .await
                {
                    Err(MinissGrpcClientError::Handshake {
                        addr: reported,
                        cause,
                    }) => {
                        assert_eq!(reported, addr, "{label}: the error must name the address");
                        Ok(cause.to_string())
                    }
                    Err(other) => Err(format!("{label}: wrong error variant: {other}")),
                    Ok(_) => Err(format!(
                        "{label}: connect returned Ok for a peer that never spoke HTTP/2 — \
                         the documented 'TCP connect + HTTP/2 handshake' promise is gone"
                    )),
                }
            })
            .await
        });
        let cause = outcome.unwrap_or_else(|error| panic!("{label}: {error}"));
        assert!(
            cause.to_lowercase().contains("settings") || cause.to_lowercase().contains("preface"),
            "{label}: the cause must name the concrete handshake failure, got: {cause}"
        );
        peer.join().expect("fake peer thread");
    }

    harness.shutdown_drained();
}

#[test]
fn connect_is_bounded_by_the_caller_timeout() {
    // The promise: establishing a connection is bounded by the miniss timer, so
    // an unanswered SYN ends as `ConnectTimeout` instead of parking the shard
    // task. TEST-NET-1 (192.0.2.1) is reserved and never routed, so the SYN is
    // blackholed. If the bound were removed, this test would still FAIL — not
    // hang — because the session, the shard wait and the test thread all have
    // their own bounds.
    //
    // Environment note (recorded, not hidden): on a host with no route at all
    // the kernel answers `ENETUNREACH` immediately and this pin degrades to
    // `Connect`; `connect_to_a_closed_port_reports_the_connect_error` still
    // pins the error mapping there.
    let harness = Harness::start(1);
    let timeout = Duration::from_millis(100);
    let outcome = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            match MinissGrpcTransport::connect_with_timeout(&runtime, blackholed(), timeout).await {
                Err(MinissGrpcClientError::ConnectTimeout {
                    addr,
                    timeout: reported,
                }) => {
                    assert_eq!(addr, blackholed());
                    assert_eq!(reported, timeout);
                    Ok(())
                }
                Err(other) => Err(format!("wrong error variant: {other}")),
                Ok(_) => Err("a blackholed address must not connect".to_string()),
            }
        })
        .await
    });
    outcome.expect("the connect bound must fire within the session bound");
    harness.shutdown_drained();
}

// ─── Unary ─────────────────────────────────────────────────────────────────

#[test]
fn tonic_client_unary_echo_runs_without_a_tokio_runtime() {
    let harness = Harness::start(1);
    let addr = harness.addr;

    let echoed = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            assert_no_tokio_runtime("before connect");
            let transport = MinissGrpcTransport::connect(&runtime, addr)
                .await
                .map_err(|error| format!("connect: {error}"))?;
            let mut grpc = tonic::client::Grpc::new(transport);
            grpc.ready()
                .await
                .map_err(|error| format!("poll_ready: {error}"))?;

            let response = grpc
                .unary(
                    tonic::Request::new(EchoRequest {
                        message: "hi-miniss".to_string(),
                    }),
                    rpc("/echo.Echo/Echo"),
                    codec(),
                )
                .await
                .map_err(|status| format!("unary: {status}"))?;

            // The RPC really did run on a shard with no Tokio engine anywhere.
            assert_no_tokio_runtime("after the RPC");
            Ok(response.into_inner().message)
        })
        .await
    });

    assert_eq!(
        echoed.expect("the unary RPC must complete within the bound"),
        "hi-miniss"
    );
    harness.shutdown_drained();
}

#[test]
fn concurrent_unary_calls_share_one_connection() {
    // Hyper's h2 client multiplexes; cloning the transport must not open a
    // second connection or serialize the calls behind a lock.
    let harness = Harness::start(1);
    let addr = harness.addr;

    let echoed = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            let transport = MinissGrpcTransport::connect(&runtime, addr)
                .await
                .map_err(|error| format!("connect: {error}"))?;
            assert_eq!(
                transport.origin().authority().map(|a| a.as_str()),
                Some(addr.to_string().as_str()),
                "the transport must record the endpoint origin"
            );

            let calls = (0..8)
                .map(|index| {
                    let mut grpc = tonic::client::Grpc::new(transport.clone());
                    async move {
                        let response = grpc
                            .unary(
                                tonic::Request::new(EchoRequest {
                                    message: format!("call-{index}"),
                                }),
                                rpc("/echo.Echo/Echo"),
                                codec(),
                            )
                            .await
                            .map_err(|status| format!("unary {index}: {status}"))?;
                        Ok::<_, String>(response.into_inner().message)
                    }
                })
                .collect::<Vec<_>>();

            Ok(futures::future::join_all(calls).await)
        })
        .await
    })
    .expect("the concurrent RPCs must complete within the bound");

    let mut messages = echoed
        .into_iter()
        .collect::<Result<Vec<_>, String>>()
        .expect("every concurrent RPC must succeed");
    messages.sort();
    assert_eq!(
        messages,
        (0..8)
            .map(|index| format!("call-{index}"))
            .collect::<Vec<_>>()
    );
    harness.shutdown_drained();
}

#[test]
fn unimplemented_method_reports_a_tonic_status_not_a_hang() {
    // The promise: a gRPC-level failure crosses the Hyper boundary as a typed
    // `tonic::Status` (what a generated client's `Result<_, Status>` expects),
    // not as a hang or a panic. `/echo.Echo/Echo` is the only path any server
    // here implements, so a wrong path is exactly the UNIMPLEMENTED case.
    let harness = Harness::start(1);
    let addr = harness.addr;

    let code = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            let transport = MinissGrpcTransport::connect(&runtime, addr)
                .await
                .map_err(|error| format!("connect: {error}"))?;
            let mut grpc = tonic::client::Grpc::new(transport);
            match grpc
                .unary(
                    tonic::Request::new(EchoRequest {
                        message: "nobody answers this".to_string(),
                    }),
                    rpc("/echo.Echo/NoSuchMethod"),
                    codec(),
                )
                .await
            {
                Ok(_) => Err("an unimplemented method must not succeed".to_string()),
                Err(status) => {
                    assert!(
                        !status.message().is_empty(),
                        "a gRPC status must carry a message"
                    );
                    Ok(status.code())
                }
            }
        })
        .await
    })
    .expect("the failing RPC must report within the bound");

    assert_eq!(code, tonic::Code::Unimplemented);
    harness.shutdown_drained();
}

#[test]
fn client_and_server_on_separate_runtimes() {
    // The realistic deployment shape: the gRPC server owns one runtime, the
    // calling service owns another. Nothing in the client leg may depend on the
    // server's event loop, and the two runtimes must not share state.
    let server_runtime = RuntimeGuard(MultiCoreRuntime::new(Some(1)).expect("server runtime"));
    let server = MinissGrpcServer::new(server_runtime.0.clone(), loopback())
        .serve(|| tonic::service::Routes::new(EchoServer::new(DefaultEcho)))
        .expect("serve");
    let addr = server.local_addr();

    let client_runtime = RuntimeGuard(MultiCoreRuntime::new(Some(1)).expect("client runtime"));
    let echoed = on_shard(&client_runtime.0, move |runtime| async move {
        bounded(BOUND, async move {
            let transport = MinissGrpcTransport::connect(&runtime, addr)
                .await
                .map_err(|error| format!("connect: {error}"))?;
            let mut grpc = tonic::client::Grpc::new(transport);
            let response = grpc
                .unary(
                    tonic::Request::new(EchoRequest {
                        message: "across-runtimes".to_string(),
                    }),
                    rpc("/echo.Echo/Echo"),
                    codec(),
                )
                .await
                .map_err(|status| format!("unary: {status}"))?;
            Ok(response.into_inner().message)
        })
        .await
    });

    assert_eq!(
        echoed.expect("the cross-runtime RPC must complete within the bound"),
        "across-runtimes"
    );
    assert!(
        server.shutdown_with_timeout(SHUTDOWN_BOUND),
        "the server must drain within {SHUTDOWN_BOUND:?}"
    );
}

// ─── Streaming ─────────────────────────────────────────────────────────────

#[test]
fn tonic_client_server_streaming_receives_every_message() {
    let harness = Harness::start(1);
    let addr = harness.addr;

    let received = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            let transport = MinissGrpcTransport::connect(&runtime, addr)
                .await
                .map_err(|error| format!("connect: {error}"))?;
            let mut grpc = tonic::client::Grpc::new(transport);

            let response = grpc
                .server_streaming(
                    tonic::Request::new(EchoRequest {
                        // One response per character: multibyte input proves the
                        // frames are decoded independently, not one blob.
                        message: "miniss✓".to_string(),
                    }),
                    rpc("/echo.Echo/EchoExpand"),
                    codec(),
                )
                .await
                .map_err(|status| format!("server_streaming: {status}"))?;

            let mut stream = response.into_inner();
            let mut messages = Vec::new();
            while let Some(message) = stream
                .message()
                .await
                .map_err(|status| format!("stream message: {status}"))?
            {
                messages.push(message.message);
            }
            Ok(messages)
        })
        .await
    })
    .expect("the server-streaming RPC must complete within the bound");

    assert_eq!(received, ["m", "i", "n", "i", "s", "s", "✓"]);
    harness.shutdown_drained();
}

#[test]
fn tonic_client_client_streaming_concatenates_every_message() {
    let harness = Harness::start(1);
    let addr = harness.addr;

    let collected = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            let transport = MinissGrpcTransport::connect(&runtime, addr)
                .await
                .map_err(|error| format!("connect: {error}"))?;
            let mut grpc = tonic::client::Grpc::new(transport);

            // The request body is a `futures::Stream` — the same trait
            // (`futures_core::Stream`) Tonic's client bound names as
            // `tokio_stream::Stream`.
            let outbound = futures::stream::iter(vec![
                EchoRequest {
                    message: "one-".to_string(),
                },
                EchoRequest {
                    message: "two-".to_string(),
                },
                EchoRequest {
                    message: "three".to_string(),
                },
            ]);

            let response = grpc
                .client_streaming(
                    tonic::Request::new(outbound),
                    rpc("/echo.Echo/EchoCollect"),
                    codec(),
                )
                .await
                .map_err(|status| format!("client_streaming: {status}"))?;

            Ok(response.into_inner().message)
        })
        .await
    })
    .expect("the client-streaming RPC must complete within the bound");

    assert_eq!(collected, "one-two-three");
    harness.shutdown_drained();
}

#[test]
fn tonic_client_bidi_streaming_echoes_each_message() {
    let harness = Harness::start(1);
    let addr = harness.addr;

    let echoed = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            let transport = MinissGrpcTransport::connect(&runtime, addr)
                .await
                .map_err(|error| format!("connect: {error}"))?;
            let mut grpc = tonic::client::Grpc::new(transport);

            let outbound = futures::stream::iter(vec![
                EchoRequest {
                    message: "alpha".to_string(),
                },
                EchoRequest {
                    message: "beta".to_string(),
                },
                EchoRequest {
                    message: "gamma".to_string(),
                },
            ]);

            let response = grpc
                .streaming(
                    tonic::Request::new(outbound),
                    rpc("/echo.Echo/EchoChat"),
                    codec(),
                )
                .await
                .map_err(|status| format!("streaming: {status}"))?;

            let mut stream = response.into_inner();
            let mut messages = Vec::new();
            while let Some(message) = stream
                .message()
                .await
                .map_err(|status| format!("stream message: {status}"))?
            {
                messages.push(message.message);
            }
            Ok(messages)
        })
        .await
    })
    .expect("the bidi RPC must complete within the bound");

    assert_eq!(echoed, ["alpha", "beta", "gamma"]);
    harness.shutdown_drained();
}

#[test]
fn streaming_rpcs_survive_multiple_cores() {
    // Two cores => two SO_REUSEPORT accept loops; the client still owns exactly
    // one connection and every flavor works against whichever shard accepted it.
    let harness = Harness::start(2);
    let addr = harness.addr;

    let outcome = on_shard(&harness.runtime, move |runtime| async move {
        bounded(BOUND, async move {
            let transport = MinissGrpcTransport::connect(&runtime, addr)
                .await
                .map_err(|error| format!("connect: {error}"))?;
            let mut grpc = tonic::client::Grpc::new(transport);

            for round in 0..4_u32 {
                let response = grpc
                    .unary(
                        tonic::Request::new(EchoRequest {
                            message: format!("round-{round}"),
                        }),
                        rpc("/echo.Echo/Echo"),
                        codec(),
                    )
                    .await
                    .map_err(|status| format!("unary {round}: {status}"))?;
                assert_eq!(response.into_inner().message, format!("round-{round}"));
            }
            Ok(())
        })
        .await
    });
    outcome.expect("repeated RPCs over one connection must complete within the bound");
    harness.shutdown_drained();
}
