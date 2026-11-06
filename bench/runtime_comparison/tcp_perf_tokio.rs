//! tcp_perf_tokio — high-performance raw TCP echo server for Tokio.
//!
//! Aligned with PhotonLibOS `net-perf` methodology:
//! Pure event-loop roundtrip latency and throughput benchmark without HTTP framing.

use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::SocketAddr;
use std::thread::available_parallelism;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn handle_client(mut stream: TcpStream, buf_size: usize) {
    let _ = stream.set_nodelay(true);
    let mut buf = vec![0u8; buf_size];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    }
}

fn parse_args() -> (SocketAddr, usize, usize) {
    let mut ip = "0.0.0.0".to_string();
    let mut port = 9527u16;
    let mut cores = available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mut buf_size = 65536usize;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" | "-a" => {
                if let Some(v) = args.next() {
                    if let Ok(addr) = v.parse::<SocketAddr>() {
                        ip = addr.ip().to_string();
                        port = addr.port();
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
    (addr, cores.max(1), buf_size.max(64))
}

fn bind_reuse_port(addr: SocketAddr) -> io::Result<std::net::TcpListener> {
    let domain = if addr.is_ipv4() { Domain::IPV4 } else { Domain::IPV6 };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    let buf_bytes: usize = 256 * 1024;
    let _ = socket.set_send_buffer_size(buf_bytes);
    let _ = socket.set_recv_buffer_size(buf_bytes);
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
}

fn main() -> io::Result<()> {
    let (addr, cores, buf_size) = parse_args();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cores)
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let mut handles = Vec::with_capacity(cores);
        for core_id in 0..cores {
            let std_listener = bind_reuse_port(addr)?;
            let listener = TcpListener::from_std(std_listener)?;
            let h = tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            tokio::spawn(async move {
                                handle_client(stream, buf_size).await;
                            });
                        }
                        Err(e) => {
                            eprintln!("tokio accept error on worker {core_id}: {e}");
                            break;
                        }
                    }
                }
            });
            handles.push(h);
        }

        println!("tokio tcp_perf listening on {addr} with {cores} worker threads (buf_size={buf_size})");
        for h in handles {
            let _ = h.await;
        }
        Ok(())
    })
}
