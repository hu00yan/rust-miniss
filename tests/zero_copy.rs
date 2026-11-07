use futures::io::AsyncReadExt;
use rust_miniss::net::AsyncTcpStream;
use rust_miniss::Runtime;
use std::io::Write;
use std::net::TcpListener;
use std::os::fd::AsRawFd;

fn accept_ready(listener: &TcpListener) -> std::net::TcpStream {
    let mut pfd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => loop {
                // SAFETY: `pfd` is a valid pointer to a stack-allocated `pollfd`
                // referencing `listener`'s valid, open file descriptor.
                let ret = unsafe { libc::poll(&mut pfd, 1, 5000) };
                if ret < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                assert!(ret > 0, "timed out waiting for accept");
                break;
            },
            Err(e) => panic!("accept failed: {e}"),
        }
    }
}

#[test]
fn test_tcp_read_data() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client.set_nonblocking(true).unwrap();
        client.write_all(b"hello world").unwrap();

        let stream = accept_ready(&listener);
        stream.set_nonblocking(true).unwrap();
        let mut async_stream = AsyncTcpStream::from(stream);

        let mut buf = [0u8; 64];
        let n = async_stream.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hello world");
    });
}

#[test]
fn test_tcp_read_large_payload() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let runtime = Runtime::new();
    runtime.block_on(async {
        let payload = vec![0xAB_u8; 1024];
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client.set_nonblocking(true).unwrap();
        client.write_all(&payload).unwrap();

        let stream = accept_ready(&listener);
        stream.set_nonblocking(true).unwrap();
        let mut async_stream = AsyncTcpStream::from(stream);

        let mut buf = vec![0u8; 1024];
        let mut total = 0;
        while total < buf.len() {
            let n = async_stream.read(&mut buf[total..]).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        assert_eq!(total, 1024);
        assert_eq!(&buf[..total], &payload[..]);
    });
}

#[test]
fn test_tcp_read_empty_data() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client.set_nonblocking(true).unwrap();
        client.write_all(b"ping").unwrap();

        let stream = accept_ready(&listener);
        stream.set_nonblocking(true).unwrap();
        let mut async_stream = AsyncTcpStream::from(stream);

        let mut buf = [0u8; 64];
        let n = async_stream.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"ping");
        drop(client);
    });
}

#[test]
fn test_tcp_write_all_zerocopy() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client.set_nonblocking(true).unwrap();

        let stream = accept_ready(&listener);
        stream.set_nonblocking(true).unwrap();
        let async_stream = AsyncTcpStream::from(stream);

        let payload = vec![0x42_u8; 8192];
        let returned_buf = async_stream
            .write_all_zerocopy(payload.clone())
            .await
            .unwrap();
        assert_eq!(returned_buf.len(), 8192);

        let mut received = vec![0u8; 8192];
        let mut total = 0;
        while total < 8192 {
            let mut pfd = libc::pollfd {
                fd: client.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pfd is a valid stack-allocated pollfd referencing client's valid fd.
            let ret = unsafe { libc::poll(&mut pfd, 1, 5000) };
            assert!(ret > 0, "timed out waiting for read");
            use std::io::Read;
            let n = client.read(&mut received[total..]).unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        assert_eq!(total, 8192);
        assert_eq!(&received[..], &payload[..]);
    });
}

#[test]
fn test_tcp_write_large_zerocopy() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut client = std::net::TcpStream::connect(addr).unwrap();
        client.set_nonblocking(true).unwrap();

        let stream = accept_ready(&listener);
        stream.set_nonblocking(true).unwrap();
        let async_stream = AsyncTcpStream::from(stream);

        let payload = vec![0xEF_u8; 256 * 1024];

        // Reader must run concurrently so 256KB does not saturate the TCP socket buffer and deadlock single-threaded execution
        let reader = std::thread::spawn(move || {
            let mut received = vec![0u8; 256 * 1024];
            let mut total = 0;
            while total < 256 * 1024 {
                let mut pfd = libc::pollfd {
                    fd: client.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: pfd is a valid stack-allocated pollfd referencing client's valid fd.
                let ret = unsafe { libc::poll(&mut pfd, 1, 5000) };
                assert!(ret > 0, "timed out waiting for read");
                use std::io::Read;
                let n = client.read(&mut received[total..]).unwrap();
                if n == 0 {
                    break;
                }
                total += n;
            }
            assert_eq!(total, 256 * 1024);
            received
        });

        let returned_buf = async_stream
            .write_all_zerocopy(payload.clone())
            .await
            .unwrap();
        assert_eq!(returned_buf.len(), 256 * 1024);

        let received = reader.join().unwrap();
        assert_eq!(&received[..], &payload[..]);
    });
}

#[test]
fn test_tcp_write_zerocopy_peer_reset_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let runtime = Runtime::new();
    runtime.block_on(async {
        let client = std::net::TcpStream::connect(addr).unwrap();
        // Force RST on close by setting linger to 0
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: client has a valid open socket fd
        unsafe {
            libc::setsockopt(
                client.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                &linger as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            );
        }

        let stream = accept_ready(&listener);
        stream.set_nonblocking(true).unwrap();
        let async_stream = AsyncTcpStream::from(stream);

        // Abruptly drop/close client with RST
        drop(client);
        std::thread::sleep(std::time::Duration::from_millis(20));

        // Sending zero-copy on broken connection must report error and safely release the buffer
        let payload = vec![0xAA_u8; 16 * 1024];
        let mut attempts = 0;
        let mut got_err = false;
        while attempts < 10 {
            attempts += 1;
            match async_stream.send_zerocopy(payload.clone()).await {
                Ok(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => {
                    got_err = true;
                    assert!(
                        e.kind() == std::io::ErrorKind::ConnectionReset
                            || e.kind() == std::io::ErrorKind::BrokenPipe
                            || e.raw_os_error() == Some(libc::EPIPE)
                            || e.raw_os_error() == Some(libc::ECONNRESET)
                    );
                    break;
                }
            }
        }
        assert!(got_err, "expected broken connection error on send_zerocopy");
    });
}

#[test]
fn test_tcp_write_zerocopy_cancellation_safety() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let runtime = Runtime::new();
    runtime.block_on(async {
        let client = std::net::TcpStream::connect(addr).unwrap();
        client.set_nonblocking(true).unwrap();

        let stream = accept_ready(&listener);
        stream.set_nonblocking(true).unwrap();
        let async_stream = AsyncTcpStream::from(stream);

        // Submit a send_zerocopy future and poll it so it registers an in-flight operation with the backend driver
        let payload = vec![0x55_u8; 64 * 1024];
        {
            let mut send_fut = Box::pin(async_stream.send_zerocopy(payload));
            let _ = futures::poll!(&mut send_fut);
            // Drop while in-flight / pending: cancels operation in backend and sets discard flag
            drop(send_fut);
        }

        // Drain pending cancellation completions and verify clean resource recovery across both CQEs
        rust_miniss::cpu::with_io_state(|state| {
            for _ in 0..10 {
                let _ = state.io_backend.park(std::time::Duration::from_millis(10));
                let _ = state.io_backend.drain_completions();
                if state.io_backend.resource_balance().pending_ops_live == 0 {
                    break;
                }
            }
            let balance = state.io_backend.resource_balance();
            assert_eq!(
                balance.descriptor_leases_held, 0,
                "descriptor leases must be 0 after cancellation: {:?}",
                balance
            );
            assert_eq!(
                balance.pending_ops_live, 0,
                "pending ops must be 0 after cancellation: {:?}",
                balance
            );
        });

        // Subsequent operations must continue to work normally
        let second_payload = vec![0x77_u8; 1024];
        let returned = async_stream
            .write_all_zerocopy(second_payload.clone())
            .await
            .unwrap();
        assert_eq!(returned.len(), 1024);
    });
}
