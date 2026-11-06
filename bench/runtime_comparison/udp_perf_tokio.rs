//! udp_perf_tokio — Tokio UDP echo server for benchmark comparison.
//!
//! Architecture audit: Tokio multi-thread runtime with worker_threads(cores);
//! each task uses tokio::net::UdpSocket with SO_REUSEPORT (via socket2)
//! matching miniss socket options (4MB send/recv buffers, non-blocking).
//! No shared state in hot path.

use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::SocketAddr;
use std::thread::available_parallelism;
use tokio::net::UdpSocket;

fn parse_args() -> (SocketAddr, usize, usize) {
    let mut ip = "0.0.0.0".to_string();
    let mut port = 9527u16;
    let mut cores = available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mut buf_size = 1024usize;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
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
    (addr, cores.max(1), buf_size.clamp(64, 65507))
}

fn bind_reuseport(addr: SocketAddr) -> io::Result<UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    sock.set_reuse_port(true)?;
    // Set 4MB socket buffers to match miniss AsyncUdpSocket defaults
    let buf_bytes: usize = 4 * 1024 * 1024;
    let _ = sock.set_send_buffer_size(buf_bytes);
    let _ = sock.set_recv_buffer_size(buf_bytes);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    let std_udp: std::net::UdpSocket = sock.into();
    UdpSocket::from_std(std_udp)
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
            let socket = bind_reuseport(addr)?;
            let h = tokio::spawn(async move {
                let mut buf = vec![0u8; buf_size];
                loop {
                    match socket.recv_from(&mut buf).await {
                        Ok((n, peer)) => {
                            let _ = socket.send_to(&buf[..n], peer).await;
                        }
                        Err(e) => {
                            eprintln!("core {core_id} recv_from error: {e}");
                            break;
                        }
                    }
                }
            });
            handles.push(h);
        }

        println!("tokio udp_perf listening on {addr} with {cores} workers (buf_size={buf_size})");
        for h in handles {
            let _ = h.await;
        }
        Ok(())
    })
}
