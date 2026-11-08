//! quic_perf_server — QUIC echo server for runtime comparison benchmark.
//!
//! Supports:
//! - `--runtime miniss` (uses MinissQuicRuntime on thread-per-core MultiCoreRuntime)
//! - `--runtime quinn-tokio` (uses quinn::TokioRuntime on Tokio multi-thread runtime)
//!
//! Features:
//! - TLS 1.3 self-signed certificates (generated on fly via rcgen or loaded)
//! - Symmetric socket options: SO_REUSEADDR, SO_REUSEPORT, 4MB socket buffers
//! - Pure bidirectional stream echo in hot path: zero extra allocation per chunk

use quinn::crypto::rustls::QuicServerConfig;
use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::thread::available_parallelism;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuntimeChoice {
    Miniss,
    QuinnTokio,
}

fn parse_args() -> (SocketAddr, usize, usize, RuntimeChoice) {
    let mut ip = "0.0.0.0".to_string();
    let mut port = 9528u16;
    let mut cores = available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mut buf_size = 65536usize;
    let mut choice = RuntimeChoice::Miniss;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runtime" | "-r" => {
                if let Some(v) = args.next() {
                    match v.to_lowercase().as_str() {
                        "miniss" => choice = RuntimeChoice::Miniss,
                        "quinn-tokio" | "tokio" => choice = RuntimeChoice::QuinnTokio,
                        other => eprintln!("Unknown runtime {other}, using miniss"),
                    }
                }
            }
            "--port" | "-port" | "-p" => {
                if let Some(v) = args.next() {
                    port = v.parse().unwrap_or(port);
                }
            }
            "--ip" | "-ip" => {
                if let Some(v) = args.next() {
                    ip = v;
                }
            }
            "--cores" | "-cores" | "-c" => {
                if let Some(v) = args.next() {
                    cores = v.parse().unwrap_or(cores);
                }
            }
            "--buf-size" | "-buf_size" | "-b" => {
                if let Some(v) = args.next() {
                    buf_size = v.parse().unwrap_or(buf_size);
                }
            }
            _ => {}
        }
    }

    let addr_str = format!("{ip}:{port}");
    let addr: SocketAddr = addr_str.parse().expect("valid socket address");
    (addr, cores.max(1), buf_size.max(64), choice)
}

fn make_certs() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let cert = generate_simple_self_signed(vec!["localhost".into()]).expect("rcgen cert");
    (
        cert.cert.into(),
        PrivateKeyDer::Pkcs8(cert.key_pair.serialize_der().into()),
    )
}

fn server_config(
    cert: &CertificateDer<'static>,
    key: &PrivateKeyDer<'static>,
) -> quinn::ServerConfig {
    let mut crypto = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .expect("TLS 1.3")
    .with_no_client_auth()
    .with_single_cert(vec![cert.clone()], key.clone_key())
    .expect("server cert");
    crypto.alpn_protocols = vec![b"perf/1".to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(crypto).expect("quic server crypto"),
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().expect("idle")));
    config.transport = Arc::new(transport);
    config
}

fn bind_quic_socket(addr: SocketAddr) -> io::Result<std::net::UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    sock.set_reuse_port(true)?;
    let buf_bytes: usize = 4 * 1024 * 1024;
    let _ = sock.set_send_buffer_size(buf_bytes);
    let _ = sock.set_recv_buffer_size(buf_bytes);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    Ok(sock.into())
}

fn run_miniss(
    addr: SocketAddr,
    cores: usize,
    buf_size: usize,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> io::Result<()> {
    let runtime = rust_miniss::multicore::MultiCoreRuntime::new(Some(cores))
        .map_err(|e| io::Error::other(format!("failed to create runtime: {e}")))?;

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();

    for core_id in 0..cores {
        let worker_runtime = runtime.clone();
        let ready_tx = ready_tx.clone();
        let cert = cert.clone();
        let key = key.clone_key();

        runtime
            .start_on(core_id, move || async move {
                let udp_sock = match bind_quic_socket(addr) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("core {core_id} bind failed: {e}")));
                        return;
                    }
                };

                let quic_rt = Arc::new(rust_miniss::quic::MinissQuicRuntime::new(
                    worker_runtime.clone(),
                ));
                let endpoint = match quinn::Endpoint::new(
                    quinn::EndpointConfig::default(),
                    Some(server_config(&cert, &key)),
                    udp_sock,
                    quic_rt,
                ) {
                    Ok(ep) => {
                        let _ = ready_tx.send(Ok(core_id));
                        ep
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("core {core_id} endpoint failed: {e}")));
                        return;
                    }
                };

                let _ep = endpoint.clone();
                while let Some(incoming) = endpoint.accept().await {
                    let worker_rt = worker_runtime.clone();
                    worker_runtime
                        .spawn_local(async move {
                            if let Ok(connection) = incoming.await {
                                while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                                    worker_rt
                                        .spawn_local(async move {
                                            let mut buf = vec![0u8; buf_size];
                                            while let Ok(Some(n)) = recv.read(&mut buf).await {
                                                if send.write_all(&buf[..n]).await.is_err() {
                                                    break;
                                                }
                                            }
                                            let _ = send.finish();
                                        })
                                        .ok();
                                }
                            }
                        })
                        .ok();
                }
            })
            .map_err(|e| io::Error::other(format!("spawn worker: {e}")))?;
    }
    drop(ready_tx);

    for _ in 0..cores {
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                let _ = runtime.shutdown();
                return Err(io::Error::new(io::ErrorKind::AddrInUse, err));
            }
            Err(e) => {
                let _ = runtime.shutdown();
                return Err(io::Error::new(io::ErrorKind::TimedOut, e.to_string()));
            }
        }
    }

    println!("miniss quic_perf server listening on {addr} with {cores} worker cores (buf_size={buf_size})");
    runtime.block_on(futures::future::pending::<()>());
    let _ = runtime.shutdown();
    Ok(())
}

fn run_quinn_tokio(
    addr: SocketAddr,
    cores: usize,
    buf_size: usize,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> io::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cores)
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let mut handles = Vec::with_capacity(cores);
        for _core_id in 0..cores {
            let udp_sock = bind_quic_socket(addr)?;
            let endpoint = quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(server_config(&cert, &key)),
                udp_sock,
                Arc::new(quinn::TokioRuntime),
            )?;

            let h = tokio::spawn(async move {
                let _ep = endpoint.clone();
                while let Some(incoming) = endpoint.accept().await {
                    tokio::spawn(async move {
                        if let Ok(connection) = incoming.await {
                            while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                                tokio::spawn(async move {
                                    let mut buf = vec![0u8; buf_size];
                                    while let Ok(Some(n)) = recv.read(&mut buf).await {
                                        if send.write_all(&buf[..n]).await.is_err() {
                                            break;
                                        }
                                    }
                                    let _ = send.finish();
                                });
                            }
                        }
                    });
                }
            });
            handles.push(h);
        }

        println!("quinn-tokio quic_perf server listening on {addr} with {cores} workers (buf_size={buf_size})");
        for h in handles {
            let _ = h.await;
        }
        Ok(())
    })
}

fn main() -> io::Result<()> {
    let (addr, cores, buf_size, choice) = parse_args();
    let (cert, key) = make_certs();

    match choice {
        RuntimeChoice::Miniss => run_miniss(addr, cores, buf_size, cert, key),
        RuntimeChoice::QuinnTokio => run_quinn_tokio(addr, cores, buf_size, cert, key),
    }
}
