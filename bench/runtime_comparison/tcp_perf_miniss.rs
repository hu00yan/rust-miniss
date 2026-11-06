//! tcp_perf_miniss — high-performance raw TCP echo server for miniss.
//!
//! Aligned with PhotonLibOS `net-perf` methodology:
//! Pure event-loop roundtrip latency and throughput benchmark without HTTP framing.
//!
//! Architecture audit:
//! - Thread-per-core with shard-local state (zero locks in hot path).
//! - Uses futures::AsyncRead/AsyncWrite borrowed path — same interface as tokio/monoio
//!   server peers so hot-path work is symmetric: read(buf) → write_all(&buf[..n]).
//! - SO_REUSEPORT multi-core accept dispatching via bind_reuse_port.
//! - TCP_NODELAY set in AsyncTcpStream::from_nonblocking (always on).
//! - SO_SNDBUF/SO_RCVBUF 256 KB set in bind_tcp_listener (same as tokio/monoio peers).

use futures::io::{AsyncReadExt, AsyncWriteExt};
use rust_miniss::multicore::MultiCoreRuntime;
use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
use rust_miniss::Buffer;
use std::io;
use std::net::SocketAddr;
use std::thread::available_parallelism;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IoMode {
    Rent,
    Borrowed,
}

/// Zero-copy ownership path using miniss native read_rent/write_rent (RentLease).
/// Direct buffer handoff to io_uring SQE with zero memcpy.
async fn handle_client_rent(stream: AsyncTcpStream, buf_size: usize) {
    let mut buf = Buffer::with_capacity(buf_size);
    loop {
        match stream.read_rent(buf).await {
            Ok((0, _)) | Err(_) => break,
            Ok((n, filled_buf)) => {
                let mut data = filled_buf;
                let mut offset = 0;
                while offset < n {
                    match stream.write_rent(data).await {
                        Ok((written, returned)) => {
                            data = returned;
                            if written == 0 {
                                return;
                            }
                            offset += written;
                        }
                        Err(_) => return,
                    }
                }
                buf = data;
            }
        }
    }
}

/// Ecosystem compatibility borrowed path using futures::AsyncRead/AsyncWrite.
/// Requires copy_from_slice on completion waiting path to adapt borrowed &mut [u8].
async fn handle_client_borrowed(mut stream: AsyncTcpStream, buf_size: usize) {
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

fn parse_args() -> (SocketAddr, usize, usize, IoMode) {
    let mut ip = "0.0.0.0".to_string();
    let mut port = 9527u16;
    let mut cores = available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mut buf_size = 65536usize;
    let mut mode = IoMode::Rent;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mode" | "-m" => {
                if let Some(v) = args.next() {
                    match v.to_lowercase().as_str() {
                        "borrowed" | "copy" => mode = IoMode::Borrowed,
                        _ => mode = IoMode::Rent,
                    }
                }
            }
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
    (addr, cores.max(1), buf_size.max(64), mode)
}

fn main() -> io::Result<()> {
    let (addr, cores, buf_size, mode) = parse_args();

    let runtime = MultiCoreRuntime::new(Some(cores))
        .map_err(|e| io::Error::other(format!("failed to create runtime: {e}")))?;

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();

    for core_id in 0..cores {
        let worker_runtime = runtime.clone();
        let ready_tx = ready_tx.clone();
        runtime
            .spawn_on(core_id, async move {
                let mut listener = match AsyncTcpListener::bind_reuse_port(addr) {
                    Ok(l) => {
                        let _ = ready_tx.send(Ok(core_id));
                        l
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("core {core_id} bind failed: {e}")));
                        return;
                    }
                };

                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            let task_res = match mode {
                                IoMode::Rent => {
                                    worker_runtime.spawn_local(handle_client_rent(stream, buf_size))
                                }
                                IoMode::Borrowed => {
                                    worker_runtime.spawn_local(handle_client_borrowed(stream, buf_size))
                                }
                            };
                            if let Err(e) = task_res {
                                eprintln!("worker {core_id} spawn error: {e}");
                                break;
                            }
                        }
                        Err(e) => {
                            eprintln!("worker {core_id} accept error: {e}");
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

    println!("miniss tcp_perf listening on {addr} with {cores} worker cores (buf_size={buf_size}, mode={mode:?})");

    runtime.block_on(futures::future::pending::<()>());
    let _ = runtime.shutdown();
    Ok(())
}
