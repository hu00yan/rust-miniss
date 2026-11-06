//! tcp_perf_tokio_uring — high-performance raw TCP echo server for tokio-uring (io_uring).
//!
//! Aligned with PhotonLibOS `net-perf` methodology:
//! Pure event-loop roundtrip latency and throughput benchmark without HTTP framing.

#[cfg(all(target_os = "linux", feature = "linux-bench"))]
mod linux_impl {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::io;
    use std::net::SocketAddr;
    use std::thread::available_parallelism;
    use tokio_uring::buf::BoundedBuf;
    use tokio_uring::net::{TcpListener, TcpStream};

    async fn handle_client(stream: TcpStream, buf_size: usize) {
        let _ = stream.set_nodelay(true);
        let mut buf = vec![0u8; buf_size];
        loop {
            let (res, returned_buf) = stream.read(buf).await;
            match res {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let (wres, slice) = stream.write_all(returned_buf.slice(..n)).await;
                    buf = slice.into_inner();
                    if wres.is_err() {
                        break;
                    }
                }
            }
        }
    }

    fn bind_reuse_port(addr: SocketAddr) -> io::Result<std::net::TcpListener> {
        let domain = if addr.is_ipv4() { Domain::IPV4 } else { Domain::IPV6 };
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        socket.set_reuse_address(true)?;
        socket.set_reuse_port(true)?;
        let buf_bytes: usize = 256 * 1024;
        let _ = socket.set_send_buffer_size(buf_bytes);
        let _ = socket.set_recv_buffer_size(buf_bytes);
        socket.set_nonblocking(true)?;
        socket.bind(&addr.into())?;
        socket.listen(1024)?;
        Ok(socket.into())
    }

    pub fn run() -> io::Result<()> {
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

        let handles: Vec<_> = (0..cores)
            .map(|core_id| {
                std::thread::spawn(move || -> io::Result<()> {
                    tokio_uring::start(async move {
                        let std_listener = bind_reuse_port(addr)?;
                        let listener = TcpListener::from_std(std_listener);
                        if core_id == 0 {
                            println!("tokio-uring tcp_perf listening on {addr} with {cores} workers (buf_size={buf_size})");
                        }
                        loop {
                            match listener.accept().await {
                                Ok((stream, _)) => {
                                    tokio_uring::spawn(async move {
                                        handle_client(stream, buf_size).await;
                                    });
                                }
                                Err(e) => {
                                    eprintln!("tokio-uring accept error: {e}");
                                    break;
                                }
                            }
                        }
                        Ok::<(), io::Error>(())
                    })
                })
            })
            .collect();

        for h in handles {
            let _ = h.join();
        }
        Ok(())
    }
}

fn main() -> std::io::Result<()> {
    #[cfg(all(target_os = "linux", feature = "linux-bench"))]
    {
        linux_impl::run()
    }
    #[cfg(not(all(target_os = "linux", feature = "linux-bench")))]
    {
        eprintln!("tcp_perf_tokio_uring is only supported on Linux with --features linux-bench");
        std::process::exit(1);
    }
}
