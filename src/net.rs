use crate::cpu::{try_with_io_state, with_io_state};
use crate::io::{DescriptorLease, IoToken, RegisteredDescriptor};
use crate::system;
use crate::{Buffer, RentBuffer};
use borrowed::{BorrowedRead, BorrowedWrite};
use futures::io::{AsyncRead, AsyncWrite};
use hyper::rt::{Read as HyperRead, ReadBufCursor, Write as HyperWrite};
use libc;
use smallvec::SmallVec;
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::marker::PhantomData;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::OwnedFd;
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

pub mod fault;
pub use fault::{
    fault_tcp_pair, fault_udp_pair, FaultConfig, FaultInjector, FaultSchedule, FaultStats,
    FaultTcpStream, FaultUdpSocket, SocketFault,
};

const TCP_BUFFER_SIZE: usize = 256 * 1024;

/// Whether production net wrappers are running with a simulated socket system
/// installed (see `crate::system::net`). Under simulation the descriptors are
/// placeholder tokens owned by the simulator kernel, so host socket syscalls
/// and fast paths are skipped and the installed system handles the operations.
#[inline]
fn simulated_io() -> bool {
    system::net::is_simulated()
}

/// An asynchronous TCP listener.
#[derive(Debug)]
pub struct AsyncTcpListener {
    /// Registered descriptor lease: the listener's fd is kept alive across
    /// in-flight accept operations by the lease chain, and accept ops are
    /// submitted against it — no per-operation `dup` on either backend.
    descriptor: RegisteredDescriptor,
    accept_token: Option<IoToken>,
}

impl AsyncTcpListener {
    /// Binds to the specified address to listen for incoming connections.
    pub fn bind<A: Into<SocketAddr>>(addr: A) -> io::Result<Self> {
        let addr = addr.into();
        if let Some(socket_system) = system::net::active() {
            let fd = socket_system.bind_listener(
                addr,
                crate::io::ACCEPT_BACKLOG_CAPACITY as i32,
                false,
            )?;
            return Ok(Self {
                descriptor: RegisteredDescriptor::from_owned(fd),
                accept_token: None,
            });
        }
        let listener = bind_tcp_listener(addr, false)?;
        Ok(Self {
            descriptor: RegisteredDescriptor::from_owned(OwnedFd::from(listener)),
            accept_token: None,
        })
    }

    /// Accepts a new incoming connection from this listener.
    /// Bind with SO_REUSEPORT so one listener can be created per worker core.
    pub fn bind_reuse_port<A: Into<SocketAddr>>(addr: A) -> io::Result<Self> {
        let addr = addr.into();
        if let Some(socket_system) = system::net::active() {
            let fd = socket_system.bind_listener(
                addr,
                crate::io::ACCEPT_BACKLOG_CAPACITY as i32,
                true,
            )?;
            return Ok(Self {
                descriptor: RegisteredDescriptor::from_owned(fd),
                accept_token: None,
            });
        }
        let listener = bind_tcp_listener(addr, true)?;
        Ok(Self {
            descriptor: RegisteredDescriptor::from_owned(OwnedFd::from(listener)),
            accept_token: None,
        })
    }

    /// Adopts an already-bound listening socket built by the caller (for
    /// example one inherited from a supervisor, or created with socket options
    /// this crate does not expose).
    ///
    /// Unlike [`Self::bind`], no `bind(2)`/`listen(2)` is issued: the socket is
    /// taken over as-is (its backlog, `SO_REUSEPORT` flag and buffer sizes stay
    /// whatever the caller configured) and only switched to non-blocking mode,
    /// which the readiness path requires. A descriptor that is not listening is
    /// not rejected here; it fails at accept time with the error the OS reports
    /// for it (e.g. `EINVAL`).
    ///
    /// Semantics mapping:
    ///
    /// | source semantics | miniss semantics | blocking/wait difference | pinning test |
    /// |---|---|---|---|
    /// | `tokio::net::TcpListener::from_std` | adopts the descriptor in place, sets `O_NONBLOCK`, issues no bind/listen | never blocks; a socket that is not listening surfaces as the accept error the OS reports | `tcp_listener_from_std_adopts_a_bound_socket` |
    pub fn from_std(listener: std::net::TcpListener) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        Ok(Self {
            descriptor: RegisteredDescriptor::from_owned(OwnedFd::from(listener)),
            accept_token: None,
        })
    }

    /// Asynchronously bind and listen: socket creation, `bind(2)` and
    /// `listen(2)` run as one backend operation
    /// (`Op::SocketBindListener`) on the calling shard instead of
    /// blocking this thread. The descriptor is born inside the
    /// completion value and wrapped directly (mirrors `AsyncFile::open_at`).
    ///
    /// Semantics mapping:
    ///
    /// | source semantics | miniss semantics | blocking/wait difference | pinning test |
    /// |---|---|---|---|
    /// | `TcpListener::bind` (sync) | `bind_async` (async) | never blocks the shard thread; the whole construct is a completion | `native_tcp_listener_bind_async_serves_echo` |
    ///
    /// Architecture audit: one fd-less op on the existing shard backend;
    /// sockopt configuration mirrors `bind_tcp_listener` (same order,
    /// same buffer sizes, `SO_REUSEPORT` only when requested); no
    /// shared state, locks, atomics, runtime creation, blocking calls
    /// on the shard thread, or cross-core traffic.
    pub async fn bind_async<A: Into<SocketAddr>>(addr: A) -> io::Result<Self> {
        Self::run_bind_async(addr.into(), false).await
    }

    /// Like [`Self::bind_async`] with `SO_REUSEPORT`, so one listener
    /// can be created per worker core.
    pub async fn bind_reuse_port_async<A: Into<SocketAddr>>(addr: A) -> io::Result<Self> {
        Self::run_bind_async(addr.into(), true).await
    }

    async fn run_bind_async(addr: SocketAddr, reuse_port: bool) -> io::Result<Self> {
        let op = crate::io::Op::SocketBindListener {
            addr,
            backlog: crate::io::ACCEPT_BACKLOG_CAPACITY as i32,
            reuse_port,
        };
        let token = with_io_state(|state| state.io_backend.submit(op));
        match crate::io::future::IoFuture::new(token).await? {
            crate::io::CompletionKind::SocketBindListener { fd } => Ok(Self {
                descriptor: RegisteredDescriptor::from_owned(fd),
                accept_token: None,
            }),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected completion for SocketBindListener: {other:?}"),
            )),
        }
    }

    pub async fn accept(&mut self) -> io::Result<(AsyncTcpStream, Option<SocketAddr>)> {
        loop {
            if self.accept_token.is_none() && !simulated_io() {
                // Synchronous fast path: borrow the descriptor as a listener
                // for one `accept(2)`; `accept` only creates a fresh
                // descriptor for the returned stream.
                // SAFETY: the descriptor lease owns the live listening fd and
                // `ManuallyDrop` ensures this borrow never closes it.
                let borrowed = std::mem::ManuallyDrop::new(unsafe {
                    std::net::TcpListener::from_raw_fd(self.descriptor.as_raw_fd())
                });
                match borrowed.accept() {
                    Ok((stream, addr)) => {
                        if accepted_stream_was_aborted(&stream) {
                            tracing::trace!(
                                "Discarding accepted stream the peer already reset before delivery"
                            );
                            continue;
                        }
                        match AsyncTcpStream::new(stream) {
                            Ok(async_stream) => return Ok((async_stream, Some(addr))),
                            Err(err) if is_transient_stream_setup_error(&err) => {
                                tracing::trace!(
                                "Discarding accepted stream failed during synchronous setup: {err}"
                            );
                                continue;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    Err(err) if is_wouldblock(&err) => {}
                    Err(err) if is_transient_accept_error(&err) => {
                        tracing::trace!("Discarding transient synchronous accept error: {err}");
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
            let token = match self.accept_token {
                Some(token) => token,
                None => {
                    let op = crate::io::Op::Accept {
                        fd: self.descriptor.as_raw_fd(),
                    };
                    let descriptor = self.descriptor.lease();
                    let token = with_io_state(|state| {
                        state.io_backend.submit_with_descriptor(op, descriptor)
                    })
                    .map_err(io::Error::from)?;
                    self.accept_token = Some(token);
                    token
                }
            };
            let result = await_accept(&mut self.accept_token, token).await;
            let (supports_multishot, streams_nonblocking) = with_io_state(|state| {
                (
                    state.io_backend.supports_multishot_accept(),
                    state.io_backend.accepted_streams_are_nonblocking(),
                )
            });
            if !supports_multishot {
                self.accept_token = None;
            }
            // Terminal CQE/error disarms multishot operation.  Do not retain a
            // dead token and wait forever on the next accept call; next call will
            // issue a fresh operation (or use the synchronous fallback).
            if result.is_err() {
                self.accept_token = None;
            }
            let completion = match result {
                Ok(comp) => comp,
                Err(err) => {
                    let io_err = io::Error::from(err);
                    if is_transient_accept_error(&io_err) {
                        tracing::trace!("Discarding transient async accept error: {io_err}");
                        continue;
                    }
                    return Err(io_err);
                }
            };
            match completion {
                crate::io::CompletionKind::Accept { fd, addr } => {
                    // `CompletionKind::Accept` owns the descriptor until this
                    // conversion; TcpStream takes ownership exactly once.
                    let stream = std::net::TcpStream::from(fd);
                    if !simulated_io() && accepted_stream_was_aborted(&stream) {
                        tracing::trace!(
                            "Discarding accepted stream the peer already reset before delivery"
                        );
                        continue;
                    }
                    let async_stream = if streams_nonblocking {
                        AsyncTcpStream::from_nonblocking(stream)
                    } else {
                        AsyncTcpStream::new(stream)
                    };
                    match async_stream {
                        Ok(s) => return Ok((s, addr)),
                        Err(err) if is_transient_stream_setup_error(&err) => {
                            tracing::trace!(
                                "Discarding accepted stream failed during async setup: {err}"
                            );
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Unexpected completion: {other:?}"),
                    ));
                }
            }
        }
    }

    /// Returns the local socket address of this listener.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        if let Some(socket_system) = system::net::active() {
            return socket_system.local_addr(self.descriptor.as_raw_fd());
        }
        // SAFETY: the fd is owned by the descriptor lease and remains open;
        // `ManuallyDrop` ensures the borrow never closes it.
        let borrowed = std::mem::ManuallyDrop::new(unsafe {
            std::net::TcpListener::from_raw_fd(self.descriptor.as_raw_fd())
        });
        borrowed.local_addr()
    }
}

/// Keeps the cached accept token only when the wait completes normally.
/// Architecture audit: the cancellation/connect/write repairs add only
/// listener-local state, per-socket options, and syscall flags—no shared
/// mutable state, locks, atomics, runtime creation, blocking calls, or
/// cross-core traffic.
struct AcceptTokenGuard<'a> {
    token: &'a mut Option<IoToken>,
    keep: bool,
}

impl Drop for AcceptTokenGuard<'_> {
    fn drop(&mut self) {
        if !self.keep {
            *self.token = None;
        }
    }
}

async fn await_accept(
    cached_token: &mut Option<IoToken>,
    token: IoToken,
) -> Result<crate::io::CompletionKind, crate::io::IoError> {
    let mut guard = AcceptTokenGuard {
        token: cached_token,
        keep: false,
    };
    let result = crate::io::future::IoFuture::accept(token).await;
    guard.keep = true;
    result
}

impl AsRawFd for AsyncTcpListener {
    fn as_raw_fd(&self) -> RawFd {
        self.descriptor.as_raw_fd()
    }
}

impl Drop for AsyncTcpListener {
    fn drop(&mut self) {
        if let Some(token) = self.accept_token.take() {
            let _ = try_with_io_state(|state| {
                if state.io_backend.cancel(token) {
                    state.io_backend.flush();
                }
            });
        }
        system::net::release_fd(self.descriptor.as_raw_fd());
    }
}

fn bind_tcp_listener(addr: SocketAddr, reuse_port: bool) -> io::Result<TcpListener> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    if reuse_port {
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
    }
    socket.set_send_buffer_size(TCP_BUFFER_SIZE)?;
    socket.set_recv_buffer_size(TCP_BUFFER_SIZE)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(crate::io::ACCEPT_BACKLOG_CAPACITY as i32)?;
    Ok(socket.into())
}

/// An asynchronous TCP stream.
///
/// # Buffer ownership
///
/// There are exactly two API families, so a caller can tell from the signature
/// alone whether it keeps its buffer or hands it over. The driver level knows
/// only the rent family: every queued data-movement operation is a rent op
/// (`Op::ReadRent`/`Op::WriteRent`) carrying a pooled owned `Buffer`, on both
/// backends. The borrowed family ([`borrowed`]) is a thin adaptation over it.
///
/// | method | buffer | fast path (socket ready) | slow path (EAGAIN) |
/// |---|---|---|---|
/// | `read_rent`, `write_rent` | **rented**: the caller hands over an owned `T: RentBuffer` and gets the same allocation back | direct syscall against the caller's allocation (`read_rent` skips it on completion backends: the queued Recv doubles as readiness) | rent op, zero copies |
/// | `poll_read`, `poll_read_vectored`, `poll_write`, `poll_write_vectored`, `HyperRead::poll_read` | **borrowed**: the caller's slices | direct `read(2)`/`write(2)`/`readv(2)`/`writev(2)` straight from/into the slices — zero copies | rent op armed with a pooled `Buffer`; completion is copied into (or out of) the caller's slice — one copy, on the waiting path only |
/// | `write_all_static` | borrowed `&'static [u8]` | direct `write(2)` | `Op::WriteStatic` points the backend straight at the `'static` bytes — the `'static` lifetime is exactly why queueing without a copy is sound |
///
/// Writing a head followed by a body is an HTTP response detail, not a stream
/// capability, so `HttpConnection::send_response` does that itself.
///
/// [`borrowed`]: self::borrowed
#[derive(Debug)]
pub struct AsyncTcpStream {
    descriptor: Option<RegisteredDescriptor>,
    /// Borrowed-read adaptation: an armed rent read plus leftover bytes from a
    /// completed rent read that the completing poll's buffer could not take.
    read: BorrowedRead,
    /// Borrowed-write adaptation: an armed rent write holding a pooled copy of
    /// the caller's bytes while the socket was not writable.
    write: BorrowedWrite,
    /// Long-lived multishot receive arm (io_uring with
    /// `MINISS_URING_BUF_RING` + `MINISS_URING_MULTISHOT_RECV`). `Cell`
    /// because `read_rent` takes `&self`; the token is shard-local state
    /// exactly like the backend's pending-op slab.
    multishot_arm: std::cell::Cell<Option<IoToken>>,
    /// Stream I/O tokens and TLS state belong to the creating shard. The
    /// marker prevents accidental migration through an `Arc<OwnedFd>` lease.
    _owner_local: PhantomData<Rc<()>>,
}

impl AsyncTcpStream {
    #[inline]
    fn descriptor_lease(&self) -> DescriptorLease {
        self.descriptor
            .as_ref()
            .expect("live stream must own its descriptor")
            .lease()
    }

    /// Creates a new AsyncTcpStream from a TcpStream.
    pub fn new(stream: TcpStream) -> io::Result<Self> {
        if !simulated_io() {
            stream.set_nonblocking(true)?;
        }
        Self::from_nonblocking(stream)
    }

    /// Creates a new AsyncTcpStream from a TcpStream that is already non-blocking.
    fn from_nonblocking(stream: TcpStream) -> io::Result<Self> {
        if !simulated_io() {
            stream.set_nodelay(true)?;
            #[cfg(target_os = "macos")]
            {
                let enabled: libc::c_int = 1;
                // SAFETY: `stream` owns a live socket and `enabled` is valid for
                // the duration of this setsockopt call.
                let result = unsafe {
                    libc::setsockopt(
                        stream.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_NOSIGPIPE,
                        &enabled as *const _ as *const libc::c_void,
                        std::mem::size_of_val(&enabled) as libc::socklen_t,
                    )
                };
                if result < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
        let descriptor = RegisteredDescriptor::from_owned(OwnedFd::from(stream));
        Ok(Self {
            descriptor: Some(descriptor),
            read: BorrowedRead::new(),
            write: BorrowedWrite::new(),
            multishot_arm: std::cell::Cell::new(None),
            _owner_local: PhantomData,
        })
    }

    /// Read into a user-provided owned buffer.
    ///
    /// The buffer is converted into the runtime's internal owned-buffer form,
    /// filled by the kernel, then returned to the caller's type without an
    /// extra copy.
    ///
    /// # Multishot receive mode (io_uring, opt-in)
    ///
    /// With `MINISS_URING_BUF_RING=1` and `MINISS_URING_MULTISHOT_RECV=1` on a
    /// Linux io_uring backend, this method switches from a one-shot
    /// `Op::ReadRent` to a long-lived multishot receive arm (see
    /// [`Self::read_rent_multishot`]). One deviation from the single-shot
    /// contract: the returned buffer is the kernel-delivered ring chunk (the
    /// backend's copy of the provided-ring buffer), not the caller's original
    /// allocation — the caller's buffer is consumed and dropped unused, and
    /// the returned allocation carries exactly the bytes the kernel received.
    /// Read into a rented buffer owned by the caller.
    ///
    /// With `MINISS_URING_BUF_RING=1` and `MINISS_URING_MULTISHOT_RECV=1` on a
    /// Linux io_uring backend, this method switches from a one-shot
    /// `Op::ReadRent` to a long-lived multishot receive arm (see
    /// [`Self::read_rent_multishot`]). One deviation from the single-shot
    /// contract: the returned buffer is the kernel-delivered ring chunk (the
    /// backend's copy of the provided-ring buffer), not the caller's original
    /// allocation — the caller's buffer is consumed and dropped unused, and
    /// the returned allocation carries exactly the bytes the kernel received.
    pub async fn read_rent<T>(&self, buffer: T) -> io::Result<(usize, T)>
    where
        T: RentBuffer,
    {
        let fd = self.as_raw_fd();
        let multishot = with_io_state(|state| {
            state.io_backend.uses_completion_io() && state.io_backend.supports_multishot_recv()
        });
        if multishot {
            let raw: Buffer = buffer.into();
            let (n, returned_raw) = self.read_rent_multishot::<Buffer>(raw).await?;
            return Ok((n, T::from(returned_raw)));
        }

        let mut buffer: Buffer = buffer.into();

        // Fast path: try nonblocking read first. If data is already in socket buffer,
        // return immediately with zero SQE/CQE overhead. The read length is the
        // buffer's read window — the same bound the queued slow path and the
        // io_uring backend use, so all paths publish identically.
        if !simulated_io() {
            let window = buffer.read_window();
            // Raw-pointer syscall: the buffer's tail may be uninitialized
            // (`Buffer::new_uninitialized`), so no `&mut [u8]` may be formed
            // over the window.
            match try_read_uninit(fd, buffer.as_mut_ptr(), window) {
                Ok(bytes_read) => {
                    // The slice handed to `try_read` was exactly the read window,
                    // so the kernel cannot have reported more than that.
                    assert!(
                        buffer.publish_read_len(bytes_read),
                        "sync read cannot exceed the read window it was given"
                    );
                    return Ok((bytes_read, T::from(buffer)));
                }
                Err(err) if is_wouldblock(&err) => {}
                Err(err) => return Err(err),
            }
        }
        let op = crate::io::Op::ReadRent { fd, buffer };
        let descriptor = self.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        let future = crate::io::future::IoFuture::new(token);
        match future.await? {
            crate::io::CompletionKind::ReadRent { buffer } => {
                let n = buffer.len();
                Ok((n, T::from(buffer)))
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected completion for read_rent: {other:?}"),
            )),
        }
    }

    /// Multishot receive model for [`Self::read_rent`] (io_uring only,
    /// opt-in via `MINISS_URING_BUF_RING=1` + `MINISS_URING_MULTISHOT_RECV=1`).
    ///
    /// The chosen state machine, deliberately the simplest correct v1:
    ///
    /// - **Arm once per connection.** The first read submits one
    ///   `Op::RecvMultishot` and caches its token in `multishot_arm`. The arm
    ///   is long-lived: the kernel loops internally and posts a CQE per
    ///   receive with `IORING_CQE_F_MORE` until it terminates.
    /// - **One CQE per `read_rent` call.** Each delivered data CQE is one
    ///   result; the backend copied the ring buffer into an owned `Buffer` at
    ///   drain time and recycles the ring slot when this result is consumed
    ///   (popped) here.
    /// - **Re-arming is the next read's job.** A terminal CQE (no
    ///   `IORING_CQE_F_MORE`) clears the cached arm and this call returns:
    ///   peer close surfaces as `Ok(0)` EOF; ring exhaustion (`-ENOBUFS`) and
    ///   transient `-EAGAIN` re-arm transparently on the next loop pass
    ///   because the queued data has already been consumed by the time the
    ///   marker is reached; any other error returns to the caller. A dead arm
    ///   never spins: re-arming submits one SQE and the kernel replies with
    ///   real work or a real termination.
    /// - **Not concurrent-safe per stream.** Concurrent `read_rent` calls
    ///   share one arm token; like `poll_read` re-entrancy this is a caller
    ///   error. HTTP and every in-repo protocol handler read a connection
    ///   sequentially.
    ///
    /// Architecture audit: per-stream shard-local `Cell` token plus the
    /// backend's shard-local queue/ring — no shared state, locks, atomics,
    /// runtime creation, blocking calls, or cross-core traffic.
    /// Retire a dead multishot arm: drop the cached token and release the
    /// arm's cpu-side slot back to the backend's recycle pool.
    ///
    /// The backend slab-side cleanup (pending op, descriptor lease, slot
    /// metadata) already ran in the terminal CQE handler
    /// (`UringBackend::handle_multishot_cqe`). The matching cpu-side identity
    /// must be released here, when the consumer observes the terminal
    /// marker — otherwise every arm death (EOF, backpressure re-arm, cancel
    /// marker) would permanently consume one `CpuIoState::io_slots` index
    /// and defeat the slot-recycling bound (ledger #45). `clear_slot` no-ops
    /// when the slot was never prepared (no waker or completion was ever
    /// stored for the arm token), so arms that died before any poll parked
    /// on them are equally safe here.
    fn retire_multishot_arm(&self, arm: IoToken) {
        self.multishot_arm.set(None);
        // SAFETY: this runs on the owning shard; `arm` is this socket's own
        // live multishot arm token, so the slot is ours to clear.
        try_with_io_state(|state| unsafe { state.clear_slot(arm) });
    }

    async fn read_rent_multishot<T>(&self, buffer: Buffer) -> io::Result<(usize, T)>
    where
        T: RentBuffer,
    {
        loop {
            let arm = match self.multishot_arm.get() {
                Some(token) => token,
                None => {
                    let op = crate::io::Op::RecvMultishot {
                        fd: self.as_raw_fd(),
                        buf_group: crate::io::MULTISHOT_BUF_GROUP,
                    };
                    let descriptor = self.descriptor_lease();
                    let token = with_io_state(|state| {
                        state
                            .io_backend
                            .submit_with_descriptor(op, descriptor)
                            .map_err(io::Error::from)
                    })?;
                    self.multishot_arm.set(Some(token));
                    token
                }
            };
            // Fast path: a previous drain already queued a result for this
            // arm. `IoFuture::multishot_recv` re-checks the same queue before
            // parking, so the arm-could-have-died-while-polling race is
            // closed inside the future.
            let queued = with_io_state(|state| state.io_backend.pop_multishot_recv_result(arm));
            let result = match queued {
                Some(result) => result,
                None => crate::io::future::IoFuture::multishot_recv(arm).await,
            };
            match result {
                Ok(crate::io::CompletionKind::RecvMultishot { data, .. }) if !data.is_empty() => {
                    return Ok((data.len(), T::from(data)));
                }
                Ok(crate::io::CompletionKind::RecvMultishot { .. }) => {
                    // Empty payload = final CQE with a zero receive result:
                    // the peer closed. Surface EOF; the next read re-arms
                    // (and keeps returning EOF while the socket stays
                    // half-closed).
                    self.retire_multishot_arm(arm);
                    return Ok((0, T::from(buffer)));
                }
                Err(crate::io::IoError::Other(message))
                    if message == crate::io::MULTISHOT_ARM_TERMINATED =>
                {
                    // The arm died after delivering its final data CQE
                    // (kernel CQ-ring overflow shape). Re-arm.
                    self.retire_multishot_arm(arm);
                }
                Err(err) if is_multishot_starvation(&err) => {
                    // Ring exhausted (-ENOBUFS) or a transient -EAGAIN: the
                    // arm was terminated by backpressure after all its queued
                    // data was consumed above, so the ring is full again.
                    // Re-arm silently instead of failing the read.
                    self.retire_multishot_arm(arm);
                }
                Err(err) => {
                    self.retire_multishot_arm(arm);
                    return Err(err.into());
                }
                // Unreachable: the multishot queue only holds RecvMultishot
                // results and termination markers. Mirror the other read
                // paths' defensive handling instead of assuming it.
                other => {
                    self.retire_multishot_arm(arm);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Unexpected completion for multishot read_rent: {other:?}"),
                    ));
                }
            }
        }
    }

    /// Write from a user-provided owned buffer.
    ///
    /// The runtime consumes the caller's buffer, hands it to the kernel, and
    /// returns the same allocation after completion.
    /// Write from a rented buffer owned by the caller.
    pub async fn write_rent<T>(&self, data: T) -> io::Result<(usize, T)>
    where
        T: RentBuffer,
    {
        let fd = self.as_raw_fd();
        let data: Buffer = data.into();
        if !simulated_io() {
            match try_write(fd, &data) {
                Ok(bytes_written) => {
                    if bytes_written == 0 && !data.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "write_rent wrote zero bytes",
                        ));
                    }
                    return Ok((bytes_written, T::from(data)));
                }
                Err(err) if is_wouldblock(&err) => {}
                Err(err) => return Err(err),
            }
        }
        let op = crate::io::Op::WriteRent { fd, data };
        let descriptor = self.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        let future = crate::io::future::IoFuture::new(token);
        match future.await? {
            crate::io::CompletionKind::WriteRent {
                bytes_written,
                data,
            } => Ok((bytes_written, T::from(data))),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected completion",
            )),
        }
    }

    /// Write the entire contents of a rented buffer owned by the caller.
    ///
    /// Consistently advances the cursor on partial writes, returning the original buffer upon completion.
    pub async fn write_all_rent<T>(&self, data: T) -> io::Result<T>
    where
        T: RentBuffer,
    {
        let mut buffer: Buffer = data.into();
        while !buffer.is_empty() {
            let (written, returned) = self.write_rent(buffer).await?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            buffer = returned;
            buffer.advance(written);
        }
        buffer.reset_cursor();
        Ok(T::from(buffer))
    }

    /// Send from a rented buffer using io_uring zero-copy send (`IORING_OP_SEND_ZC`).
    ///
    /// The runtime submits the buffer directly to the zero-copy send queue and returns
    /// the buffer to the caller only after kernel DMA release notification (`IORING_CQE_F_NOTIF`).
    ///
    /// # Platform Support
    ///
    /// - **Linux (io_uring, 6.0+)**: Dispatches native `IORING_OP_SEND_ZC`. The buffer
    ///   remains held by the driver across transmission and is released to the caller only when the
    ///   kernel posts its `IORING_CQE_F_NOTIF` completion queue entry.
    /// - **Readiness Backends (macOS kqueue, Linux epoll fallback)**: Emulates the send
    ///   via standard nonblocking socket writes (`send`/`write`), returning the buffer
    ///   upon write completion without kernel-level zero-copy.
    ///
    /// # Performance Note
    ///
    /// Zero-copy send avoids kernel data copies by pinning user pages. According to
    /// kernel zero-copy networking literature and page-pinning cost characteristics,
    /// sub-MSS payloads (e.g. < 4KB) generally experience higher relative overhead under
    /// page pinning and dual-CQE notifications than direct copying; prefer
    /// [`write_rent`](Self::write_rent) or [`write_all_static`](Self::write_all_static)
    /// for small requests.
    pub async fn send_zerocopy<T>(&self, data: T) -> io::Result<(usize, T)>
    where
        T: RentBuffer,
    {
        let fd = self.as_raw_fd();
        let data: Buffer = data.into();
        let op = crate::io::Op::SendZc { fd, data };
        let descriptor = self.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        let future = crate::io::future::IoFuture::new(token);
        match future.await? {
            crate::io::CompletionKind::SendZc {
                bytes_written,
                data,
            } => Ok((bytes_written, T::from(data))),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected completion for send_zerocopy",
            )),
        }
    }

    /// Write all data from a rented buffer using zero-copy send (`IORING_OP_SEND_ZC`).
    ///
    /// Consistently advances the cursor on partial writes, returning the original buffer upon completion.
    ///
    /// See [`send_zerocopy`](Self::send_zerocopy) for platform support and performance considerations.
    pub async fn write_all_zerocopy<T>(&self, data: T) -> io::Result<T>
    where
        T: RentBuffer,
    {
        let mut buffer: Buffer = data.into();
        while !buffer.is_empty() {
            let (written, returned) = self.send_zerocopy(buffer).await?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "send_zerocopy wrote zero bytes",
                ));
            }
            buffer = returned;
            buffer.advance(written);
        }
        buffer.reset_cursor();
        Ok(T::from(buffer))
    }

    /// Send a rented buffer with a destination address using zero-copy
    /// msghdr send (`IORING_OP_SENDMSG_ZC`, Linux 6.1+).
    ///
    /// The msghdr twin of [`send_zerocopy`](Self::send_zerocopy): on an
    /// unconnected socket pass the peer address; on a connected stream
    /// pass `None` and the kernel uses the connected peer. The caller's
    /// buffer is returned on completion together with the byte count.
    /// Platform and performance caveats are the same as
    /// [`send_zerocopy`](Self::send_zerocopy): the zero-copy benefit needs
    /// a real NIC; loopback sees a plain send.
    pub async fn send_msg_zerocopy<T>(
        &self,
        data: T,
        peer: Option<std::net::SocketAddr>,
    ) -> io::Result<(usize, T)>
    where
        T: RentBuffer,
    {
        let fd = self.as_raw_fd();
        let data: Buffer = data.into();
        let op = crate::io::Op::SendMsgZc {
            fd,
            data,
            addr: peer,
        };
        let descriptor = self.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        let future = crate::io::future::IoFuture::new(token);
        match future.await? {
            crate::io::CompletionKind::SendMsgZc {
                bytes_written,
                data,
            } => Ok((bytes_written, T::from(data))),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected completion for send_msg_zerocopy",
            )),
        }
    }

    /// Write a static byte slice without copying it into an owned Buffer.
    pub async fn write_all_static(&self, mut data: &'static [u8]) -> io::Result<()> {
        while !data.is_empty() {
            // Tiny static responses usually fit the socket send buffer. Use the
            // nonblocking fast path first to avoid an avoidable SQE/CQE round
            // trip; EAGAIN still falls back to the owner-thread io_uring path.
            // Set MINISS_NO_STATIC_TRY_WRITE=1 for controlled comparison.
            if !simulated_io() && std::env::var_os("MINISS_NO_STATIC_TRY_WRITE").is_none() {
                match try_write(self.as_raw_fd(), data) {
                    Ok(bytes_written) if bytes_written > 0 => {
                        data = &data[bytes_written..];
                        continue;
                    }
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "write_all_static wrote zero bytes",
                        ));
                    }
                    Err(error) if is_wouldblock(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            let op = crate::io::Op::WriteStatic {
                fd: self.as_raw_fd(),
                data,
            };
            let descriptor = self
                .descriptor
                .as_ref()
                .expect("live stream must retain its descriptor registration")
                .lease();
            let token =
                with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
            let future = crate::io::future::IoFuture::new(token);
            match future.await? {
                crate::io::CompletionKind::Write { bytes_written } => {
                    if bytes_written == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "write_all_static wrote zero bytes",
                        ));
                    }
                    data = &data[bytes_written..];
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Unexpected completion for write_all_static: {other:?}"),
                    ));
                }
            }
        }

        Ok(())
    }

    /// Submits one `Op::Shutdown` for `how` (`SHUT_RD`/`SHUT_WR`/`SHUT_RDWR`)
    /// and maps the terminal completion. Mirrors `AsyncFile::run`: the op is
    /// leased against this stream's registered descriptor, so both backends
    /// track it by lease instead of re-duplicating the fd.
    ///
    /// # Semantics mapping
    ///
    /// | source semantics | miniss semantics | blocking/wait difference | pinning test |
    /// |---|---|---|---|
    /// | `shutdown(fd, SHUT_RD)` | `shutdown_read` | awaits the backend completion; no owner-thread syscall | `native_tcp_stream_shutdown_read_reports_eof` |
    /// | `shutdown(fd, SHUT_WR)` | `shutdown_write`; also `futures::io::AsyncWrite::poll_close` / `HyperWrite::poll_shutdown` | same await; `poll_close` parks on re-poll instead (see `BorrowedWrite::poll_shutdown`) | `native_tcp_stream_shutdown_write_sends_eof_but_stays_readable`, `native_tcp_stream_shutdown_sends_eof_to_the_peer` |
    /// | `shutdown(fd, SHUT_RDWR)` | `shutdown_both` | awaits the backend completion | `native_tcp_stream_shutdown_both_closes_both_directions` |
    /// | `shutdown(fd, how)` on a non-socket | `ENOTSOCK` surfaces to the caller as the completion error | none | inherited from the backend completion path (no net-layer pin) |
    ///
    /// There is deliberately no inherent `shutdown(how)`: it would shadow
    /// `AsyncWriteExt::shutdown(&mut self)` (the tokio/futures close-write
    /// verb), which is pinned by `native_tcp_stream_shutdown_sends_eof_to_the_peer`
    /// and stays reserved for the trait family.
    ///
    /// Architecture audit: one leased op on the existing shard backend — no
    /// shared state, locks, atomics, runtime creation, blocking calls on the
    /// owner thread, or cross-core traffic.
    async fn run_shutdown(&self, how: i32) -> io::Result<()> {
        let op = crate::io::Op::Shutdown {
            fd: self.as_raw_fd(),
            how,
        };
        let descriptor = self.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        match crate::io::future::IoFuture::new(token).await? {
            crate::io::CompletionKind::Shutdown => Ok(()),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected completion for shutdown: {other:?}"),
            )),
        }
    }

    /// Half-close the read side: subsequent reads on this stream report EOF.
    /// The write side stays open. See [`Self::run_shutdown`] for the mapping.
    pub async fn shutdown_read(&self) -> io::Result<()> {
        self.run_shutdown(libc::SHUT_RD).await
    }

    /// Half-close the write side: the peer observes EOF after the buffered
    /// bytes; this stream stays readable.
    pub async fn shutdown_write(&self) -> io::Result<()> {
        self.run_shutdown(libc::SHUT_WR).await
    }

    /// Close both directions of the socket.
    pub async fn shutdown_both(&self) -> io::Result<()> {
        self.run_shutdown(libc::SHUT_RDWR).await
    }

    /// Connects to the specified address.
    pub async fn connect<A: Into<SocketAddr>>(addr: A) -> io::Result<Self> {
        use std::net::ToSocketAddrs;

        let addr = addr.into();
        let resolved = addr.to_socket_addrs()?.next().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "could not resolve address")
        })?;

        if let Some(socket_system) = system::net::active() {
            let owned = socket_system.connect_socket()?;
            let std_stream = std::net::TcpStream::from(owned);
            let stream = Self::new(std_stream)?;
            let op = crate::io::Op::Connect {
                fd: stream.as_raw_fd(),
                addr: resolved,
            };
            let descriptor = stream.descriptor_lease();
            let token =
                with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
            let future = crate::io::future::IoFuture::new(token);
            return match future.await? {
                crate::io::CompletionKind::Connect => Ok(stream),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Unexpected completion",
                )),
            };
        }

        let domain = if resolved.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        // SAFETY: libc::socket has no Rust wrapper for this exact nonblocking
        // connect setup; returned fd is checked before use.
        let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fcntl operates on the valid fd created above; failures are
        // reflected by later connect/readiness handling.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }

        // Architecture audit: use only the already-installed shard backend;
        // this adds no shared mutable state, locks, runtime creation, blocking
        // calls, or cross-core traffic.
        let completion_io =
            try_with_io_state(|state| state.io_backend.uses_completion_io()).unwrap_or(false);
        if !completion_io {
            let storage = socket_addr_to_storage(&resolved);
            // SAFETY: `storage` contains a sockaddr matching `resolved`, and the
            // pointer/length pair stays valid for the duration of connect.
            let ret = unsafe {
                libc::connect(
                    fd,
                    &storage as *const libc::sockaddr_storage as *const libc::sockaddr,
                    socket_addr_len(&resolved),
                )
            };

            if ret == 0 {
                // SAFETY: On immediate connect success, ownership of fd moves into
                // TcpStream exactly once.
                let std_stream = unsafe { std::net::TcpStream::from_raw_fd(fd) };
                return Self::new(std_stream);
            }

            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINPROGRESS) {
                // SAFETY: fd has not been wrapped in TcpStream on this error path.
                unsafe {
                    libc::close(fd);
                }
                return Err(err);
            }
        }

        // For completion backends, leave the socket unconnected and let the
        // backend's Connect operation initiate it. Readiness backends arrive
        // here only after libc::connect returned EINPROGRESS.
        // SAFETY: fd remains open and owned by this function; move ownership
        // into TcpStream exactly once while the backend completes the connect.
        let std_stream = unsafe { std::net::TcpStream::from_raw_fd(fd) };
        let stream = Self::new(std_stream)?;

        let op = crate::io::Op::Connect { fd, addr: resolved };
        let descriptor = stream.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        let future = crate::io::future::IoFuture::new(token);
        match future.await? {
            crate::io::CompletionKind::Connect => Ok(stream),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected completion",
            )),
        }
    }
}

impl From<TcpStream> for AsyncTcpStream {
    fn from(stream: TcpStream) -> Self {
        Self::new(stream).unwrap()
    }
}

impl AsRawFd for AsyncTcpStream {
    fn as_raw_fd(&self) -> RawFd {
        self.descriptor
            .as_ref()
            .expect("live stream must own its descriptor")
            .as_raw_fd()
    }
}

impl IntoRawFd for AsyncTcpStream {
    fn into_raw_fd(mut self) -> RawFd {
        // Cancel armed rent ops before the descriptor identity leaves this
        // wrapper. Dropping the armed futures cancels and discards their
        // operations on the owning shard; the backend's operation lease keeps
        // the descriptor alive until terminal completion either way.
        self.read.clear();
        self.write.clear();
        // Cancel the multishot receive arm, if armed: cancelling republishes
        // any ring buffers still held by undelivered results (see
        // `UringBackend::cancel`).
        // SAFETY: `state` is this thread's own shard, and the arm token belongs
        // to this stream — `cancel_and_discard`'s contract is met.
        with_io_state(|state| unsafe {
            if let Some(token) = self.multishot_arm.get() {
                state.cancel_and_discard(token);
            }
        });
        self.descriptor
            .take()
            .expect("live stream must own its descriptor")
            .into_raw_fd()
            .expect("failed to transfer stream descriptor")
    }
}

impl Drop for AsyncTcpStream {
    fn drop(&mut self) {
        // Cancel armed rent ops first so cancellation is ordered before the
        // registered descriptor is released. Dropping an armed `IoFuture`
        // cancels and discards its operation on the owning shard; the
        // backend's operation lease keeps the fd identity alive until the
        // terminal completion either way.
        self.read.clear();
        self.write.clear();
        // Cancel the multishot receive arm, if armed: cancelling republishes
        // any ring buffers still held by undelivered results (see
        // `UringBackend::cancel`), so an abandoned connection cannot shrink
        // the shared ring pool.
        // SAFETY: as in `into_raw_fd` — own shard, own token. `try_with_io_state`
        // just skips the body when the dropping thread has no runtime state.
        try_with_io_state(|state| unsafe {
            if let Some(token) = self.multishot_arm.get() {
                state.cancel_and_discard(token);
            }
        });
        if let Some(descriptor) = self.descriptor.as_ref() {
            system::net::release_fd(descriptor.as_raw_fd());
        }
    }
}

/// Borrowed-over-rent adaptation for the stream poll family.
///
/// This is monoio-compat's shape with a syscall-first fast path: the driver
/// level only ever sees rent operations (`Op::ReadRent`/`Op::WriteRent`
/// carrying pooled owned [`Buffer`]s), and the borrowed poll family arms one
/// of them whenever a call cannot complete inside its own `poll` invocation,
/// copying between the pooled buffer and the caller's slice at completion.
/// While the socket is ready the borrowed path stays a plain nonblocking
/// syscall straight from/into the caller's slice — zero copies, zero queued
/// operations, on both backends — which is what keeps the ready case from
/// gaining anything.
///
/// Each direction holds at most one armed operation. A re-poll before that
/// operation completes never re-arms and never cancels: it only refreshes the
/// waker through `IoFuture::poll`. An unrelated wake-up therefore cannot
/// submit a duplicate operation for the descriptor (the kernel would answer a
/// duplicate with `EEXIST`, so the mock-backend tests below stand in for it).
///
/// Architecture audit: the adaptation adds only stream-local state (one
/// armed `IoFuture` and one leftover `Buffer` per direction, both owned by the
/// creating shard). It adds no shared state, locks, atomics, runtime
/// creation, blocking calls, or cross-core traffic; the intermediate buffers
/// come from the existing thread-local pooled `Buffer`.
#[doc(hidden)]
pub mod borrowed {
    use super::{is_wouldblock, try_read, try_read_vectored, try_write, try_write_vectored};
    use crate::cpu::CpuIoState;
    use crate::io::future::IoFuture;
    use crate::io::{CompletionKind, DescriptorLease, Op};
    use crate::system;
    use crate::Buffer;
    use std::future::Future;
    use std::io;
    use std::io::IoSliceMut;
    use std::os::unix::io::RawFd;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    fn unexpected_completion(other: CompletionKind, context: &str) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Unexpected completion for {context}: {other:?}"),
        )
    }

    /// Copy a completed rent read into the caller's slice, stashing whatever
    /// the slice could not take for the next poll (the completing poll may
    /// pass a smaller buffer than the one that armed the read).
    fn deliver_rent_read(
        buffer: Buffer,
        dst: &mut [u8],
        leftover: &mut Option<Buffer>,
        consumed: &mut usize,
    ) -> usize {
        let filled = buffer.len();
        if filled == 0 {
            return 0; // EOF: never stash an empty leftover.
        }
        let copy_len = filled.min(dst.len());
        dst[..copy_len].copy_from_slice(&buffer[..copy_len]);
        if copy_len < filled {
            *leftover = Some(buffer);
            *consumed = copy_len;
        }
        copy_len
    }

    /// [`deliver_rent_read`] across the caller's slices, in order.
    fn deliver_rent_read_vectored(
        buffer: Buffer,
        dsts: &mut [IoSliceMut<'_>],
        leftover: &mut Option<Buffer>,
        consumed: &mut usize,
    ) -> usize {
        let filled = buffer.len();
        if filled == 0 {
            return 0;
        }
        let mut remaining = &buffer[..filled];
        let mut copied = 0;
        for dst in dsts.iter_mut() {
            if remaining.is_empty() {
                break;
            }
            let n = remaining.len().min(dst.len());
            dst[..n].copy_from_slice(&remaining[..n]);
            remaining = &remaining[n..];
            copied += n;
        }
        if copied < filled {
            *leftover = Some(buffer);
            *consumed = copied;
        }
        copied
    }

    /// Borrowed read side: armed rent read + leftover completed bytes.
    #[derive(Debug)]
    pub struct BorrowedRead {
        /// Rent read armed by a previous `EAGAIN`, waiting for completion. The
        /// pooled buffer it reads into lives in the backend's operation slot
        /// and returns inside the completion.
        wait: Option<IoFuture>,
        /// Completed rent read bytes the caller has not consumed yet.
        leftover: Option<Buffer>,
        /// Consumed prefix of `leftover`.
        consumed: usize,
    }

    impl Default for BorrowedRead {
        fn default() -> Self {
            Self::new()
        }
    }

    impl BorrowedRead {
        pub fn new() -> Self {
            Self {
                wait: None,
                leftover: None,
                consumed: 0,
            }
        }

        /// Cancel an armed read and drop leftover bytes. Dropping the armed
        /// `IoFuture` cancels and discards the operation on the owning shard.
        pub(super) fn clear(&mut self) {
            self.wait = None;
            self.leftover = None;
            self.consumed = 0;
        }

        /// Poll the armed rent read, taking it out when it completed.
        fn poll_armed(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Buffer>> {
            let mut future = self
                .wait
                .take()
                .expect("armed read polled without an operation");
            match Pin::new(&mut future).poll(cx) {
                Poll::Pending => {
                    self.wait = Some(future);
                    Poll::Pending
                }
                Poll::Ready(Ok(CompletionKind::ReadRent { buffer })) => Poll::Ready(Ok(buffer)),
                Poll::Ready(Ok(other)) => {
                    Poll::Ready(Err(unexpected_completion(other, "borrowed read")))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err.into())),
            }
        }

        /// Hand out leftover bytes from a completed rent read. Returns `None`
        /// when there is nothing (or an empty amount) to serve so the caller
        /// falls through to the socket; `Ok(0)` must remain EOF-only.
        fn serve_leftover(&mut self, dst: &mut [u8]) -> Option<usize> {
            let (served, exhausted) = {
                let leftover = self.leftover.as_ref()?;
                let available = &leftover[self.consumed..];
                let n = available.len().min(dst.len());
                dst[..n].copy_from_slice(&available[..n]);
                (n, self.consumed + n == leftover.len())
            };
            if exhausted {
                self.leftover = None;
                self.consumed = 0;
            } else {
                self.consumed += served;
            }
            (served > 0).then_some(served)
        }

        /// Arm one `Op::ReadRent` of `capacity` bytes and poll it once. The
        /// common result is `Pending` (stored as the armed read); a backend
        /// that completed the operation synchronously returns its buffer.
        fn arm_read(
            &mut self,
            state: &CpuIoState,
            fd: RawFd,
            lease: DescriptorLease,
            cx: &mut Context<'_>,
            capacity: usize,
        ) -> Poll<io::Result<Buffer>> {
            let op = Op::ReadRent {
                fd,
                buffer: Buffer::new_uninitialized(capacity),
            };
            let token = match state.io_backend.submit_with_descriptor(op, lease) {
                Ok(token) => token,
                Err(error) => return Poll::Ready(Err(error.into())),
            };
            let mut future = IoFuture::new(token);
            match Pin::new(&mut future).poll(cx) {
                Poll::Pending => {
                    self.wait = Some(future);
                    Poll::Pending
                }
                Poll::Ready(Ok(CompletionKind::ReadRent { buffer })) => Poll::Ready(Ok(buffer)),
                Poll::Ready(Ok(other)) => {
                    Poll::Ready(Err(unexpected_completion(other, "borrowed read")))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err.into())),
            }
        }

        /// Borrowed `poll_read`: leftover, armed op, direct syscall, then a
        /// rented read armed with a pooled buffer. The syscall fast path writes
        /// into the caller's slice with zero copies; the rented slow path pays
        /// one copy out of the pooled buffer at completion.
        pub fn poll_read_slice(
            &mut self,
            state: &CpuIoState,
            fd: RawFd,
            lease: DescriptorLease,
            cx: &mut Context<'_>,
            dst: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            if dst.is_empty() {
                return Poll::Ready(Ok(0));
            }
            if let Some(n) = self.serve_leftover(dst) {
                return Poll::Ready(Ok(n));
            }
            if self.wait.is_some() {
                match self.poll_armed(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(buffer)) => {
                        return Poll::Ready(Ok(deliver_rent_read(
                            buffer,
                            dst,
                            &mut self.leftover,
                            &mut self.consumed,
                        )));
                    }
                    // A completion-backend read op can only report EAGAIN for a
                    // non-socket descriptor; treat it like the fast path's
                    // EAGAIN and fall through to re-arm below.
                    Poll::Ready(Err(err)) if is_wouldblock(&err) => {}
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                }
            }

            if !system::net::is_simulated() {
                match try_read(fd, dst) {
                    Ok(bytes) => return Poll::Ready(Ok(bytes)),
                    Err(err) if is_wouldblock(&err) => {}
                    Err(err) => return Poll::Ready(Err(err)),
                }
            }

            match self.arm_read(state, fd, lease, cx, dst.len()) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(buffer)) => Poll::Ready(Ok(deliver_rent_read(
                    buffer,
                    dst,
                    &mut self.leftover,
                    &mut self.consumed,
                ))),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            }
        }

        /// Borrowed `poll_read_vectored` with more than one destination slice.
        /// The slow path arms a scalar rented read sized to the destinations'
        /// total and distributes the completion across them in order.
        pub(super) fn poll_read_vectored(
            &mut self,
            state: &CpuIoState,
            fd: RawFd,
            lease: DescriptorLease,
            cx: &mut Context<'_>,
            dsts: &mut [IoSliceMut<'_>],
        ) -> Poll<io::Result<usize>> {
            let total: usize = dsts.iter().map(|dst| dst.len()).sum();
            if total == 0 {
                return Poll::Ready(Ok(0));
            }
            if let Some(n) = self.serve_leftover_vectored(dsts) {
                return Poll::Ready(Ok(n));
            }
            if self.wait.is_some() {
                match self.poll_armed(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(buffer)) => {
                        return Poll::Ready(Ok(deliver_rent_read_vectored(
                            buffer,
                            dsts,
                            &mut self.leftover,
                            &mut self.consumed,
                        )));
                    }
                    Poll::Ready(Err(err)) if is_wouldblock(&err) => {}
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                }
            }

            if !system::net::is_simulated() {
                match try_read_vectored(fd, dsts) {
                    Ok(bytes) => return Poll::Ready(Ok(bytes)),
                    Err(err) if is_wouldblock(&err) => {}
                    Err(err) => return Poll::Ready(Err(err)),
                }
            }

            match self.arm_read(state, fd, lease, cx, total) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok(buffer)) => Poll::Ready(Ok(deliver_rent_read_vectored(
                    buffer,
                    dsts,
                    &mut self.leftover,
                    &mut self.consumed,
                ))),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            }
        }

        /// [`serve_leftover`] across the caller's slices, in order.
        fn serve_leftover_vectored(&mut self, dsts: &mut [IoSliceMut<'_>]) -> Option<usize> {
            let (served, exhausted) = {
                let leftover = self.leftover.as_ref()?;
                let mut available = &leftover[self.consumed..];
                let mut served = 0;
                for dst in dsts.iter_mut() {
                    if available.is_empty() {
                        break;
                    }
                    let n = available.len().min(dst.len());
                    dst[..n].copy_from_slice(&available[..n]);
                    available = &available[n..];
                    served += n;
                }
                (served, self.consumed + served == leftover.len())
            };
            if exhausted {
                self.leftover = None;
                self.consumed = 0;
            } else {
                self.consumed += served;
            }
            (served > 0).then_some(served)
        }
    }

    /// Borrowed write side: armed rent write holding the caller's bytes.
    #[derive(Debug)]
    pub(super) struct BorrowedWrite {
        /// Rent write armed by a previous `EAGAIN`. Its pooled `Buffer` holds
        /// a copy of the caller's bytes while the socket is not writable.
        wait: Option<IoFuture>,
        /// `Op::Shutdown` armed by `poll_close`, parked across re-polls the
        /// same way `wait` parks a write. Kept separate so a pending close
        /// can never alias an in-flight write.
        shutdown_wait: Option<IoFuture>,
    }

    impl BorrowedWrite {
        pub(super) fn new() -> Self {
            Self {
                wait: None,
                shutdown_wait: None,
            }
        }

        /// Cancel an armed write. Dropping the armed `IoFuture` cancels and
        /// discards the operation on the owning shard.
        pub(super) fn clear(&mut self) {
            self.wait = None;
            self.shutdown_wait = None;
        }

        /// Parked half-close for `poll_close`: submit one `Op::Shutdown`
        /// (`SHUT_WR`) leased against the stream descriptor and poll it
        /// across re-polls until the backend completion lands. Only a
        /// submit failure falls back to the pre-`Op::Shutdown` inline
        /// `libc::shutdown(fd, SHUT_WR)` — a backend that refused admission
        /// has no completion coming, so waiting would hang the close.
        ///
        /// Architecture audit: one leased op plus a stream-local parked
        /// future — no shared state, locks, atomics, runtime creation,
        /// blocking calls (fallback runs only on submit error), or
        /// cross-core traffic.
        pub(super) fn poll_shutdown(
            &mut self,
            state: &CpuIoState,
            fd: RawFd,
            lease: DescriptorLease,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            if self.shutdown_wait.is_none() {
                let op = Op::Shutdown {
                    fd,
                    how: libc::SHUT_WR,
                };
                match state.io_backend.submit_with_descriptor(op, lease) {
                    Ok(token) => self.shutdown_wait = Some(IoFuture::new(token)),
                    Err(err) => {
                        if system::net::is_simulated() {
                            return Poll::Ready(Err(err.into()));
                        }
                        // SAFETY: the descriptor lease keeps `fd` live for
                        // this call; `shutdown` is the pre-existing inline
                        // fallback, preserved verbatim.
                        let result = unsafe { libc::shutdown(fd, libc::SHUT_WR) };
                        return if result == 0 {
                            Poll::Ready(Ok(()))
                        } else {
                            Poll::Ready(Err(io::Error::last_os_error()))
                        };
                    }
                }
            }
            let mut future = self
                .shutdown_wait
                .take()
                .expect("armed shutdown polled without an operation");
            match Pin::new(&mut future).poll(cx) {
                Poll::Pending => {
                    self.shutdown_wait = Some(future);
                    Poll::Pending
                }
                Poll::Ready(Ok(CompletionKind::Shutdown)) => Poll::Ready(Ok(())),
                Poll::Ready(Ok(other)) => {
                    Poll::Ready(Err(unexpected_completion(other, "borrowed shutdown")))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err.into())),
            }
        }

        /// Poll the armed rent write. On completion returns the byte count the
        /// operation wrote; the caller returns it as this poll's progress.
        fn poll_armed(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
            let mut future = self
                .wait
                .take()
                .expect("armed write polled without an operation");
            match Pin::new(&mut future).poll(cx) {
                Poll::Pending => {
                    self.wait = Some(future);
                    Poll::Pending
                }
                Poll::Ready(Ok(CompletionKind::WriteRent { bytes_written, .. })) => {
                    if bytes_written == 0 {
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "borrowed write completed with zero bytes",
                        )))
                    } else {
                        Poll::Ready(Ok(bytes_written))
                    }
                }
                Poll::Ready(Ok(other)) => {
                    Poll::Ready(Err(unexpected_completion(other, "borrowed write")))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err.into())),
            }
        }

        /// Shared tail of the borrowed write paths: arm one `Op::WriteRent`
        /// carrying `data` and poll it once. `Pending` stores the armed write.
        fn arm_write(
            &mut self,
            state: &CpuIoState,
            fd: RawFd,
            lease: DescriptorLease,
            cx: &mut Context<'_>,
            data: Buffer,
        ) -> Poll<io::Result<usize>> {
            let op = Op::WriteRent { fd, data };
            let token = match state.io_backend.submit_with_descriptor(op, lease) {
                Ok(token) => token,
                Err(error) => return Poll::Ready(Err(error.into())),
            };
            let mut future = IoFuture::new(token);
            match Pin::new(&mut future).poll(cx) {
                Poll::Pending => {
                    self.wait = Some(future);
                    Poll::Pending
                }
                Poll::Ready(Ok(CompletionKind::WriteRent { bytes_written, .. })) => {
                    if bytes_written == 0 {
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "borrowed write completed with zero bytes",
                        )))
                    } else {
                        Poll::Ready(Ok(bytes_written))
                    }
                }
                Poll::Ready(Ok(other)) => {
                    Poll::Ready(Err(unexpected_completion(other, "borrowed write")))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err.into())),
            }
        }

        /// Borrowed `poll_write`: armed op, direct `write(2)` from the
        /// caller's slice, then a rented write of a pooled copy. The fast path
        /// is byte-for-byte today's zero-copy write; only the EAGAIN path
        /// copies, into the pooled `Buffer` the rent op owns.
        pub(super) fn poll_write_slice(
            &mut self,
            state: &CpuIoState,
            fd: RawFd,
            lease: DescriptorLease,
            cx: &mut Context<'_>,
            src: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.wait.is_some() {
                match self.poll_armed(cx) {
                    Poll::Pending => return Poll::Pending,
                    // An armed write cannot legitimately complete EAGAIN on a
                    // socket; fall through to the fast path and re-arm.
                    Poll::Ready(Err(err)) if is_wouldblock(&err) => {}
                    Poll::Ready(result) => return Poll::Ready(result),
                }
            }
            if src.is_empty() {
                return Poll::Ready(Ok(0));
            }

            if !system::net::is_simulated() {
                match try_write(fd, src) {
                    Ok(bytes) => return Poll::Ready(Ok(bytes)),
                    Err(err) if is_wouldblock(&err) => {}
                    Err(err) => return Poll::Ready(Err(err)),
                }
            }

            self.arm_write(state, fd, lease, cx, Buffer::from_slice(src))
        }

        /// Borrowed `poll_write_vectored` with more than one source slice. The
        /// slow path concatenates the slices into one pooled buffer so the
        /// rented write carries a single contiguous payload.
        pub(super) fn poll_write_vectored(
            &mut self,
            state: &CpuIoState,
            fd: RawFd,
            lease: DescriptorLease,
            cx: &mut Context<'_>,
            srcs: &[std::io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            if self.wait.is_some() {
                match self.poll_armed(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) if is_wouldblock(&err) => {}
                    Poll::Ready(result) => return Poll::Ready(result),
                }
            }
            let total: usize = srcs.iter().map(|src| src.len()).sum();
            if total == 0 {
                return Poll::Ready(Ok(0));
            }

            if !system::net::is_simulated() {
                match try_write_vectored(fd, srcs) {
                    Ok(bytes) => return Poll::Ready(Ok(bytes)),
                    Err(err) if is_wouldblock(&err) => {}
                    Err(err) => return Poll::Ready(Err(err)),
                }
            }

            let mut contiguous = Vec::with_capacity(total);
            for src in srcs {
                contiguous.extend_from_slice(src);
            }
            self.arm_write(state, fd, lease, cx, Buffer::from(contiguous))
        }
    }
}

impl AsyncRead for AsyncTcpStream {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        with_io_state(|state| {
            // SAFETY: AsyncTcpStream is Unpin in practice because it contains no
            // self-referential fields; poll never moves fields after projection.
            let this = self.as_mut().get_mut();
            let fd = this.as_raw_fd();
            let descriptor = this.descriptor_lease();
            this.read.poll_read_slice(state, fd, descriptor, cx, buf)
        })
    }

    fn poll_read_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &mut [std::io::IoSliceMut<'_>],
    ) -> Poll<io::Result<usize>> {
        if bufs.len() == 1 {
            let buf = &mut bufs[0];
            return AsyncRead::poll_read(self, cx, &mut *buf);
        }

        with_io_state(|state| {
            // SAFETY: AsyncTcpStream has no self-referential fields; poll only
            // mutates fields in place and never moves them out of the pin.
            let this = self.as_mut().get_mut();
            let fd = this.as_raw_fd();
            let descriptor = this.descriptor_lease();
            this.read
                .poll_read_vectored(state, fd, descriptor, cx, bufs)
        })
    }
}

impl AsyncWrite for AsyncTcpStream {
    #[inline]
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        with_io_state(|state| {
            // SAFETY: AsyncTcpStream has no self-referential fields; poll only
            // mutates fields in place and never moves them out of the pin.
            let this = self.as_mut().get_mut();
            let fd = this.as_raw_fd();
            let descriptor = this.descriptor_lease();
            this.write.poll_write_slice(state, fd, descriptor, cx, buf)
        })
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if bufs.len() == 1 {
            let buf = bufs[0];
            return AsyncWrite::poll_write(self, cx, &buf);
        }
        if bufs.is_empty() {
            return Poll::Ready(Ok(0));
        }

        with_io_state(|state| {
            // SAFETY: AsyncTcpStream is Unpin in practice because it contains no
            // self-referential fields; poll never moves fields after projection.
            let this = self.as_mut().get_mut();
            let fd = this.as_raw_fd();
            let descriptor = this.descriptor_lease();
            this.write
                .poll_write_vectored(state, fd, descriptor, cx, bufs)
        })
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        with_io_state(|state| {
            // SAFETY: AsyncTcpStream has no self-referential fields; poll only
            // mutates fields in place and never moves them out of the pin.
            let this = self.as_mut().get_mut();
            let fd = this.as_raw_fd();
            let descriptor = this.descriptor_lease();
            this.write.poll_shutdown(state, fd, descriptor, cx)
        })
    }
}

impl HyperRead for AsyncTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        with_io_state(|state| {
            let this = self.as_mut().get_mut();
            // SAFETY: `ReadBufCursor` exposes the unwritten tail of hyper's
            // buffer as a writable chunk for the duration of this call.
            let raw = unsafe { buf.as_mut() };
            let read_buf =
                // SAFETY: same region, `raw.len()` is its exact capacity.
                unsafe { std::slice::from_raw_parts_mut(raw.as_mut_ptr().cast::<u8>(), raw.len()) };
            let fd = this.as_raw_fd();
            let descriptor = this.descriptor_lease();

            match this
                .read
                .poll_read_slice(state, fd, descriptor, cx, read_buf)
            {
                Poll::Ready(Ok(bytes_read)) => {
                    // SAFETY: the borrowed read initialized exactly `bytes_read`
                    // bytes of the cursor's tail.
                    unsafe {
                        buf.advance(bytes_read);
                    }
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Pending,
            }
        })
    }
}

impl HyperWrite for AsyncTcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(self, cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(self, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_close(self, cx)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write_vectored(self, cx, bufs)
    }
}

/// An asynchronous UDP socket.
///
/// Unlike [`AsyncTcpStream`], this type carries no `_owner_local` marker and
/// is freely `Send`/`Sync`: a datagram socket is stateless at the runtime
/// level (no armed-op cell, no borrow adaptation state), every operation
/// leases the descriptor into the *using* shard's backend, and the underlying
/// `Arc<OwnedFd>` keeps the descriptor alive across shards. Concurrent
/// datagram send/receive from different shards on one socket is therefore
/// kernel-legal and runtime-legal, though each individual operation's future
/// must still be polled on the shard that submitted it.
///
/// Architecture audit: change adds no shared state, locks, atomics, runtime
/// creation, blocking calls, or cross-core traffic; the lease is cloned into
/// the submitting shard's slot table exactly as the stream descriptor is.
pub struct AsyncUdpSocket {
    descriptor: Option<RegisteredDescriptor>,
}

impl AsyncUdpSocket {
    pub fn bind<A: Into<SocketAddr>>(addr: A) -> io::Result<Self> {
        let addr = addr.into();
        if let Some(socket_system) = system::net::active() {
            let fd = socket_system.bind_udp(addr, false)?;
            return Ok(Self {
                descriptor: Some(RegisteredDescriptor::from_owned(fd)),
            });
        }
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(true)?;
        let fd = socket.as_raw_fd();
        // SAFETY: setsockopt only reads the provided size value during the
        // call; fd belongs to `socket` and remains open.
        unsafe {
            let size: u32 = 4 * 1024 * 1024;
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &size as *const _ as *const libc::c_void,
                std::mem::size_of::<u32>() as u32,
            );
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                &size as *const _ as *const libc::c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }
        let descriptor = RegisteredDescriptor::from_owned(OwnedFd::from(socket));
        Ok(Self {
            descriptor: Some(descriptor),
        })
    }

    /// Bind a UDP socket with SO_REUSEPORT enabled, permitting multiple worker
    /// cores to bind to the same UDP port for kernel-level packet distribution.
    pub fn bind_reuse_port<A: Into<SocketAddr>>(addr: A) -> io::Result<Self> {
        let addr = addr.into();
        if let Some(socket_system) = system::net::active() {
            let fd = socket_system.bind_udp(addr, true)?;
            return Ok(Self {
                descriptor: Some(RegisteredDescriptor::from_owned(fd)),
            });
        }
        let domain = if addr.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        socket.set_reuse_port(true)?;
        socket.set_nonblocking(true)?;
        let size: usize = 4 * 1024 * 1024;
        let _ = socket.set_send_buffer_size(size);
        let _ = socket.set_recv_buffer_size(size);
        socket.bind(&addr.into())?;
        let descriptor = RegisteredDescriptor::from_owned(OwnedFd::from(socket));
        Ok(Self {
            descriptor: Some(descriptor),
        })
    }

    #[inline]
    fn descriptor_lease(&self) -> DescriptorLease {
        self.descriptor
            .as_ref()
            .expect("live udp socket must own its descriptor")
            .lease()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        let fd = self.as_raw_fd();
        if let Some(socket_system) = system::net::active() {
            return socket_system.local_addr(fd);
        }
        // SAFETY: `fd` is owned by `self.descriptor` and remains valid; ManuallyDrop
        // ensures the descriptor is not closed when `sock` drops.
        let sock = std::mem::ManuallyDrop::new(unsafe { std::net::UdpSocket::from_raw_fd(fd) });
        sock.local_addr()
    }

    pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let op = crate::io::Op::UdpRecv {
            fd: self.as_raw_fd(),
            // Kernel writes into this owned buffer, so zero-fill is wasted work.
            buffer: Buffer::new_uninitialized(buf.len()),
        };
        let descriptor = self.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        let future = crate::io::future::IoFuture::new(token);
        match future.await? {
            crate::io::CompletionKind::UdpRecv {
                bytes_read,
                buffer,
                addr,
            } => {
                let copy_len = std::cmp::min(bytes_read, buf.len());
                buf[..copy_len].copy_from_slice(&buffer[..copy_len]);
                Ok((copy_len, addr))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected completion",
            )),
        }
    }

    /// Receive a UDP datagram into an owned buffer and return the same buffer
    /// after completion.
    pub async fn recv_from_rent<T>(&self, buffer: T) -> io::Result<(usize, SocketAddr, T)>
    where
        T: RentBuffer,
    {
        let op = crate::io::Op::UdpRecv {
            fd: self.as_raw_fd(),
            buffer: buffer.into(),
        };
        let descriptor = self.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        let future = crate::io::future::IoFuture::new(token);
        match future.await? {
            crate::io::CompletionKind::UdpRecv {
                bytes_read,
                buffer,
                addr,
            } => Ok((bytes_read, addr, T::from(buffer))),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unexpected completion",
            )),
        }
    }

    /// Send a datagram from an owned buffer and get that same buffer back.
    ///
    /// The send-side mirror of [`Self::recv_from_rent`]: the caller hands over
    /// an owned buffer, the runtime gives it to the kernel, and completion
    /// returns the allocation rather than a copy of it. As with the other rent
    /// operations, a queued datagram that completes with an error drops the
    /// buffer with the op.
    pub async fn send_to_rent<T>(&self, data: T, target: SocketAddr) -> io::Result<(usize, T)>
    where
        T: RentBuffer,
    {
        let op = crate::io::Op::UdpSend {
            fd: self.as_raw_fd(),
            data: data.into(),
            addr: target,
        };
        let descriptor = self.descriptor_lease();
        let token = with_io_state(|state| state.io_backend.submit_with_descriptor(op, descriptor));
        let future = crate::io::future::IoFuture::new(token);
        match future.await? {
            crate::io::CompletionKind::UdpSend {
                bytes_written,
                data,
            } => Ok((bytes_written, T::from(data))),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unexpected completion for send_to_rent: {other:?}"),
            )),
        }
    }

    /// Send a datagram from a borrowed slice.
    ///
    /// A queued datagram has to own its payload, so this pays one copy into an
    /// owned buffer; callers that already hold an owned buffer should use
    /// [`Self::send_to_rent`] and pay none.
    pub async fn send_to(&self, buf: &[u8], target: SocketAddr) -> io::Result<usize> {
        let (bytes_written, _) = self.send_to_rent(Buffer::from_slice(buf), target).await?;
        Ok(bytes_written)
    }
}

impl AsRawFd for AsyncUdpSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.descriptor
            .as_ref()
            .expect("live udp socket must own its descriptor")
            .as_raw_fd()
    }
}

impl IntoRawFd for AsyncUdpSocket {
    fn into_raw_fd(mut self) -> RawFd {
        // Same contract as `AsyncTcpStream::into_raw_fd`: the trait is
        // infallible, so a failed shared-lease `dup` aborts loudly instead of
        // handing back a raw fd number the caller does not own.
        self.descriptor
            .take()
            .expect("live udp socket must own its descriptor")
            .into_raw_fd()
            .expect("failed to transfer socket descriptor")
    }
}

impl Drop for AsyncUdpSocket {
    fn drop(&mut self) {
        if let Some(descriptor) = self.descriptor.as_ref() {
            system::net::release_fd(descriptor.as_raw_fd());
        }
    }
}

#[doc(hidden)]
pub fn socket_addr_to_storage(addr: &SocketAddr) -> libc::sockaddr_storage {
    // SAFETY: sockaddr_storage is a plain C storage type; it is immediately
    // overwritten with the matching sockaddr_in/sockaddr_in6 below.
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match addr {
        SocketAddr::V4(a) => {
            let sin = libc::sockaddr_in {
                #[cfg(target_os = "macos")]
                sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
                sin_family: libc::AF_INET as _,
                sin_port: a.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(*a.ip()).to_be(),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: storage is large/aligned enough for sockaddr_in.
            unsafe {
                std::ptr::write(&mut storage as *mut _ as *mut libc::sockaddr_in, sin);
            }
        }
        SocketAddr::V6(a) => {
            let sin6 = libc::sockaddr_in6 {
                #[cfg(target_os = "macos")]
                sin6_len: std::mem::size_of::<libc::sockaddr_in6>() as u8,
                sin6_family: libc::AF_INET6 as _,
                sin6_port: a.port().to_be(),
                sin6_flowinfo: a.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: a.ip().octets(),
                },
                sin6_scope_id: a.scope_id(),
            };
            // SAFETY: storage is large/aligned enough for sockaddr_in6.
            unsafe {
                std::ptr::write(&mut storage as *mut _ as *mut libc::sockaddr_in6, sin6);
            }
        }
    }
    storage
}

#[doc(hidden)]
pub fn socket_addr_len(addr: &SocketAddr) -> libc::socklen_t {
    match addr {
        SocketAddr::V4(_) => std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        SocketAddr::V6(_) => std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
    }
}

#[inline]
fn is_wouldblock(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::WouldBlock
        || err.raw_os_error() == Some(libc::EAGAIN)
        || err.raw_os_error() == Some(libc::EWOULDBLOCK)
}

#[inline]
fn is_transient_accept_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    ) || matches!(
        err.raw_os_error(),
        Some(libc::ECONNABORTED) | Some(libc::ECONNRESET) | Some(libc::EINTR) | Some(libc::EPROTO)
    )
}

#[inline]
fn accepted_stream_was_aborted(stream: &TcpStream) -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `stream` owns a live socket fd; the 256-byte buffer holds
        // `struct tcp_info` (176 bytes at the libc version in use) and the
        // length word starts at its size.
        let mut tcp_info = [0_u8; 256];
        let mut tcp_info_len = tcp_info.len() as libc::socklen_t;
        // SAFETY: `stream` owns a live socket fd, `tcp_info` is a
        // writable 256-byte buffer at least `struct tcp_info` size,
        // and `tcp_info_len` is its valid length word for the call.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                tcp_info.as_mut_ptr().cast(),
                &mut tcp_info_len,
            )
        };
        // `tcpi_state` is the first byte of `struct tcp_info`. Only
        // `TCP_CLOSE` (7, <linux/tcp.h>; libc does not export the TCP_*
        // state constants) marks a connection the peer has already reset: a
        // FIN-closed connection sits in `TCP_CLOSE_WAIT` with its buffered
        // data still readable, and discarding it would lose that data.
        rc == 0 && tcp_info_len >= 1 && tcp_info[0] == 7 /* TCP_CLOSE */
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
        false
    }
}

#[inline]
fn is_transient_stream_setup_error(err: &io::Error) -> bool {
    is_transient_accept_error(err)
        || matches!(
            err.kind(),
            io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe | io::ErrorKind::InvalidInput
        )
        || matches!(
            err.raw_os_error(),
            Some(libc::EINVAL)
                | Some(libc::ENOTCONN)
                | Some(libc::EPIPE)
                | Some(libc::ECONNRESET)
                | Some(libc::ECONNABORTED)
        )
}

/// Termination results a multishot arm may post that must NOT fail
/// `read_rent`: the kernel stops the arm with `-ENOBUFS` when the provided
/// buffer ring is exhausted (`REQ_F_BL_EMPTY`, io_uring/kbuf.c buffer
/// selection) and a retried receive can resurface as `-EAGAIN` (same errno
/// value as `EWOULDBLOCK`). Both are backpressure, not stream errors: every
/// queued chunk was already consumed by the time the marker is reached, so
/// the ring is full again and the next loop pass simply re-arms.
#[inline]
fn is_multishot_starvation(err: &crate::io::IoError) -> bool {
    matches!(err, crate::io::IoError::Io(io_err) if matches!(
        io_err.raw_os_error(),
        Some(libc::EAGAIN) | Some(libc::ENOBUFS)
    ))
}

#[inline]
fn try_read_uninit(fd: RawFd, dst: *mut u8, len: usize) -> io::Result<usize> {
    loop {
        // SAFETY: `dst` names a writable region of `len` bytes owned by the
        // caller's buffer for the duration of this synchronous nonblocking
        // syscall; the kernel only writes the range. A raw pointer is
        // required, not `&mut [u8]`: rent buffers may carry uninitialized
        // tails (`Buffer::new_uninitialized`), and forming a `&mut [u8]`
        // over uninitialized memory is undefined behavior regardless of
        // what the syscall does with it.
        let n = unsafe { libc::read(fd, dst as *mut libc::c_void, len as libc::size_t) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[inline]
fn try_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // `buf` is a live mutable slice, so its bytes are initialized and a
    // pointer/length pair describes it exactly.
    try_read_uninit(fd, buf.as_mut_ptr(), buf.len())
}

#[inline]
fn try_read_vectored(fd: RawFd, bufs: &mut [std::io::IoSliceMut<'_>]) -> io::Result<usize> {
    if bufs.is_empty() {
        return Ok(0);
    }
    loop {
        match bufs.len() {
            1 => return try_read(fd, &mut bufs[0]),
            2 => {
                let iovecs = [
                    libc::iovec {
                        iov_base: bufs[0].as_mut_ptr() as *mut libc::c_void,
                        iov_len: bufs[0].len() as libc::size_t,
                    },
                    libc::iovec {
                        iov_base: bufs[1].as_mut_ptr() as *mut libc::c_void,
                        iov_len: bufs[1].len() as libc::size_t,
                    },
                ];
                // SAFETY: `iovecs` contains writable buffers derived from the
                // caller's mutable slices and remains valid for this syscall.
                let n = unsafe { libc::readv(fd, iovecs.as_ptr(), iovecs.len() as libc::c_int) };
                if n >= 0 {
                    return Ok(n as usize);
                }
            }
            _ => {
                let mut iovecs: SmallVec<[libc::iovec; 4]> = SmallVec::new();
                for buf in bufs.iter_mut() {
                    iovecs.push(libc::iovec {
                        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
                        iov_len: buf.len() as libc::size_t,
                    });
                }
                // SAFETY: `iovecs` contains writable buffers derived from the
                // caller's mutable slices and remains valid for this syscall.
                let n = unsafe { libc::readv(fd, iovecs.as_ptr(), iovecs.len() as libc::c_int) };
                if n >= 0 {
                    return Ok(n as usize);
                }
            }
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[inline]
#[doc(hidden)]
pub fn try_write(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    loop {
        // SAFETY: `buf` points to a valid readable slice for the duration of
        // this synchronous nonblocking syscall.
        let n = unsafe {
            #[cfg(target_os = "linux")]
            {
                libc::send(
                    fd,
                    buf.as_ptr() as *const libc::c_void,
                    buf.len() as libc::size_t,
                    libc::MSG_NOSIGNAL,
                )
            }
            #[cfg(not(target_os = "linux"))]
            {
                libc::write(
                    fd,
                    buf.as_ptr() as *const libc::c_void,
                    buf.len() as libc::size_t,
                )
            }
        };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[inline]
fn try_writev_once(fd: RawFd, iovecs: &[libc::iovec]) -> isize {
    // SAFETY: `iovecs` points to caller-owned readable slices that remain valid
    // for this synchronous syscall, and the message header is initialized below.
    unsafe {
        #[cfg(target_os = "linux")]
        {
            let mut message: libc::msghdr = std::mem::zeroed();
            message.msg_iov = iovecs.as_ptr() as *mut libc::iovec;
            message.msg_iovlen = iovecs.len() as _;
            libc::sendmsg(fd, &message, libc::MSG_NOSIGNAL)
        }
        #[cfg(not(target_os = "linux"))]
        {
            libc::writev(fd, iovecs.as_ptr(), iovecs.len() as libc::c_int)
        }
    }
}

#[inline]
#[doc(hidden)]
pub fn try_write_vectored(fd: RawFd, bufs: &[std::io::IoSlice<'_>]) -> io::Result<usize> {
    if bufs.is_empty() {
        return Ok(0);
    }
    loop {
        match bufs.len() {
            1 => return try_write(fd, bufs[0].as_ref()),
            2 => {
                let iovecs = [
                    libc::iovec {
                        iov_base: bufs[0].as_ptr() as *mut libc::c_void,
                        iov_len: bufs[0].len() as libc::size_t,
                    },
                    libc::iovec {
                        iov_base: bufs[1].as_ptr() as *mut libc::c_void,
                        iov_len: bufs[1].len() as libc::size_t,
                    },
                ];
                let n = try_writev_once(fd, &iovecs);
                if n >= 0 {
                    return Ok(n as usize);
                }
            }
            _ => {
                let mut iovecs: SmallVec<[libc::iovec; 4]> = SmallVec::new();
                for buf in bufs {
                    iovecs.push(libc::iovec {
                        iov_base: buf.as_ptr() as *mut libc::c_void,
                        iov_len: buf.len() as libc::size_t,
                    });
                }
                let n = try_writev_once(fd, &iovecs);
                if n >= 0 {
                    return Ok(n as usize);
                }
            }
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(test)]
mod locality_contract_tests {
    use super::AsyncTcpStream;

    static_assertions::assert_not_impl_any!(AsyncTcpStream: Send, Sync);
}
