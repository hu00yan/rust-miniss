use crate::cpu::{current_core_id, current_task_id, with_io_state};
use crate::io::IoToken;
#[cfg(not(target_os = "macos"))]
use crate::io::{arm_readiness_reserved, ReadinessArm, RetirementReservation};
use crate::multicore::{current_core_handle, CoreHandle, MultiCoreRuntime};
use crate::timer::SleepFuture;
use libc;
use quinn::udp::{RecvMeta, Transmit, UdpSockRef};
use quinn::{AsyncTimer, AsyncUdpSocket, Runtime as QuinnRuntimeTrait, UdpPoller};
use std::fmt;
use std::future::Future;
use std::io::{self, IoSliceMut};
use std::net::UdpSocket;
use std::os::unix::io::AsRawFd;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, OnceLock,
};
use std::task::{Context, Poll};
#[cfg(target_os = "macos")]
use std::time::Duration;
use std::time::Instant;

pub mod acceptor;
pub mod profile;
pub mod shutdown;
pub mod stats;

pub use acceptor::{AcceptDecision, AcceptorCounters, QuicAcceptor, QuicLimits};
pub use profile::{recommended_transport_config, QuicSocketBuffers};

#[derive(Clone)]
pub struct MinissQuicRuntime {
    runtime: Arc<MultiCoreRuntime>,
    socket_buffers: QuicSocketBuffers,
}

impl MinissQuicRuntime {
    pub fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self {
            runtime,
            socket_buffers: QuicSocketBuffers::default(),
        }
    }

    /// A5: configure the per-endpoint socket buffers instead of the 4 MiB
    /// per-direction default.
    pub fn with_socket_buffers(
        runtime: Arc<MultiCoreRuntime>,
        socket_buffers: QuicSocketBuffers,
    ) -> Self {
        Self {
            runtime,
            socket_buffers,
        }
    }

    pub fn runtime(&self) -> &Arc<MultiCoreRuntime> {
        &self.runtime
    }
}

impl fmt::Debug for MinissQuicRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MinissQuicRuntime").finish_non_exhaustive()
    }
}

impl QuinnRuntimeTrait for MinissQuicRuntime {
    fn new_timer(&self, i: Instant) -> Pin<Box<dyn AsyncTimer>> {
        Box::pin(MinissSleep::new(i))
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        if current_core_id().is_some() {
            if let Err(error) = self.runtime.spawn_local(future) {
                // Quinn's Runtime::spawn cannot return an admission result.
                // Runtime shutdown is allowed to race with Quinn dropping a
                // driver, so a rejected background task must not panic here.
                tracing::error!("quinn local background task admission failed: {error}");
            }
        } else if let Err(error) = self.runtime.spawn_detached(future) {
            // Quinn's Runtime::spawn cannot return an admission result.
            // Make bounded backpressure visible and let Quinn observe the
            // resulting driver loss instead of panicking the process.
            tracing::error!("quinn background task admission failed: {error}");
        }
    }

    fn wrap_udp_socket(&self, socket: UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        Ok(Arc::new(MinissUdpSocket::new(socket, self.socket_buffers)?))
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[derive(Debug)]
struct MinissSleep {
    inner: SleepFuture,
}

impl MinissSleep {
    fn new(deadline: Instant) -> Self {
        Self {
            inner: SleepFuture::new(deadline.saturating_duration_since(Instant::now())),
        }
    }
}

impl Future for MinissSleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `MinissSleep` only contains an inner future; replacing the
        // field is handled in `reset` and does not rely on self-references.
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll(cx)
    }
}

impl AsyncTimer for MinissSleep {
    fn reset(self: Pin<&mut Self>, deadline: Instant) {
        // SAFETY: `MinissSleep` does not self-reference; replacing the inner
        // sleep future is safe because callers hold `Pin<&mut Self>`.
        let this = self.get_mut();
        this.inner = SleepFuture::new(deadline.saturating_duration_since(Instant::now()));
    }

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        Future::poll(self, cx)
    }
}

#[derive(Debug)]
pub struct MinissUdpSocket {
    inner: UdpSocket,
    state: quinn::udp::UdpSocketState,
    /// The receive readiness arm's token, stored as an atomic rather than as a
    /// [`ReadinessArm`] guard.
    ///
    /// This arm deliberately does **not** use the readiness-arm guard: quinn's
    /// `AsyncUdpSocket::poll_recv` takes `&self` on a `Send + Sync` shared
    /// socket, so a linear guard has no lock-free home here. Storing it behind a
    /// `Mutex`/`RwLock` would put a lock on the data-plane hot path (AGENTS.md
    /// MUST NOT #1), and a `RefCell`/`Cell` would make the socket non-`Sync` and
    /// break the trait. The token is therefore paired by hand in exactly two
    /// places — `poll_recv` (completion take) and `Drop` (retirement) — and the
    /// retirement uses a pre-reserved slot on the unified owner mailbox so a
    /// foreign-thread drop cannot be lost to ordinary message pressure. The
    /// writable arm in `MinissUdpPoller` *does* fit the guard (it has `&mut self`
    /// access) and is migrated.
    recv_token: AtomicU64,
    retirement_reserved: AtomicBool,
    owner_core: AtomicUsize,
    /// The owning shard's inbox, captured when ownership is claimed - which
    /// happens on that shard. `Drop` needs it when the last reference is
    /// released somewhere else.
    owner_shard: OnceLock<CoreHandle>,
}

const UNOWNED_CORE: usize = usize::MAX;

/// Record the shard that owns `slot` when it is first claimed, so that a later
/// drop from another thread still knows where a pending operation must be
/// retired.
fn capture_shard(slot: &OnceLock<CoreHandle>) {
    if slot.get().is_none() {
        if let Some(handle) = current_core_handle() {
            let _ = slot.set(handle);
        }
    }
}

/// Reserve bounded capacity before submitting each QUIC I/O token. The owner
/// shard's unified mailbox reservation can then accept exactly one cross-thread
/// cancel for every admitted token, even when ordinary posts are saturated.
fn reserve_retirement(owner_shard: &OnceLock<CoreHandle>) -> io::Result<CoreHandle> {
    let handle = owner_shard
        .get()
        .cloned()
        .ok_or_else(|| io::Error::other("QUIC owner shard was not captured"))?;
    if !handle.reserve_io_retirement() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "QUIC pending-operation retirement capacity is full",
        ));
    }
    Ok(handle)
}

/// Reserve a retirement slot for an arm that the guard will own.
///
/// Same admission control as [`reserve_retirement`], but the reservation is
/// handed to [`arm_readiness_reserved`] so the guard — not this module — owns
/// the release. The poller's writable arm is the one QUIC registration that
/// fits the guard shape: it is a one-shot readiness poll owned by a value with
/// `&mut self` access, so the linear guard can live in a plain field.
#[cfg(not(target_os = "macos"))]
fn reserve_arm_retirement(owner_shard: &OnceLock<CoreHandle>) -> io::Result<RetirementReservation> {
    let handle = owner_shard
        .get()
        .cloned()
        .ok_or_else(|| io::Error::other("QUIC owner shard was not captured"))?;
    RetirementReservation::reserve(handle).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "QUIC pending-operation retirement capacity is full",
        )
    })
}

fn release_retirement(owner_shard: &OnceLock<CoreHandle>, reserved: &AtomicBool) {
    if reserved.swap(false, Ordering::AcqRel) {
        if let Some(handle) = owner_shard.get() {
            handle.release_io_retirement();
        }
    }
}

/// Retire `token` on the shard that owns it. Each successful QUIC operation
/// already owns a mailbox slot reservation, so cross-shard drop never blocks
/// and never competes with ordinary mailbox traffic.
fn retire_token(owner_shard: &OnceLock<CoreHandle>, reserved: &AtomicBool, token: IoToken) {
    if let Some(handle) = owner_shard.get() {
        if reserved.swap(false, Ordering::AcqRel) {
            // A full mailbox would violate the admission reservation invariant:
            // held reservations cannot outnumber the mailbox slots they own.
            assert!(
                handle.retire_io_token(token),
                "reserved QUIC retirement slot was unavailable"
            );
        }
    }
}

impl MinissUdpSocket {
    #[doc(hidden)]
    pub fn new(socket: UdpSocket, buffers: QuicSocketBuffers) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        for (option, size) in [
            (libc::SO_SNDBUF, buffers.send_bytes),
            (libc::SO_RCVBUF, buffers.recv_bytes),
        ] {
            // SAFETY: the descriptor belongs to `socket`, and `size` remains
            // valid for the duration of the synchronous setsockopt call.
            let result = unsafe {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    libc::SOL_SOCKET,
                    option,
                    &size as *const _ as *const libc::c_void,
                    std::mem::size_of_val(&size) as libc::socklen_t,
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let state = quinn::udp::UdpSocketState::new((&socket).into())?;
        Ok(Self {
            inner: socket,
            state,
            recv_token: AtomicU64::new(0),
            retirement_reserved: AtomicBool::new(false),
            owner_core: AtomicUsize::new(UNOWNED_CORE),
            owner_shard: OnceLock::new(),
        })
    }

    fn load_recv_token(&self) -> Option<IoToken> {
        let id = self.recv_token.load(Ordering::Acquire);
        if id == 0 {
            None
        } else {
            Some(IoToken::from_id(id))
        }
    }

    fn store_recv_token(&self, token: IoToken) {
        self.recv_token.store(token.id(), Ordering::Release);
    }

    fn clear_recv_token(&self, token: IoToken) -> bool {
        self.recv_token
            .compare_exchange(token.id(), 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    #[doc(hidden)]
    pub fn ensure_owner(&self) -> io::Result<()> {
        let core = current_core_id()
            .ok_or_else(|| io::Error::other("QUIC I/O requires a miniss worker shard"))?;
        match self.owner_core.compare_exchange(
            UNOWNED_CORE,
            core,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(owner) if owner == core => {}
            Err(owner) => {
                return Err(io::Error::other(format!(
                    "QUIC socket owned by shard {owner}, polled from shard {core}"
                )))
            }
        }
        capture_shard(&self.owner_shard);
        Ok(())
    }
}

impl Drop for MinissUdpSocket {
    fn drop(&mut self) {
        let owner = self.owner_core.load(Ordering::Acquire);
        let Some(token) = self.load_recv_token() else {
            return;
        };
        if current_core_id() == Some(owner) {
            // SAFETY: the `owner` check puts us on the owning shard, and
            // `token` is this socket's own live recv token.
            with_io_state(|state| unsafe {
                state.cancel_and_discard(token);
            });
            release_retirement(&self.owner_shard, &self.retirement_reserved);
            return;
        }
        retire_token(&self.owner_shard, &self.retirement_reserved, token);
    }
}

impl AsyncUdpSocket for MinissUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(MinissUdpPoller::new(self))
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.ensure_owner()?;
        self.state.try_send(UdpSockRef::from(&self.inner), transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if let Err(err) = self.ensure_owner() {
            return Poll::Ready(Err(err));
        }
        with_io_state(|state| {
            if let Some(token) = self.load_recv_token() {
                // Fused completions are delivered through the owner completion
                // slot before the task is polled. Consume that slot first;
                // falling back to the shared completion table covers backends
                // which publish completion records there.
                // SAFETY: `state` is this thread's own shard; `token` is this socket's
                // live in-flight token, so the owner-completion slot is ours to take.
                if let Some(result) = unsafe { state.take_owner_completion(token) }
                    // SAFETY: same live shard-local token; this is the shared-table fallback.
                    .or_else(|| unsafe { state.take_completed(token) })
                {
                    if self.clear_recv_token(token) {
                        release_retirement(&self.owner_shard, &self.retirement_reserved);
                    }
                    match result {
                        Ok(_) => {}
                        Err(err) => return Poll::Ready(Err(err.into())),
                    }
                } else {
                    // SAFETY: `store_waker_and_pending_task` needs a live token owned by this
                    // `CpuIoState`; `token` was just read above, on the owning thread.
                    unsafe {
                        state.store_waker_and_pending_task(token, cx.waker(), current_task_id());
                    }
                    return Poll::Pending;
                }
            }

            match self.state.recv(UdpSockRef::from(&self.inner), bufs, meta) {
                Ok(n) => Poll::Ready(Ok(n)),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    let op = crate::io::Op::PollAdd {
                        fd: self.inner.as_raw_fd(),
                        events: libc::POLLIN as u32,
                        multishot: false,
                    };
                    let reservation = match reserve_retirement(&self.owner_shard) {
                        Ok(handle) => handle,
                        Err(error) => return Poll::Ready(Err(error)),
                    };
                    let token = match state.io_backend.submit(op) {
                        Ok(token) => token,
                        Err(error) => {
                            reservation.release_io_retirement();
                            return Poll::Ready(Err(error.into()));
                        }
                    };
                    self.retirement_reserved.store(true, Ordering::Release);
                    self.store_recv_token(token);
                    // SAFETY: `token` was just returned by `submit` on this same shard and
                    // has no completion yet, so no slot reuse can race the store.
                    unsafe {
                        state.store_waker_and_pending_task(token, cx.waker(), current_task_id());
                    }
                    state.io_backend.flush();
                    Poll::Pending
                }
                Err(err) => Poll::Ready(Err(err)),
            }
        })
    }

    fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.state.max_gso_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.state.gro_segments()
    }

    fn may_fragment(&self) -> bool {
        self.state.may_fragment()
    }
}

#[derive(Debug)]
#[doc(hidden)]
pub struct MinissUdpPoller {
    socket: Arc<MinissUdpSocket>,
    /// The writable readiness arm, owned by the guard.
    ///
    /// This is the one QUIC registration that fits the readiness-arm guard: the
    /// poller is polled through `Pin<&mut Self>` and dropped through `&mut self`,
    /// so a linear guard can live in a plain field with no lock. The guard's
    /// `Drop` replaces the hand-written cancel/route pair, and its `Future`
    /// replaces the hand-written completion-take/store-waker pair. The socket's
    /// receive arm is deliberately *not* migrated: `poll_recv` takes `&self` on a
    /// `Send + Sync` shared socket, so a linear guard has no lock-free home there
    /// (see the note on `MinissUdpSocket::recv_token`).
    #[cfg(not(target_os = "macos"))]
    arm: Option<ReadinessArm>,
    #[cfg(target_os = "macos")]
    retry_timer: Option<MinissSleep>,
    owner_core: AtomicUsize,
    /// The owning shard's inbox; see `MinissUdpSocket::owner_shard`.
    owner_shard: OnceLock<CoreHandle>,
}

impl MinissUdpPoller {
    #[doc(hidden)]
    pub fn new(socket: Arc<MinissUdpSocket>) -> Self {
        Self {
            socket,
            #[cfg(not(target_os = "macos"))]
            arm: None,
            #[cfg(target_os = "macos")]
            retry_timer: None,
            owner_core: AtomicUsize::new(UNOWNED_CORE),
            owner_shard: OnceLock::new(),
        }
    }

    #[doc(hidden)]
    pub fn ensure_owner(&self) -> io::Result<()> {
        let core = current_core_id()
            .ok_or_else(|| io::Error::other("QUIC I/O requires a miniss worker shard"))?;
        match self.owner_core.compare_exchange(
            UNOWNED_CORE,
            core,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(owner) if owner == core => {}
            Err(owner) => {
                return Err(io::Error::other(format!(
                    "QUIC poller owned by shard {owner}, polled from shard {core}"
                )))
            }
        }
        capture_shard(&self.owner_shard);
        Ok(())
    }
}

// No `Drop` impl: the writable arm's guard owns retirement. Dropping the poller
// drops `arm`, whose `Drop` retires the registration in place on the owning
// shard or hands it to its pre-reserved slot on the unified owner mailbox from
// another thread — the same two routes the hand-written `Drop` used, now with no
// pairing to forget.

impl UdpPoller for MinissUdpPoller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Err(err) = self.socket.ensure_owner() {
            return Poll::Ready(Err(err));
        }
        if let Err(err) = self.ensure_owner() {
            return Poll::Ready(Err(err));
        }
        // macOS/kqueue does not reliably deliver EVFILT_WRITE readiness for
        // UDP sockets. Datagram sends are normally immediately writable; let
        // Quinn attempt the send and handle an actual WouldBlock itself.
        #[cfg(target_os = "macos")]
        {
            let this = self.get_mut();
            let mut poll_fd = libc::pollfd {
                fd: this.socket.inner.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // UDP write filters are not reliable through mio/kqueue on macOS,
            // but a zero-timeout poll accurately samples send-buffer pressure.
            // SAFETY: `poll_fd` is a live local `libc::pollfd` and the socket owns the descriptor.
            let ready = unsafe { libc::poll(&mut poll_fd, 1, 0) };
            if ready < 0 {
                return Poll::Ready(Err(io::Error::last_os_error()));
            }
            if (poll_fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "macOS UDP socket reported a write readiness error",
                )));
            }
            if ready > 0 && (poll_fd.revents & libc::POLLOUT) != 0 {
                this.retry_timer = None;
                Poll::Ready(Ok(()))
            } else {
                let timer = this.retry_timer.get_or_insert_with(|| {
                    MinissSleep::new(Instant::now() + Duration::from_millis(1))
                });
                match Future::poll(Pin::new(timer), cx) {
                    Poll::Ready(()) => {
                        this.retry_timer = None;
                        Poll::Ready(Ok(()))
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let this = self.get_mut();
            // The guard owns the arm: its `Future` is the completion consumer and
            // its `Drop` is the retirement path. Polling it here is the whole
            // hand-written take-completion / store-waker pair, and dropping the
            // poller drops the arm, which retires it in place or hands it to its
            // pre-reserved slot on the unified owner mailbox.
            if this.arm.is_some() {
                let polled = {
                    let arm = this.arm.as_mut().expect("checked above");
                    Future::poll(Pin::new(arm), cx)
                };
                return match polled {
                    Poll::Ready(result) => {
                        // The guard consumed the completion (or reported an
                        // error); dropping the released arm is a no-op.
                        this.arm = None;
                        match result {
                            Ok(_) => Poll::Ready(Ok(())),
                            Err(err) => Poll::Ready(Err(err.into())),
                        }
                    }
                    Poll::Pending => Poll::Pending,
                };
            }

            // Fast path: a UDP socket with send-buffer room is writable *now*,
            // so sample it synchronously before arming a readiness op (the
            // same zero-timeout poll the macOS branch above uses; there the
            // filter is unreliable, here the point is to avoid a kernel round
            // trip). A freshly armed `ReadinessArm` cannot be polled to
            // completion in the same call (its CQE is only delivered by the
            // event loop's next drain), so without this check the first
            // `poll_writable` of every fresh poller — and therefore the
            // handshake-completing flight right after a client's `Connected`
            // event — would return Pending and be deferred to the next turn.
            // Quinn wakes the application (`Connected`) in the same poll that
            // buffered that transmit, so an application that rebinds the
            // endpoint as soon as `connect()` returns (`tests/quinn_h3.rs`)
            // could move the in-flight handshake packet to a new source port;
            // the peer (still handshaking) discards packets from an unexpected
            // remote address (quinn-proto `handle_packet`), stalling the
            // handshake until the bound expires (finding 2026-12-13).
            let mut poll_fd = libc::pollfd {
                fd: this.socket.inner.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: `poll_fd` is a live local `libc::pollfd` and the socket
            // owns the descriptor; a zero timeout cannot block.
            let ready = unsafe { libc::poll(&mut poll_fd, 1, 0) };
            if ready < 0 {
                return Poll::Ready(Err(io::Error::last_os_error()));
            }
            if (poll_fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "UDP socket reported a write readiness error",
                )));
            }
            if ready > 0 && (poll_fd.revents & libc::POLLOUT) != 0 {
                return Poll::Ready(Ok(()));
            }

            let reservation = match reserve_arm_retirement(&this.owner_shard) {
                Ok(reservation) => reservation,
                Err(error) => return Poll::Ready(Err(error)),
            };
            let fd = this.socket.inner.as_raw_fd();
            let mut arm = match with_io_state(|state| {
                arm_readiness_reserved(state, fd, libc::POLLOUT as u32, reservation)
            }) {
                Ok(arm) => arm,
                Err(error) => return Poll::Ready(Err(error.into())),
            };
            with_io_state(|state| state.io_backend.flush());
            // Store the waker now, exactly as the hand-written path did after
            // submit. The first poll may also observe an already-terminal
            // registration; that is a valid `poll_writable` outcome and the guard
            // consumes it exactly once.
            let first = Future::poll(Pin::new(&mut arm), cx);
            match first {
                Poll::Pending => {
                    this.arm = Some(arm);
                    Poll::Pending
                }
                Poll::Ready(result) => {
                    // `arm` is already released; dropping it is a no-op.
                    drop(arm);
                    match result {
                        Ok(_) => Poll::Ready(Ok(())),
                        Err(err) => Poll::Ready(Err(err.into())),
                    }
                }
            }
        }
    }
}
