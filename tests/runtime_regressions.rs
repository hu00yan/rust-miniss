use rust_miniss::multicore::RuntimeTerminationSnapshot;
use rust_miniss::{AsyncFile, Executor, MultiCoreRuntime, Runtime, TaskError};
use std::sync::Arc;
use std::time::Duration;

/// Keep worker cleanup ahead of assertions.  Dropping a live runtime joins
/// workers, so an assertion panic must first send the bounded force-shutdown
/// signal instead of turning the failure into an unbounded hang.
struct RuntimeGuard {
    runtime: Option<Arc<MultiCoreRuntime>>,
    timeout: Duration,
}

impl RuntimeGuard {
    fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self {
            runtime: Some(runtime),
            timeout: Duration::from_secs(1),
        }
    }

    fn runtime(&self) -> &Arc<MultiCoreRuntime> {
        self.runtime.as_ref().expect("runtime guard is active")
    }

    fn finish(mut self) {
        let runtime = self.runtime.take().expect("runtime guard is active");
        let shutdown = runtime.shutdown_with_timeout(self.timeout);
        let joined = runtime.join();
        shutdown.expect("runtime shutdown request");
        joined.expect("runtime workers joined");
    }

    fn finish_and_snapshot(mut self) -> RuntimeTerminationSnapshot {
        let runtime = self.runtime.take().expect("runtime guard is active");
        let shutdown = runtime.shutdown_with_timeout(self.timeout);
        let joined = runtime.join();
        shutdown.expect("runtime shutdown request");
        joined.expect("runtime workers joined");
        runtime
            .termination_snapshot()
            .expect("termination snapshot after join")
    }
}

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        let _ = runtime.shutdown_with_timeout(self.timeout);
        let _ = runtime.join();
    }
}

#[test]
fn join_handle_is_finished_does_not_consume_result() {
    let mut executor = Executor::new();
    let handle = executor.spawn(async { 42 });

    executor.run();

    assert!(handle.is_finished());
    let result = futures::executor::block_on(handle);
    assert_eq!(result.unwrap(), 42);
}

#[test]
fn join_handle_reports_task_panic() {
    let mut executor = Executor::new();
    let handle = executor.spawn(async {
        panic!("boom");
    });

    executor.run();

    match futures::executor::block_on(handle) {
        Err(TaskError::Panic(payload)) => {
            assert_eq!(payload.downcast_ref::<&str>(), Some(&"boom"));
        }
        other => panic!("expected TaskError::Panic, got {other:?}"),
    }
}

#[test]
fn async_file_sync_all_completes_after_write() {
    let runtime = Runtime::new();

    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let temp_path = temp_dir.path().join("sync_all.txt");
        let file = AsyncFile::create(&temp_path).expect("create async file");
        let data = b"sync me";

        assert_eq!(file.write_at(0, data).await.expect("write"), data.len());
        file.sync_all().await.expect("sync_all");

        assert_eq!(std::fs::read(&temp_path).expect("read back"), data);
    });
}

#[test]
fn async_file_sync_data_completes_after_write() {
    let runtime = Runtime::new();

    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let temp_path = temp_dir.path().join("sync_data.txt");
        let file = AsyncFile::create(&temp_path).expect("create async file");
        let data = b"fdatasync me";

        assert_eq!(file.write_at(0, data).await.expect("write"), data.len());
        file.sync_data().await.expect("sync_data");

        assert_eq!(std::fs::read(&temp_path).expect("read back"), data);
    });
}

// Token-generation slot aliasing is covered by the crate-private unit test
// `cpu::tests::cpu_io_slots_do_not_alias_different_token_generations`:
// integration tests cannot call `IoToken::from_id` without exposing a public footgun.

#[test]
#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
fn tcp_read_rent_reads_into_empty_capacity_buffer() {
    use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
    use std::net::SocketAddr;

    let runtime = Runtime::new();

    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (stream, _) = listener.accept().await.unwrap();
            let buf = Vec::with_capacity(64);
            assert_eq!(buf.len(), 0);
            assert!(buf.capacity() >= 64);

            let (n, buf) = stream.read_rent(buf).await.unwrap();
            assert_eq!(n, 5);
            assert_eq!(buf.len(), 5);
            assert_eq!(&buf[..], b"hello");
        };

        let client = async move {
            let stream = AsyncTcpStream::connect(addr).await.unwrap();
            stream
                .write_rent(Vec::from(b"hello".as_slice()))
                .await
                .unwrap();
        };

        futures::future::join(server, client).await;
    });
}

#[test]
#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
fn tcp_accept_multishot_completes_after_delayed_connect() {
    use futures::future::{select, Either};
    use futures::pin_mut;
    use rust_miniss::net::AsyncTcpListener;
    use std::net::{SocketAddr, TcpStream};
    use std::thread;

    let runtime = Runtime::new();

    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let _client = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            TcpStream::connect(addr).expect("connect");
        });

        let accept = listener.accept();
        let timeout = rust_miniss::sleep(Duration::from_secs(1));
        pin_mut!(accept);
        pin_mut!(timeout);

        match select(accept, timeout).await {
            Either::Left((Ok((stream, _addr)), _timeout)) => {
                drop(stream);
            }
            Either::Left((Err(err), _timeout)) => {
                panic!("accept failed unexpectedly: {err}");
            }
            Either::Right((_timeout, _accept)) => {
                panic!("timed out waiting for async accept completion");
            }
        }
    });
}

#[test]
#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
fn tcp_accept_multishot_rearms_for_a_bounded_burst() {
    use rust_miniss::net::AsyncTcpListener;
    use std::net::{SocketAddr, TcpStream};
    use std::thread;

    const CLIENTS: usize = 64;
    let runtime = Runtime::new();

    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();
        let clients = (0..CLIENTS)
            .map(|_| {
                thread::spawn(move || {
                    TcpStream::connect(addr).expect("connect burst client");
                })
            })
            .collect::<Vec<_>>();

        for _ in 0..CLIENTS {
            let accepted = rust_miniss::timer::timeout(Duration::from_secs(1), listener.accept())
                .await
                .expect("accept burst timed out")
                .expect("accept burst failed");
            drop(accepted.0);
        }
        for client in clients {
            client.join().expect("burst client panicked");
        }
    });
}

#[test]
#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
fn tcp_multishot_accept_shutdown_drains_pending_listener() {
    use rust_miniss::net::AsyncTcpListener;
    use std::net::{SocketAddr, TcpStream};
    use std::thread;

    const CLIENTS: usize = 64;
    let runtime = MultiCoreRuntime::new(Some(1)).expect("runtime");
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let task_runtime = runtime.clone();
    task_runtime
        .start_on(0, move || async move {
            let mut listener = AsyncTcpListener::bind(
                "127.0.0.1:0"
                    .parse::<SocketAddr>()
                    .expect("listener address"),
            )
            .expect("bind listener");
            addr_tx
                .send(listener.local_addr().expect("listener local address"))
                .expect("send listener address");
            let _ = listener.accept().await;
        })
        .expect("admit pending accept task");

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("listener did not start");
    thread::sleep(Duration::from_millis(20));
    let clients = (0..CLIENTS)
        .map(|_| {
            thread::spawn(move || {
                let _ = TcpStream::connect(addr);
            })
        })
        .collect::<Vec<_>>();

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("shutdown pending accept listener");
    runtime.join().expect("join pending accept worker");
    for client in clients {
        client.join().expect("client thread");
    }
    assert!(runtime
        .termination_snapshot()
        .expect("termination snapshot")
        .all_zero());
}

#[test]
#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
fn tcp_multishot_accept_reclaims_multiple_overflow_bursts_on_listener_drop() {
    use rust_miniss::net::AsyncTcpListener;
    use std::net::{SocketAddr, TcpStream};
    use std::thread;

    const BURSTS: usize = 3;
    const CLIENTS_PER_BURST: usize = 128;
    let runtime = MultiCoreRuntime::new(Some(1)).expect("runtime");
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let (armed_tx, armed_rx) = std::sync::mpsc::channel();
    runtime
        .start_on(0, move || async move {
            let mut listener = AsyncTcpListener::bind(
                "127.0.0.1:0"
                    .parse::<SocketAddr>()
                    .expect("listener address"),
            )
            .expect("bind listener");
            addr_tx
                .send(listener.local_addr().expect("listener local address"))
                .expect("send listener address");
            let (stream, _) = listener.accept().await.expect("arm multishot accept");
            drop(stream);
            armed_tx.send(()).expect("accept arm signal");
            rust_miniss::timer::sleep(Duration::from_millis(500)).await;
            drop(listener);
        })
        .expect("admit overflow accept task");

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("listener did not start");
    let _ = TcpStream::connect(addr).expect("arm client connection");
    armed_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("multishot accept did not arm");

    for _ in 0..BURSTS {
        let clients = (0..CLIENTS_PER_BURST)
            .map(|_| {
                thread::spawn(move || {
                    let _ = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
                })
            })
            .collect::<Vec<_>>();
        for client in clients {
            client.join().expect("overflow client thread");
        }
        thread::sleep(Duration::from_millis(20));
    }

    runtime
        .shutdown_with_timeout(Duration::from_secs(2))
        .expect("shutdown overflow listener");
    runtime.join().expect("join overflow accept worker");
    assert!(runtime
        .termination_snapshot()
        .expect("termination snapshot")
        .all_zero());
}

#[test]
#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
fn tcp_pending_read_drop_is_drained_before_late_data_arrives() {
    use futures::io::{AsyncReadExt, AsyncWriteExt};
    use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
    use std::net::SocketAddr;

    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4];
            let result =
                rust_miniss::timer::timeout(Duration::from_millis(20), stream.read(&mut buffer))
                    .await;
            assert!(result.is_err(), "read completed before the late write");
        };

        let client = async move {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            rust_miniss::sleep(Duration::from_millis(50)).await;
            stream.write_all(b"late").await.unwrap();
        };

        futures::future::join(server, client).await;
    });
}

#[test]
fn multicore_spawned_timer_future_completes() {
    let guard = RuntimeGuard::new(MultiCoreRuntime::new(Some(1)).expect("runtime"));
    let (tx, rx) = std::sync::mpsc::channel();

    guard
        .runtime()
        .start_on(0, move || async move {
            rust_miniss::sleep(Duration::from_millis(5)).await;
            tx.send(()).expect("send completion");
        })
        .expect("spawn");

    rx.recv_timeout(Duration::from_secs(1))
        .expect("timer task completed");
    guard.finish();
}

#[test]
fn multicore_block_on_drives_timer_future() {
    let guard = RuntimeGuard::new(MultiCoreRuntime::new(Some(1)).expect("runtime"));

    let result = guard.runtime().block_on(async {
        rust_miniss::sleep(Duration::from_millis(5)).await;
        7
    });

    assert_eq!(result, 7);
    guard.finish();
}

#[test]
fn multicore_spawned_async_file_future_completes() {
    let guard = RuntimeGuard::new(MultiCoreRuntime::new(Some(1)).expect("runtime"));
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let temp_path = temp_dir.path().join("multicore-io.txt");
    let task_path = temp_path.clone();
    let (tx, rx) = std::sync::mpsc::channel();

    guard
        .runtime()
        .start_on(0, move || async move {
            let file = AsyncFile::create(&task_path).expect("create");
            file.write_at(0, b"multicore io").await.expect("write");
            file.sync_all().await.expect("sync");
            tx.send(()).expect("send completion");
        })
        .expect("spawn");

    // Always shut the runtime down before asserting.  A failed receive used
    // to panic while the worker was still alive; dropping the runtime then
    // waited indefinitely on a stuck I/O task and made this regression test
    // look like an unbounded hang.
    let completion = rx.recv_timeout(Duration::from_secs(1));
    guard.finish();
    completion.expect("async file task completed");
    assert_eq!(
        std::fs::read(&temp_path).expect("read back"),
        b"multicore io"
    );
}

#[test]
fn multicore_loaded_timer_shutdown_publishes_zero_termination_snapshot() {
    const TASKS: usize = 256;
    // Use the cpuset-aware default so the same loaded-shutdown invariant runs
    // on small CI/dev containers without reducing task or cleanup assertions.
    let guard = RuntimeGuard::new(MultiCoreRuntime::new(None).expect("runtime"));
    let (tx, rx) = std::sync::mpsc::channel();

    let cores = guard.runtime().cpu_count();
    for task_number in 0..TASKS {
        let tx = tx.clone();
        guard
            .runtime()
            .start_on(task_number % cores, move || async move {
                rust_miniss::sleep(Duration::from_millis((task_number % 4 + 1) as u64)).await;
                tx.send(task_number)
                    .expect("completion receiver remains live");
            })
            .expect("timer task admitted");
    }
    drop(tx);

    let mut completed = 0;
    while rx.recv_timeout(Duration::from_secs(2)).is_ok() {
        completed += 1;
    }

    let snapshot = guard.finish_and_snapshot();
    assert_eq!(completed, TASKS, "not all loaded timer tasks completed");
    assert!(
        snapshot.all_zero(),
        "loaded shutdown left non-zero resources: {snapshot:?}"
    );
}

/// The `AsyncRead` async path used to submit `Op::Read`, which made the backend
/// own a `Buffer`, read a copy into it, and then copy a second time into the
/// caller's buffer on completion. It now arms readiness and re-enters
/// `poll_read`, so a read that had to wait costs the same one copy as one that
/// found data immediately.
///
/// This pins the contract that change depends on: a read that arrives *after*
/// the poll went `Pending` must come back complete, and readiness must re-arm
/// correctly across several such waits. The client deliberately sleeps so the
/// server's read cannot take the `WouldBlock` fast path — without the delay the
/// test would pass against the old code too.
#[test]
fn async_read_that_waits_returns_the_full_payload_over_several_waits() {
    use futures::future::join;
    use futures::io::{AsyncReadExt, AsyncWriteExt};
    use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
    use std::net::SocketAddr;

    let runtime = Runtime::new();

    runtime.block_on(async {
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 64];

            // Three reads, each of which must go Pending first: the client waits
            // 50ms before every write, long enough that the server's read has
            // already armed POLLIN when the bytes arrive.
            for expected in ["first".as_bytes(), "second".as_bytes(), "third".as_bytes()] {
                let n = stream.read(&mut buf).await.unwrap();
                assert_eq!(n, expected.len());
                assert_eq!(&buf[..n], expected);
            }
        };

        let client = async {
            let mut stream = AsyncTcpStream::connect(addr).await.unwrap();
            for chunk in ["first", "second", "third"] {
                rust_miniss::sleep(Duration::from_millis(50)).await;
                stream.write_all(chunk.as_bytes()).await.unwrap();
            }
        };

        join(server, client).await;
    });
}

#[cfg(target_os = "linux")]
mod completion_connect_tests {
    use rust_miniss::cpu::{test_io_state, RuntimeContextGuard};
    use rust_miniss::io::{CompletionKind, IoError, IoProvider, IoToken, Op};
    use rust_miniss::net::{socket_addr_len, socket_addr_to_storage, AsyncTcpStream};
    use rust_miniss::timer::TimerWheel;
    use std::cell::Cell;
    use std::future::Future;
    use std::net::TcpListener;
    use std::rc::Rc;
    use std::task::{Context, Poll};

    type SyscallResultCell = Rc<Cell<Option<(i32, Option<i32>)>>>;

    struct ConnectBackend {
        submissions: Rc<Cell<usize>>,
        syscall_result: SyscallResultCell,
        socket_state_before_submit: Rc<Cell<Option<u8>>>,
    }

    impl IoProvider for ConnectBackend {
        type Completion = (IoToken, Result<CompletionKind, IoError>);

        fn submit(&self, op: Op) -> Result<IoToken, IoError> {
            let Op::Connect { fd, addr } = op else {
                return Err(IoError::Other("connect expected".into()));
            };
            let mut tcp_info = [0_u8; 256];
            let mut tcp_info_len = tcp_info.len() as libc::socklen_t;
            // SAFETY: `fd` is the live socket under test, `tcp_info`
            // is a writable 256-byte buffer, and the length word
            // matches it for the getsockopt call.
            let info_result = unsafe {
                libc::getsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    libc::TCP_INFO,
                    tcp_info.as_mut_ptr().cast(),
                    &mut tcp_info_len,
                )
            };
            if info_result < 0 {
                return Err(IoError::Io(std::io::Error::last_os_error()));
            }
            self.socket_state_before_submit.set(Some(tcp_info[0]));
            let storage = socket_addr_to_storage(&addr);
            // SAFETY: `storage` is a fully initialized sockaddr_storage
            // for `addr` living across the connect call, and the length
            // matches the address family.
            let result = unsafe {
                libc::connect(
                    fd,
                    &storage as *const libc::sockaddr_storage as *const libc::sockaddr,
                    socket_addr_len(&addr),
                )
            };
            let error =
                (result < 0).then(|| std::io::Error::last_os_error().raw_os_error().unwrap_or(-1));
            self.submissions.set(self.submissions.get() + 1);
            self.syscall_result.set(Some((result, error)));
            Ok(IoToken::new())
        }

        fn uses_completion_io(&self) -> bool {
            true
        }

        fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
            Poll::Pending
        }

        fn cancel(&self, _token: IoToken) -> bool {
            true
        }
    }

    #[test]
    fn completion_backend_initiates_connect_exactly_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let submissions = Rc::new(Cell::new(0));
        let syscall_result = Rc::new(Cell::new(None));
        let socket_state_before_submit = Rc::new(Cell::new(None));
        let io_state = test_io_state(ConnectBackend {
            submissions: submissions.clone(),
            syscall_result: syscall_result.clone(),
            socket_state_before_submit: socket_state_before_submit.clone(),
        });
        let mut timers = TimerWheel::default();
        // SAFETY: the test keeps the state and timer on this owner thread
        // until the guard is dropped.
        let _guard = unsafe { RuntimeContextGuard::enter(&io_state, &mut timers, Some(0), None) };
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        let mut connect = Box::pin(AsyncTcpStream::connect(addr));
        assert!(matches!(connect.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(submissions.get(), 1);
        assert_eq!(
            socket_state_before_submit.get(),
            Some(7),
            "libc::connect must not have started the connection before backend submission"
        );
        let (result, error) = syscall_result.get().expect("backend connect syscall");
        assert!(
            result == 0 || error == Some(libc::EINPROGRESS),
            "the backend must initiate a fresh connection, not retry an in-flight one: result={result}, error={error:?}"
        );
    }
}

#[cfg(target_os = "macos")]
mod macos_sigpipe_tests {
    use rust_miniss::net::AsyncTcpStream;
    use std::net::TcpStream;
    use std::os::fd::{AsRawFd, FromRawFd};

    #[test]
    fn created_tcp_streams_disable_sigpipe() {
        // SAFETY: the successful socket call transfers ownership of this fd
        // into the TcpStream immediately below.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        // SAFETY: fd is valid and owned exclusively by this stream.
        let client = unsafe { TcpStream::from_raw_fd(fd) };
        let stream = AsyncTcpStream::new(client).unwrap();
        let mut enabled: libc::c_int = 0;
        let mut length = std::mem::size_of_val(&enabled) as libc::socklen_t;
        // SAFETY: stream owns its fd, enabled points to a writable c_int,
        // and length matches its size.
        let ret = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                &mut enabled as *mut _ as *mut libc::c_void,
                &mut length,
            )
        };
        assert_eq!(ret, 0);
        assert_eq!(enabled, 1);
    }
}

#[cfg(target_os = "linux")]
mod sigpipe_tests {
    use rust_miniss::net::{try_write, try_write_vectored};
    use std::io::IoSlice;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::Command;

    const CHILD_MODE: &str = "RUST_MINISS_SIGPIPE_CHILD_MODE";

    #[test]
    fn borrowed_write_syscalls_do_not_raise_sigpipe() {
        if let Some(mode) = std::env::var_os(CHILD_MODE) {
            // SAFETY: restoring the default SIGPIPE disposition in
            // this test child process before the borrowed-write probe.
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            }
            let mut fds = [-1; 2];
            assert_eq!(
                // SAFETY: `fds` is a live two-slot output array owned
                // by this test; socketpair writes both ends into it.
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
                0
            );
            // SAFETY: `fds[0]` is the fresh socketpair write end;
            // this `OwnedFd` takes its single ownership.
            let writer = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            // SAFETY: `fds[1]` is the other fresh end and is closed
            // exactly once here, never wrapped.
            assert_eq!(unsafe { libc::close(fds[1]) }, 0);
            let result = match mode.to_str().expect("ASCII test mode") {
                "scalar" => try_write(writer.as_raw_fd(), b"x"),
                "vectored" => try_write_vectored(
                    writer.as_raw_fd(),
                    &[IoSlice::new(b"x"), IoSlice::new(b"y")],
                ),
                _ => panic!("unknown child mode"),
            };
            assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPIPE));
            return;
        }

        let executable = std::env::current_exe().unwrap();
        let mut failed_modes = Vec::new();
        for mode in ["scalar", "vectored"] {
            let output = Command::new(&executable)
                .arg("borrowed_write_syscalls_do_not_raise_sigpipe")
                .env(CHILD_MODE, mode)
                .output()
                .unwrap();
            if !output.status.success() {
                failed_modes.push(mode);
            }
        }
        assert!(
            failed_modes.is_empty(),
            "isolated writes raised SIGPIPE in modes: {failed_modes:?}"
        );
    }
}

mod canceled_accept_tests {
    use rust_miniss::cpu::{test_io_state, RuntimeContextGuard};
    use rust_miniss::io::{CompletionKind, IoError, IoProvider, IoToken, Op};
    use rust_miniss::net::AsyncTcpListener;
    use rust_miniss::timer::TimerWheel;
    use std::cell::Cell;
    use std::future::Future;
    use std::rc::Rc;
    use std::task::{Context, Poll};

    struct AcceptBackend {
        submissions: Rc<Cell<usize>>,
        cancellations: Rc<Cell<usize>>,
    }

    impl IoProvider for AcceptBackend {
        type Completion = (IoToken, Result<CompletionKind, IoError>);

        fn submit(&self, op: Op) -> Result<IoToken, IoError> {
            if !matches!(op, Op::Accept { .. }) {
                return Err(IoError::Other("accept expected".into()));
            }
            self.submissions.set(self.submissions.get() + 1);
            Ok(IoToken::new())
        }

        fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
            Poll::Pending
        }

        fn cancel(&self, _token: IoToken) -> bool {
            self.cancellations.set(self.cancellations.get() + 1);
            true
        }
    }

    #[test]
    fn canceled_accept_submits_a_fresh_operation_next_time() {
        let submissions = Rc::new(Cell::new(0));
        let cancellations = Rc::new(Cell::new(0));
        let io_state = test_io_state(AcceptBackend {
            submissions: submissions.clone(),
            cancellations: cancellations.clone(),
        });
        let mut timers = TimerWheel::default();
        // SAFETY: the test keeps the state and timer on this owner thread
        // until the guard is dropped.
        let _guard = unsafe { RuntimeContextGuard::enter(&io_state, &mut timers, Some(0), None) };
        let mut listener =
            AsyncTcpListener::bind("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()).unwrap();
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        let mut first_accept = Box::pin(listener.accept());
        assert!(matches!(first_accept.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(submissions.get(), 1);
        drop(first_accept);
        assert_eq!(cancellations.get(), 1);

        let mut next_accept = Box::pin(listener.accept());
        assert!(matches!(next_accept.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(
            submissions.get(),
            2,
            "a canceled accept must not reuse its abandoned token"
        );
    }
}

mod borrowed_repoll_tests {
    use rust_miniss::cpu::{test_io_state, RuntimeContextGuard};
    use rust_miniss::io::{
        CompletionKind, DescriptorLease, IoError, IoProvider, IoToken, Op, RegisteredDescriptor,
    };
    use rust_miniss::net::borrowed::BorrowedRead;
    use rust_miniss::timer::TimerWheel;
    use std::cell::RefCell;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::rc::Rc;
    use std::task::{Context, Poll};

    #[derive(Default)]
    struct BackendState {
        pending: Vec<PendingRent>,
        cancellations: usize,
        submissions: usize,
    }

    struct PendingRent {
        token: IoToken,
        fd: i32,
        _descriptor: DescriptorLease,
    }

    struct DuplicateRentBackend(Rc<RefCell<BackendState>>);

    impl DuplicateRentBackend {
        fn admit(&self, fd: i32, descriptor: DescriptorLease) -> Result<IoToken, IoError> {
            let mut state = self.0.borrow_mut();
            if state.pending.iter().any(|pending| pending.fd == fd) {
                return Err(IoError::Io(std::io::Error::from_raw_os_error(libc::EEXIST)));
            }
            let token = IoToken::new();
            state.submissions += 1;
            state.pending.push(PendingRent {
                token,
                fd,
                _descriptor: descriptor,
            });
            Ok(token)
        }
    }

    impl IoProvider for DuplicateRentBackend {
        type Completion = (IoToken, Result<CompletionKind, IoError>);

        fn submit(&self, op: Op) -> Result<IoToken, IoError> {
            let Op::ReadRent { fd, buffer } = op else {
                return Err(IoError::Other("rent read expected".into()));
            };
            drop(buffer);
            let lease = DescriptorLease::acquire(fd).map_err(IoError::Io)?;
            self.admit(fd, lease)
        }

        fn submit_with_descriptor(
            &self,
            op: Op,
            descriptor: DescriptorLease,
        ) -> Result<IoToken, IoError> {
            let Op::ReadRent { fd, .. } = op else {
                return Err(IoError::Other("rent read expected".into()));
            };
            self.admit(fd, descriptor)
        }

        fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
            Poll::Pending
        }

        fn cancel(&self, token: IoToken) -> bool {
            let mut state = self.0.borrow_mut();
            let Some(index) = state
                .pending
                .iter()
                .position(|pending| pending.token == token)
            else {
                return false;
            };
            state.pending.swap_remove(index);
            state.cancellations += 1;
            true
        }

        fn pending_operation_count(&self) -> usize {
            self.0.borrow().pending.len()
        }

        fn retained_descriptor_count(&self) -> usize {
            self.0.borrow().pending.len()
        }
    }

    #[test]
    fn repoll_after_unrelated_wake_never_rearms_the_rent_read() {
        let state = Rc::new(RefCell::new(BackendState::default()));
        let io_state = test_io_state(DuplicateRentBackend(state.clone()));
        let mut fds = [0; 2];
        // SAFETY: `fds` contains two writable slots for `pipe` to fill.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: `fds[0]` was populated by `pipe` and transferred to OwnedFd.
        let read_end = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` was populated by `pipe` and transferred to OwnedFd.
        let _write_end = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        // SAFETY: `read_end` is a valid open file descriptor owned by this test.
        unsafe {
            let flags = libc::fcntl(read_end.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(
                read_end.as_raw_fd(),
                libc::F_SETFL,
                flags | libc::O_NONBLOCK,
            );
        }
        let descriptor = RegisteredDescriptor::acquire(read_end.as_raw_fd()).expect("lease fd");
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut timers = TimerWheel::default();
        // SAFETY: the test keeps the state and timer on this owner thread
        // until the guard is dropped.
        let _guard = unsafe { RuntimeContextGuard::enter(&io_state, &mut timers, Some(0), None) };
        let mut borrowed = BorrowedRead::new();
        let mut slot = [0_u8; 64];
        let lease = || descriptor.lease();

        let poll =
            borrowed.poll_read_slice(&io_state, read_end.as_raw_fd(), lease(), &mut cx, &mut slot);
        assert!(matches!(poll, Poll::Pending));
        assert_eq!(state.borrow().submissions, 1);
        assert_eq!(io_state.io_backend.pending_operation_count(), 1);
        assert_eq!(io_state.io_backend.retained_descriptor_count(), 1);

        let repoll =
            borrowed.poll_read_slice(&io_state, read_end.as_raw_fd(), lease(), &mut cx, &mut slot);
        assert!(
            matches!(repoll, Poll::Pending),
            "re-poll should keep waiting on the armed read, not re-arm: {repoll:?}"
        );
        assert_eq!(state.borrow().submissions, 1, "duplicate rent submission");
        assert_eq!(state.borrow().cancellations, 0);
        assert_eq!(io_state.io_backend.pending_operation_count(), 1);

        let token = state.borrow_mut().pending.remove(0).token;
        // SAFETY: token was admitted by test backend above and completed immediately here.
        unsafe {
            if let Some(waker) = io_state.insert_completed_and_take_waker(
                token,
                Ok(CompletionKind::ReadRent {
                    buffer: rust_miniss::Buffer::from_slice(b"data"),
                }),
            ) {
                drop(waker);
            }
        }
        let delivered =
            borrowed.poll_read_slice(&io_state, read_end.as_raw_fd(), lease(), &mut cx, &mut slot);
        assert!(matches!(delivered, Poll::Ready(Ok(4))), "{delivered:?}");
        assert_eq!(&slot[..4], b"data");
        assert_eq!(state.borrow().cancellations, 0);
        assert_eq!(io_state.io_backend.pending_operation_count(), 0);
        assert_eq!(io_state.io_backend.retained_descriptor_count(), 0);
    }
}

#[test]
fn multicore_worker_cross_core_spawn_does_not_deadlock() {
    let runtime = MultiCoreRuntime::new(Some(3)).expect("create 3-core runtime");
    let guard = RuntimeGuard::new(Arc::clone(&runtime));

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let rt = Arc::clone(&runtime);

    // Core 0 starts a task on Core 1, which starts a task on Core 2, which starts a task on Core 0.
    // Worker-to-worker dispatches must be non-blocking and never circular-deadlock.
    runtime
        .start_on(0, move || async move {
            let rt1 = Arc::clone(&rt);
            rt.start_on(1, move || async move {
                let rt2 = Arc::clone(&rt1);
                rt1.start_on(2, move || async move {
                    rt2.start_on(0, move || async move {
                        let _ = done_tx.send(());
                    })
                    .expect("start on 0");
                })
                .expect("start on 2");
            })
            .expect("start on 1");
        })
        .expect("start on 0");

    let received = done_rx.recv_timeout(Duration::from_millis(500));
    assert!(received.is_ok(), "circular cross-core start_on deadlocked");

    guard.finish();
}

#[test]
fn accept_fin_closed_client_payload_is_still_delivered() {
    use std::io::Write;
    use std::net::SocketAddr;

    // A client that sends a payload and then FIN-closes normally sits in
    // TCP_CLOSE_WAIT on the server side with its buffered data still
    // readable. The RST filter in `accept()` must not discard it.
    static FIN_PAYLOAD: &[u8] = b"FINCLOSE";
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            rust_miniss::AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .unwrap();
        let server_addr = listener.local_addr().unwrap();

        let spawn_result = std::thread::spawn(move || {
            let mut client = std::net::TcpStream::connect(server_addr).expect("connect fin");
            client.write_all(FIN_PAYLOAD).expect("client write");
            drop(client);
        });
        spawn_result.join().expect("fin client thread");
        std::thread::sleep(Duration::from_millis(50));

        let (server_stream, _) = listener.accept().await.expect("accept fin-closed client");
        let (n, buf) = server_stream
            .read_rent(rust_miniss::Buffer::with_capacity(32))
            .await
            .expect("read fin payload");
        assert_eq!(&buf[..n], FIN_PAYLOAD);
    });
}

#[test]
fn accept_transient_client_rst_does_not_break_listener() {
    use socket2::Socket;
    use std::io::Write;
    use std::net::SocketAddr;

    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut listener =
            rust_miniss::AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .unwrap();
        let server_addr = listener.local_addr().unwrap();

        // 1. Transient aborts: 5 clients connect, set SO_LINGER(0) and abort before accept().
        // On Darwin / Linux, embryonic sockets with RST queued are placed in the backlog.
        // The listener's accept loop must absorb the transient aborts without failing.
        for _ in 0..5 {
            let sock = std::net::TcpStream::connect(server_addr).expect("connect rst");
            let s = Socket::from(sock);
            s.set_linger(Some(Duration::ZERO)).expect("set linger");
            drop(s);
        }

        // 2. Legitimate client connects and sends payload.
        let mut client = std::net::TcpStream::connect(server_addr).expect("connect client");
        client.write_all(b"PING").expect("client write");

        let (server_stream, _) = listener.accept().await.expect("accept probe");
        let (n, buf) = server_stream
            .read_rent(rust_miniss::Buffer::with_capacity(32))
            .await
            .expect("read probe");
        assert_eq!(&buf[..n], b"PING");
    });
}

/// Regression: a read whose waiter timed out must not lose the completion that
/// arrives while the task is awaiting something else. The I/O result belongs
/// to the stream's armed read and stays queued until the next poll of that
/// read; dropping it made the following read wait forever.
#[test]
fn completion_arriving_during_another_wait_is_kept_for_the_next_read() {
    use futures::io::AsyncReadExt;
    use std::io::Write;
    use std::net::{SocketAddr, TcpListener};

    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        std::thread::sleep(Duration::from_millis(100));
        stream.write_all(b"hello").expect("write");
        std::thread::sleep(Duration::from_secs(2));
    });

    let guard = RuntimeGuard::new(MultiCoreRuntime::new(Some(1)).expect("runtime"));
    let (tx, rx) = std::sync::mpsc::channel();
    guard
        .runtime()
        .start_on(0, move || async move {
            let mut stream = rust_miniss::AsyncTcpStream::connect(addr)
                .await
                .expect("connect");
            let mut buf = [0u8; 16];
            let first = rust_miniss::timeout(Duration::from_millis(30), stream.read(&mut buf))
                .await
                .is_err();
            // The bytes arrive while the task sleeps here, not while it awaits
            // the read.
            rust_miniss::sleep(Duration::from_millis(200)).await;
            let second = rust_miniss::timeout(Duration::from_secs(2), stream.read(&mut buf)).await;
            tx.send((first, second.map(|r| r.map(|n| buf[..n].to_vec()))))
                .expect("send result");
        })
        .expect("spawn");

    let (first_timed_out, second) = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("read completed after its completion was parked");
    guard.finish();
    assert!(first_timed_out, "first read must time out");
    assert_eq!(second.expect("second read").expect("no error"), b"hello");
}

/// Regression: three concurrent reads on one shard, polled through a wrapper
/// future (`FuturesUnordered`) that only re-polls an inner future when that
/// future's waker fires. A completion that the owner poll could not consume
/// parked correctly but the wrapper's waker was dropped, so the inner future
/// was never polled again and no read ever finished.
#[test]
fn concurrent_reads_through_a_wrapper_future_all_complete() {
    use futures::io::AsyncReadExt;
    use futures::stream::{FuturesUnordered, StreamExt};
    use std::io::Write;
    use std::net::{SocketAddr, TcpListener};

    const CONNECTIONS: usize = 3;
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        let mut streams: Vec<_> = (0..CONNECTIONS)
            .map(|_| listener.accept().expect("accept").0)
            .collect();
        for stream in &mut streams {
            std::thread::sleep(Duration::from_millis(50));
            stream.write_all(b"x").expect("write");
        }
        std::thread::sleep(Duration::from_secs(2));
    });

    let guard = RuntimeGuard::new(MultiCoreRuntime::new(Some(1)).expect("runtime"));
    let (tx, rx) = std::sync::mpsc::channel();
    guard
        .runtime()
        .start_on(0, move || async move {
            let mut streams = Vec::new();
            for _ in 0..CONNECTIONS {
                streams.push(
                    rust_miniss::AsyncTcpStream::connect(addr)
                        .await
                        .expect("connect"),
                );
            }
            let mut pending: FuturesUnordered<_> = streams
                .into_iter()
                .map(|mut stream| async move {
                    let mut buf = [0u8; 4];
                    stream.read(&mut buf).await.map(|n| buf[..n].to_vec())
                })
                .collect();
            let mut completed = 0usize;
            while let Ok(Some(result)) =
                rust_miniss::timeout(Duration::from_secs(2), pending.next()).await
            {
                result.expect("read");
                completed += 1;
            }
            tx.send(completed).expect("send count");
        })
        .expect("spawn");

    let completed = rx.recv_timeout(Duration::from_secs(8)).expect("reads done");
    guard.finish();
    assert_eq!(completed, CONNECTIONS);
}

/// Regression: a per-shard spawn sequence wraps its 16-bit slot field every
/// 65,536 spawns. With one long-lived task pinned in slot 0, every later spawn
/// named an occupied slot and waited for it forever.
#[test]
fn spawn_admits_every_task_after_the_slot_field_wraps() {
    const SPAWNED: usize = 70_000;
    let guard = RuntimeGuard::new(MultiCoreRuntime::new(Some(1)).expect("runtime"));
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = completed.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let runtime = Arc::clone(guard.runtime());
    guard
        .runtime()
        .start_on(0, move || async move {
            for index in 0..SPAWNED {
                let counter = counter.clone();
                runtime
                    .spawn_local(async move {
                        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    })
                    .expect("spawn");
                if index % 64 == 0 {
                    rust_miniss::sleep(Duration::from_micros(1)).await;
                }
            }
            rust_miniss::sleep(Duration::from_millis(500)).await;
            tx.send(counter.load(std::sync::atomic::Ordering::Relaxed))
                .expect("send count");
            std::future::pending::<()>().await;
        })
        .expect("spawn");
    let count = rx.recv_timeout(Duration::from_secs(30)).expect("count");
    let _ = guard
        .runtime()
        .shutdown_with_timeout(Duration::from_millis(500));
    assert_eq!(count, SPAWNED);
}
