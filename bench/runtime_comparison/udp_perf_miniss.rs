//! udp_perf_miniss — high-throughput UDP echo server for miniss.
//!
//! Architecture audit:
//! - Thread-per-core runtime.
//! - One `bind_reuse_port` UDP socket per worker core, so the kernel
//!   SO_REUSEPORT hash spreads flows across shards; there is no shared socket
//!   and no cross-core dispatch.
//! - recv_from_rent / send_to_rent in a tight loop; the rent operations return
//!   the same pooled buffer, so steady state allocates no payload buffers.

use rust_miniss::multicore::MultiCoreRuntime;
use rust_miniss::net::AsyncUdpSocket;
use rust_miniss::Buffer;
use std::io;
use std::net::SocketAddr;
use std::thread::available_parallelism;
use std::time::Duration;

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

fn main() -> io::Result<()> {
    let (addr, cores, buf_size) = parse_args();

    let runtime = MultiCoreRuntime::new(Some(cores))
        .map_err(|e| io::Error::other(format!("failed to create runtime: {e}")))?;

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();

    for core_id in 0..cores {
        let ready_tx = ready_tx.clone();
        runtime
            .start_on(core_id, move || async move {
                let socket = match AsyncUdpSocket::bind_reuse_port(addr) {
                    Ok(s) => {
                        let _ = ready_tx.send(Ok(core_id));
                        s
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("core {core_id} bind failed: {e}")));
                        return;
                    }
                };

                let mut buf = Buffer::with_capacity(buf_size);
                loop {
                    match socket.recv_from_rent(buf).await {
                        Ok((_n, peer, ret_buf)) => {
                            match socket.send_to_rent(ret_buf, peer).await {
                                Ok((_, returned_buf)) => {
                                    buf = returned_buf;
                                }
                                Err(_) => break,
                            }
                        }
                        Err(e) => {
                            eprintln!("core {core_id} recv_from error: {e}");
                            break;
                        }
                    }
                }
            })
            .map_err(|e| io::Error::other(format!("failed to spawn worker: {e}")))?;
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

    println!("miniss udp_perf listening on {addr} with {cores} worker cores (buf_size={buf_size})");
    runtime.block_on(futures::future::pending::<()>());
    let _ = runtime.shutdown();
    Ok(())
}
