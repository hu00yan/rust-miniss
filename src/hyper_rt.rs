//! Hyper runtime adapter: the executor, the timer, and the HTTP/2 **handshake
//! seam**.
//!
//! # Why the handshake seam exists (findings #69 / #70)
//!
//! Hyper's h2 client `handshake(..)` returns as soon as *our* connection preface
//! has been flushed; the peer's SETTINGS frame — the other half of the handshake
//! (RFC 9113 §3.4) — arrives later. Hyper exposes no "handshake completed" hook on
//! either side (`SendRequest::poll_ready` is a closed-channel check, and the
//! server `Connection` has no handshake observation point), so:
//!
//! - a client could report `Ok` for a peer that never spoke HTTP/2, and
//! - a server had no way to bound a connection that stopped mid-preface.
//!
//! Both defects are the same missing signal, so this module owns one seam for it:
//! [`gate_http2_handshake`] wraps the byte stream handed to the h2 state machine,
//! validates the mandatory first frame, and publishes the verdict through a
//! shard-local [`HandshakeGate`]. [`HandshakeGate::completed`] is the client's
//! "the peer really is an HTTP/2 endpoint" await; [`handshake_deadline_expired`]
//! is the server's bounded handshake watchdog.
//!
//! # Architecture audit
//!
//! The gate holds only shard-local `Rc`/`Cell`/`RefCell` state: no lock, no
//! atomic, no cross-core message, no runtime creation, no blocking call. It is
//! `!Send` on purpose — the connection it observes is shard-affine, so the
//! verdict can only be read on the shard that polls it. Steady state (after the
//! verdict) is a straight delegation to the wrapped stream, so the request path
//! keeps the exact byte traffic of the plain socket.

use crate::multicore::MultiCoreRuntime;
use crate::timer::SleepFuture;
use hyper::rt::{Executor, Read as HyperRead, ReadBufCursor, Sleep, Timer, Write as HyperWrite};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// The client connection preface every HTTP/2 client sends first
/// (RFC 9113 §3.4).
const CLIENT_CONNECTION_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Every HTTP/2 frame starts with a 9-byte header: 24-bit length, type, flags,
/// 31-bit stream id.
const FRAME_HEADER_LEN: usize = 9;

/// The SETTINGS frame type — the one frame each side must send first.
const FRAME_TYPE_SETTINGS: u8 = 0x4;

/// Maximum frame length a peer may declare in its first frame header
/// (RFC 9113 §4.2: 2^14 unless a different SETTINGS_MAX_FRAME_SIZE was
/// negotiated, which nobody can have negotiated in the first frame).
const DEFAULT_MAX_FRAME_LEN: u32 = 16_384;

/// How long a **server-side** HTTP/2 handshake may stay unfinished.
///
/// This bounds the phase Hyper's keep-alive settings cannot reach: keep-alive
/// PINGs only start once the handshake completed, so a connection that stops
/// mid-preface (a slow-loris) otherwise holds its task and descriptor forever
/// (findings #70).
///
/// It is deliberately *not* an idle timeout: [`handshake_deadline_expired`] stops
/// firing as soon as the peer's SETTINGS frame is seen, so an established but
/// idle connection is governed by the keep-alive settings instead.
pub const DEFAULT_HTTP2_HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);

/// Which side of the connection the gate is observing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeRole {
    /// We are the server: the peer must send the 24-byte client preface and then
    /// a SETTINGS frame as the first frame.
    Server,
    /// We are the client: the peer must send a SETTINGS frame as its first
    /// frame.
    Client,
}

impl HandshakeRole {
    /// Leading bytes the role needs before a verdict is possible.
    const fn required_bytes(self) -> usize {
        match self {
            Self::Server => CLIENT_CONNECTION_PREFACE.len() + FRAME_HEADER_LEN,
            Self::Client => FRAME_HEADER_LEN,
        }
    }
}

/// The gate's verdict about the peer's mandatory first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pending,
    Established,
    Rejected,
}

/// Why the peer failed the HTTP/2 handshake check.
///
/// Carries the concrete cause (what arrived instead of the required frame), so a
/// user-facing error can name it instead of reporting a generic transport
/// failure later (findings #69 / UX-2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeRejected {
    detail: String,
}

impl HandshakeRejected {
    /// The concrete cause, as a message suitable for an error chain.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for HandshakeRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for HandshakeRejected {}

/// Shared verdict state between the gated stream and its observers.
///
/// Shard-local on purpose: `Rc`/`Cell`/`RefCell`, so the value never needs a
/// lock, an atomic or a cross-core message (AGENTS.md MUST #3/#6).
#[derive(Debug)]
struct GateState {
    role: HandshakeRole,
    verdict: Cell<Verdict>,
    detail: RefCell<String>,
    /// Waker of the task awaiting [`HandshakeGate::completed`] — never a read
    /// waker: the socket's readiness waker lives in the I/O provider.
    waiter: RefCell<Option<Waker>>,
}

impl GateState {
    fn new(role: HandshakeRole) -> Self {
        Self {
            role,
            verdict: Cell::new(Verdict::Pending),
            detail: RefCell::new(String::new()),
            waiter: RefCell::new(None),
        }
    }

    fn settle(&self, verdict: Verdict, detail: String) {
        if self.verdict.get() != Verdict::Pending {
            return;
        }
        debug_assert_ne!(verdict, Verdict::Pending);
        *self.detail.borrow_mut() = detail;
        self.verdict.set(verdict);
        // Take before waking: `wake` may re-enter a `completed()` poll.
        let waiter = self.waiter.borrow_mut().take();
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    /// Feed the peer's leading bytes to the role's check.
    fn observe(&self, seen: &[u8]) {
        if self.verdict.get() != Verdict::Pending {
            return;
        }
        if seen.len() < self.role.required_bytes() {
            return;
        }
        match self.role {
            HandshakeRole::Server => {
                if &seen[..CLIENT_CONNECTION_PREFACE.len()] != CLIENT_CONNECTION_PREFACE {
                    self.settle(
                        Verdict::Rejected,
                        format!(
                            "peer did not send the HTTP/2 client connection preface (got {:?})",
                            String::from_utf8_lossy(&seen[..CLIENT_CONNECTION_PREFACE.len()])
                        ),
                    );
                    return;
                }
                self.check_settings_frame(&seen[CLIENT_CONNECTION_PREFACE.len()..]);
            }
            HandshakeRole::Client => self.check_settings_frame(seen),
        }
    }

    /// Validate a 9-byte frame header as the peer's initial SETTINGS frame.
    fn check_settings_frame(&self, header: &[u8]) {
        let length = u32::from_be_bytes([0, header[0], header[1], header[2]]);
        let frame_type = header[3];
        let stream_id =
            u32::from_be_bytes([header[5] & 0x7f, header[6], header[7], header[8]]) & 0x7fff_ffff;
        if frame_type != FRAME_TYPE_SETTINGS {
            self.settle(
                Verdict::Rejected,
                format!("peer's first frame is type 0x{frame_type:02x}, expected SETTINGS (0x04)"),
            );
            return;
        }
        if stream_id != 0 {
            self.settle(
                Verdict::Rejected,
                format!("peer's first SETTINGS frame is on stream {stream_id}, expected 0"),
            );
            return;
        }
        if length > DEFAULT_MAX_FRAME_LEN {
            self.settle(
                Verdict::Rejected,
                format!(
                    "peer's first SETTINGS frame declares {length} bytes, over the \
                     {DEFAULT_MAX_FRAME_LEN}-byte default frame size"
                ),
            );
            return;
        }
        self.settle(Verdict::Established, String::new());
    }
}

/// A shard-local handle to the handshake verdict of one HTTP/2 connection.
///
/// Obtained from [`gate_http2_handshake`]. Reading it is the only way to answer
/// "did this connection actually handshake?" with Hyper's public API, which is
/// why both the client connect path and the server accept path use it.
#[derive(Clone, Debug)]
pub struct HandshakeGate {
    state: Rc<GateState>,
}

impl HandshakeGate {
    /// Whether the peer has sent its mandatory first frame.
    pub fn is_established(&self) -> bool {
        self.state.verdict.get() == Verdict::Established
    }

    /// Whether the handshake is still unfinished (no verdict yet).
    pub fn is_pending(&self) -> bool {
        self.state.verdict.get() == Verdict::Pending
    }

    /// Wait for the peer's mandatory first frame.
    ///
    /// Resolves `Ok` once the peer proved it speaks HTTP/2, or `Err` with the
    /// concrete cause (garbage first frame, TCP error, or EOF before the
    /// handshake). Never resolves on its own if the peer stays silent: the caller
    /// wraps it in a bound (`crate::timer::timeout`), which is what makes
    /// `connect_with_timeout`'s promise honest (findings #69).
    pub async fn completed(&self) -> Result<(), HandshakeRejected> {
        std::future::poll_fn(|cx| self.poll_completed(cx)).await
    }

    fn poll_completed(&self, cx: &mut Context<'_>) -> Poll<Result<(), HandshakeRejected>> {
        match self.state.verdict.get() {
            Verdict::Established => Poll::Ready(Ok(())),
            Verdict::Rejected => Poll::Ready(Err(HandshakeRejected {
                detail: self.state.detail.borrow().clone(),
            })),
            Verdict::Pending => {
                *self.state.waiter.borrow_mut() = Some(cx.waker().clone());
                // Re-check: the verdict may have settled between the load above
                // and the waker store (both happen on this shard, so this is the
                // only ordering to guard).
                match self.state.verdict.get() {
                    Verdict::Established => Poll::Ready(Ok(())),
                    Verdict::Rejected => Poll::Ready(Err(HandshakeRejected {
                        detail: self.state.detail.borrow().clone(),
                    })),
                    Verdict::Pending => Poll::Pending,
                }
            }
        }
    }
}

/// One HTTP/2 connection's byte stream, observed until the handshake verdict.
///
/// Wraps the real stream and is byte-transparent to Hyper: before the verdict the
/// leading bytes are read into a small scratch buffer, validated, and handed on;
/// after it every read/write is a straight delegation. See [`gate_http2_handshake`].
pub struct GatedStream<S> {
    inner: S,
    state: Rc<GateState>,
    /// Peer bytes already read from the socket but not yet handed to Hyper.
    pending: Vec<u8>,
    scratch: Vec<u8>,
}

impl<S: fmt::Debug> fmt::Debug for GatedStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatedStream")
            .field("role", &self.state.role)
            .field("verdict", &self.state.verdict.get())
            .finish_non_exhaustive()
    }
}

/// Copy `bytes` into Hyper's uninitialized read buffer and advance past them.
///
/// Returns how many bytes were copied (at most the cursor's remaining capacity).
fn copy_into_cursor(bytes: &[u8], buf: &mut ReadBufCursor<'_>) -> usize {
    let n = bytes.len().min(buf.remaining());
    if n == 0 {
        return 0;
    }
    // SAFETY: `ReadBufCursor::as_mut` exposes exactly the unwritten tail as
    // `MaybeUninit<u8>` for the duration of this call; `n <= remaining`, and we
    // initialize precisely `n` bytes from `bytes`, then advance by `n` so Hyper
    // never observes uninitialized memory.
    unsafe {
        let dst = buf.as_mut();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.as_mut_ptr().cast::<u8>(), n);
        buf.advance(n);
    }
    n
}

impl<S> HyperRead for GatedStream<S>
where
    S: HyperRead + futures::io::AsyncRead + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: ReadBufCursor<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // Hand over bytes that were read but not accepted by the previous call.
        if !this.pending.is_empty() {
            let n = copy_into_cursor(&this.pending, &mut buf);
            this.pending.drain(..n);
            return Poll::Ready(Ok(()));
        }
        // Steady state: the handshake verdict is in, Hyper talks to the socket.
        if this.state.verdict.get() != Verdict::Pending {
            return HyperRead::poll_read(Pin::new(&mut this.inner), cx, buf);
        }
        // Handshake phase: read into our own buffer so the bytes can be checked.
        match futures::io::AsyncRead::poll_read(Pin::new(&mut this.inner), cx, &mut this.scratch) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => {
                this.state.settle(
                    Verdict::Rejected,
                    format!("read failed during the HTTP/2 handshake: {err}"),
                );
                Poll::Ready(Err(err))
            }
            Poll::Ready(Ok(0)) => {
                this.state.settle(
                    Verdict::Rejected,
                    "peer closed the connection before completing the HTTP/2 handshake".to_string(),
                );
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Ok(n)) => {
                this.pending.extend_from_slice(&this.scratch[..n]);
                this.state.observe(&this.pending);
                let copied = copy_into_cursor(&this.pending, &mut buf);
                this.pending.drain(..copied);
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl<S> HyperWrite for GatedStream<S>
where
    S: HyperWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
}

/// Wrap `io` in the HTTP/2 handshake gate.
///
/// Returns the stream Hyper must be handed (byte-transparent, see
/// [`GatedStream`]) and the [`HandshakeGate`] that answers "did this peer really
/// complete an HTTP/2 handshake?". `role` selects which side's mandatory first
/// frame is checked:
///
/// | role | required leading bytes |
/// |---|---|
/// | [`HandshakeRole::Server`] | client preface (24 bytes) + SETTINGS frame header (9) |
/// | [`HandshakeRole::Client`] | SETTINGS frame header (9) |
///
/// # Semantics mapping (AGENTS.md MUST #10)
///
/// | promise | miniss semantics | blocking / wait difference | pinning test |
/// |---|---|---|---|
/// | the gate never changes the byte stream | the peer's bytes are forwarded verbatim, in order; after the verdict it is a pure delegation | none — one extra buffer copy of the first <= 33 bytes | `handshake_gate_forwards_bytes_verbatim` (unit) |
/// | a non-HTTP/2 peer is rejected with a cause | first-frame validation (type/stream/size/preface) sets `Rejected` with a concrete detail | never waits: the verdict settles on the read that produced the bytes | `chaos_harness_grpc::grpc_client_connect_rejects_a_non_h2_peer_with_addr_and_cause` |
/// | an established handshake stops the deadline | `handshake_deadline_expired` resolves only while the verdict is `Pending` | pending forever after the verdict, so idle connections are never evicted by it | `chaos_harness_http::http_slow_loris_partial_preface_is_bounded` |
pub fn gate_http2_handshake<S>(io: S, role: HandshakeRole) -> (GatedStream<S>, HandshakeGate) {
    let state = Rc::new(GateState::new(role));
    (
        GatedStream {
            inner: io,
            state: state.clone(),
            pending: Vec::new(),
            scratch: vec![0u8; 512],
        },
        HandshakeGate { state },
    )
}

/// Wait out a bounded server-side HTTP/2 handshake window.
///
/// Select this future against the connection future: it resolves when `deadline`
/// elapses **while the handshake is still unfinished**, and then stays pending
/// forever, so a connection that completed its handshake is never closed by it.
/// Dropping the connection after this resolves is the eviction (findings #70); the
/// caller is responsible for logging it.
pub async fn handshake_deadline_expired(gate: &HandshakeGate, deadline: Duration) {
    crate::timer::sleep(deadline).await;
    if gate.is_pending() {
        return;
    }
    // Handshake completed (either way) inside the window: this watchdog must not
    // fire for an established connection — that is keep-alive's job.
    std::future::pending::<()>().await
}

#[derive(Clone, Debug)]
pub struct MinissHyperExecutor {
    runtime: Arc<MultiCoreRuntime>,
    // Server-internal supervision: completion ownership follows Hyper child
    // futures; closing the connection's cancel sender drops those futures.
    scope: Option<(
        tokio::sync::watch::Sender<()>,
        tokio::sync::watch::Receiver<()>,
    )>,
}

impl MinissHyperExecutor {
    pub fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self {
            runtime,
            scope: None,
        }
    }

    pub(crate) fn scoped(
        runtime: Arc<MultiCoreRuntime>,
        done: tokio::sync::watch::Sender<()>,
        cancel: tokio::sync::watch::Receiver<()>,
    ) -> Self {
        Self {
            runtime,
            scope: Some((done, cancel)),
        }
    }
}

/// Wraps a Hyper child future under a connection cancel scope: the child holds
/// the `done` sender clone for its whole lifetime (`_done`), so the server's
/// completion watch stays open until the child future is actually dropped.
/// Closing the connection's `cancel` sender drops the child at its next poll.
///
/// This is the P2 completion mechanism ("watch closes only after all server
/// futures drop"); the seam exists so the mechanism can be pinned directly —
/// see `tests::scoped_child_holds_completion_until_cancelled`.
async fn supervised_child<F>(
    scope: Option<(
        tokio::sync::watch::Sender<()>,
        tokio::sync::watch::Receiver<()>,
    )>,
    fut: F,
) where
    F: Future<Output = ()>,
{
    if let Some((done, mut cancel)) = scope {
        let _done = done;
        tokio::select! {
            biased;
            _ = cancel.changed() => {}
            _ = fut => {}
        }
    } else {
        fut.await;
    }
}

impl<F> Executor<F> for MinissHyperExecutor
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, fut: F) {
        let fut = supervised_child(self.scope.clone(), fut);
        // Called from the shard that owns the connection. Cross-core task
        // shipping is retired: `spawn_local` keeps the future shard-affine.
        if crate::cpu::current_core_id().is_some() {
            if let Err(e) = self.runtime.spawn_local(fut) {
                tracing::warn!(
                    error = %e,
                    "hyper local task admission queue exhausted; shedding load"
                );
            }
            return;
        }
        // Not on a worker shard (hyper driven from `block_on` on the main
        // thread, or from a foreign runtime such as Tokio): shipping the
        // already-built future is the adapter seam's whole job.
        // `spawn_detached` wraps it in a construction recipe and keeps the
        // bounded-inbox backpressure (queue-full still sheds load) without
        // any blocking wait.
        //
        // Architecture audit: no shared state, locks, atomics, runtime
        // creation, blocking calls, or unbounded queues added.
        if let Err(e) = self.runtime.spawn_detached(fut) {
            tracing::warn!(
                error = %e,
                "hyper background task spawn failed; shedding load"
            );
        }
    }
}

/// Executor for Hyper connection futures that hold **`!Send` I/O**.
///
/// [`MinissHyperExecutor`] implements `Executor<F>` only for `F: Send`, because
/// Hyper's *server* per-stream task (`H2Stream`) does not own the stream — only
/// the service future does. Hyper's HTTP/2 **client** connection task is
/// different: `H2ClientFuture` carries the connection I/O (`T`) inside it, so
/// with a shard-local `AsyncTcpStream` (`!Send`) the whole task is `!Send` and
/// no `Send` executor can accept it. Rust coherence forbids adding a second,
/// overlapping `Executor<F>` impl to one type, so the `!Send` case gets this
/// distinct executor rather than a relaxed `MinissHyperExecutor`.
///
/// Everything is admitted with [`MultiCoreRuntime::spawn_local`]: the future was
/// built on the shard that owns the stream, is polled on that shard, and never
/// crosses a core boundary. No shared state, lock, atomic, runtime creation or
/// cross-core traffic is added. Used by [`crate::grpc::MinissGrpcTransport`].
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
/// | --- | --- | --- | --- |
/// | `hyper::rt::Executor::execute` runs a child task on the runtime | `spawn_local` on the shard that built the future | Never blocks; admission is a bounded local queue push | `tonic_client_unary_echo_runs_without_a_tokio_runtime` (a refused shard admission would leave the RPC unanswered) |
#[derive(Clone, Debug)]
pub struct MinissLocalHyperExecutor {
    runtime: Arc<MultiCoreRuntime>,
    /// Optional connection scope: the child holds the `done` sender for its
    /// whole lifetime (the server's completion watch stays open until every
    /// child future dropped) and is cancelled when the connection's `cancel`
    /// sender is dropped. Same contract as `MinissHyperExecutor::scoped`,
    /// for `!Send` child futures.
    scope: Option<(
        tokio::sync::watch::Sender<()>,
        tokio::sync::watch::Receiver<()>,
    )>,
}

impl MinissLocalHyperExecutor {
    pub fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self {
            runtime,
            scope: None,
        }
    }

    /// Scoped variant for a connection task that owns the completion watch
    /// (see [`MinissHyperExecutor`]'s `scoped` constructor for the contract):
    /// child tasks hold the `done` sender until they drop and stop when the
    /// `cancel` sender is dropped. Used by `HttpServer::http2()` connections
    /// whose service futures may be `!Send`.
    pub(crate) fn scoped(
        runtime: Arc<MultiCoreRuntime>,
        done: tokio::sync::watch::Sender<()>,
        cancel: tokio::sync::watch::Receiver<()>,
    ) -> Self {
        Self {
            runtime,
            scope: Some((done, cancel)),
        }
    }
}

impl<F> Executor<F> for MinissLocalHyperExecutor
where
    F: Future<Output = ()> + 'static,
{
    fn execute(&self, fut: F) {
        let fut = supervised_child(self.scope.clone(), fut);
        // A `!Send` future has exactly one legal home: the shard that built it.
        // There is no fallback transport (shipping it would move a future that
        // may hold the connection's `Rc`-shaped state across cores), so an
        // admission failure must be loud instead of silently dropping the task.
        if let Err(e) = self.runtime.spawn_local(fut) {
            tracing::error!(
                error = %e,
                "hyper local (non-Send) child task admission failed; the owning request will not \
                 make progress"
            );
        }
    }
}

/// Runtime-free Hyper executor: admits a Hyper child task on the shard this
/// code is running on through [`crate::task::spawn`].
///
/// Unlike [`MinissHyperExecutor`] and [`MinissLocalHyperExecutor`] it needs no
/// `Arc<MultiCoreRuntime>`, so the same Hyper connection code also runs in the
/// deterministic simulator, where shards are driven directly without a runtime
/// object. Admission uses the same bounded local spawn queue as
/// `spawn_local`; a full queue or a non-shard caller is reported and the child
/// is shed, never blocked on.
#[derive(Clone, Copy, Debug, Default)]
pub struct MinissShardExecutor;

impl<F> Executor<F> for MinissShardExecutor
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, fut: F) {
        if let Err(error) = crate::task::spawn(fut) {
            tracing::warn!(
                error = %error,
                "hyper child task admission failed; shedding load"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MinissHyperTimer;

impl Timer for MinissHyperTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Sleep>> {
        Box::pin(SleepFuture::new(duration))
    }

    fn sleep_until(&self, deadline: Instant) -> Pin<Box<dyn Sleep>> {
        Box::pin(SleepFuture::new(
            deadline.saturating_duration_since(Instant::now()),
        ))
    }

    fn reset(&self, sleep: &mut Pin<Box<dyn Sleep>>, new_deadline: Instant) {
        *sleep = self.sleep_until(new_deadline);
    }
}

impl Sleep for SleepFuture {}

#[cfg(test)]
mod gate_tests {
    //! Pure-CPU pins for the handshake gate (Tier 1: no socket, fd, thread,
    //! sleep or wall clock — every read is driven by manual polling).

    use super::{gate_http2_handshake, HandshakeRole, HyperRead, HyperWrite, ReadBufCursor};
    use futures::io::AsyncRead;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    /// An in-memory stream: `inbound` bytes are handed out by `poll_read`
    /// (returning EOF when drained), `outbound` records writes.
    #[derive(Default)]
    struct FakeStream {
        inbound: Vec<u8>,
        outbound: Vec<u8>,
    }

    impl FakeStream {
        fn new(inbound: Vec<u8>) -> Self {
            Self {
                inbound,
                outbound: Vec::new(),
            }
        }
    }

    impl AsyncRead for FakeStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            let n = buf.len().min(self.inbound.len());
            buf[..n].copy_from_slice(&self.inbound[..n]);
            self.inbound.drain(..n);
            Poll::Ready(Ok(n))
        }
    }

    impl HyperRead for FakeStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            mut buf: ReadBufCursor<'_>,
        ) -> Poll<io::Result<()>> {
            let mut scratch = vec![0u8; buf.remaining()];
            let n = match AsyncRead::poll_read(self.as_mut(), cx, &mut scratch) {
                Poll::Ready(Ok(n)) => n,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            };
            super::copy_into_cursor(&scratch[..n], &mut buf);
            Poll::Ready(Ok(()))
        }
    }

    impl HyperWrite for FakeStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.outbound.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A SETTINGS frame header (empty payload) on stream 0.
    fn settings_header() -> [u8; 9] {
        [0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00]
    }

    /// Drive one read of the gated stream and return the bytes it handed on.
    fn read_once(gated: &mut super::GatedStream<FakeStream>, capacity: usize) -> Vec<u8> {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut storage = vec![0u8; capacity];
        // `ReadBuf::uninit` wants the uninitialized view; the manual poll below
        // only ever observes the bytes the stream advanced past.
        let mut read_buf = hyper::rt::ReadBuf::uninit(unsafe {
            // SAFETY: `storage` is a plain byte buffer; the ReadBuf is only used
            // for this call and the advanced region is read back below.
            std::slice::from_raw_parts_mut(
                storage.as_mut_ptr().cast::<std::mem::MaybeUninit<u8>>(),
                storage.len(),
            )
        });
        let cursor = read_buf.unfilled();
        match HyperRead::poll_read(Pin::new(gated), &mut cx, cursor) {
            Poll::Ready(Ok(())) => {}
            other => panic!("read must complete, got {other:?}"),
        }
        read_buf.filled().to_vec()
    }

    #[test]
    fn handshake_gate_forwards_bytes_verbatim() {
        // Everything after the verdict must reach Hyper unchanged, including the
        // bytes that arrived in the same read as the SETTINGS frame.
        let mut input = settings_header().to_vec();
        input.extend_from_slice(b"payload-after-the-handshake");
        let (gated, gate) =
            gate_http2_handshake(FakeStream::new(input.clone()), HandshakeRole::Client);
        let mut gated = gated;
        let mut forwarded = read_once(&mut gated, 7);
        while !gate.is_established() || forwarded.len() < input.len() {
            let next = read_once(&mut gated, 7);
            assert!(
                !next.is_empty() || forwarded.len() == input.len(),
                "gate stopped forwarding bytes"
            );
            forwarded.extend_from_slice(&next);
            if next.is_empty() {
                break;
            }
        }
        assert!(
            gate.is_established(),
            "a SETTINGS first frame is a handshake"
        );
        assert_eq!(
            forwarded, input,
            "the gate must forward the peer's bytes verbatim, in order"
        );
    }

    #[test]
    fn client_gate_rejects_a_non_settings_first_frame() {
        // A syntactically valid h2 frame that is not SETTINGS: the peer is
        // "h2-shaped" but did not start the handshake (findings #69).
        let (mut gated, gate) = gate_http2_handshake(
            FakeStream::new(vec![0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x01]),
            HandshakeRole::Client,
        );
        let _ = read_once(&mut gated, 9);
        assert!(
            !gate.is_established(),
            "a non-SETTINGS frame is not a handshake"
        );
        let failure = futures::executor::block_on(gate.completed())
            .expect_err("the gate must report the rejection");
        assert!(
            failure.detail().contains("SETTINGS"),
            "the cause must name the expected frame, got: {failure}"
        );
    }

    #[test]
    fn server_gate_needs_the_client_preface_and_settings() {
        let preface = super::CLIENT_CONNECTION_PREFACE;
        // Preface only (a slow-loris): still pending, no verdict.
        let (gated, gate) =
            gate_http2_handshake(FakeStream::new(preface.to_vec()), HandshakeRole::Server);
        let mut gated = gated;
        let _ = read_once(&mut gated, 24);
        assert!(
            gate.is_pending(),
            "the client preface alone must not establish the handshake"
        );

        // Preface + SETTINGS: established.
        let mut full = preface.to_vec();
        full.extend_from_slice(&settings_header());
        let (gated, gate) = gate_http2_handshake(FakeStream::new(full), HandshakeRole::Server);
        let mut gated = gated;
        let _ = read_once(&mut gated, 33);
        assert!(gate.is_established(), "preface + SETTINGS is a handshake");

        // Garbage instead of a preface: rejected with the concrete cause. The
        // payload is longer than the 33 bytes the server role needs, so the
        // verdict is reached on the first read (a shorter one would legitimately
        // stay pending, waiting for more bytes).
        let garbage = b"GET / HTTP/1.1\r\nHost: example\r\n\r\n";
        assert!(
            garbage.len() >= 33,
            "the garbage must fill the server check"
        );
        let (mut gated, gate) =
            gate_http2_handshake(FakeStream::new(garbage.to_vec()), HandshakeRole::Server);
        let _ = read_once(&mut gated, garbage.len());
        let failure = futures::executor::block_on(gate.completed())
            .expect_err("an HTTP/1.1 opening is not an h2 handshake");
        assert!(
            failure.detail().contains("preface"),
            "the cause must name the missing preface, got: {failure}"
        );
    }

    #[test]
    fn eof_before_the_handshake_is_a_rejection_not_a_silent_pass() {
        let (mut gated, gate) =
            gate_http2_handshake(FakeStream::new(Vec::new()), HandshakeRole::Client);
        let _ = read_once(&mut gated, 9);
        assert!(
            !gate.is_established(),
            "a peer that closed without a SETTINGS frame has not handshaken"
        );
        let failure = futures::executor::block_on(gate.completed())
            .expect_err("EOF before the handshake must be reported");
        assert!(failure.detail().contains("closed"), "got: {failure}");
    }
}

#[cfg(test)]
mod tests {
    use super::supervised_child;
    use std::cell::Cell;
    use std::future::Future;
    use std::rc::Rc;
    use std::task::{Context, Poll};

    struct DropFlag(Rc<Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    /// Pin for the P2 completion mechanism: a supervised child holds the done
    /// watch open for its whole lifetime — even after every external sender
    /// drops — and releases it only when the child future is actually dropped.
    /// Mutation-proof (MiMo R2 standard): removing the `_done` hold or the
    /// cancel path from `supervised_child` makes this test FAIL, not hang.
    /// No socket/fd/thread/sleep/clock: manual polling with a noop waker.
    #[test]
    fn scoped_child_holds_completion_until_cancelled() {
        let (done_tx, mut done_rx) = tokio::sync::watch::channel(());
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(());
        let dropped = Rc::new(Cell::new(false));
        let child_fut = {
            let dropped = DropFlag(dropped.clone());
            async move {
                let _dropped = dropped;
                std::future::pending::<()>().await
            }
        };
        let mut child = Box::pin(supervised_child(
            Some((done_tx.clone(), cancel_rx)),
            child_fut,
        ));
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        assert!(child.as_mut().poll(&mut cx).is_pending());
        // Connection guard gone: only the child's own `_done` keeps the watch open.
        drop(done_tx);
        let mut closed = Box::pin(done_rx.changed());
        assert!(
            closed.as_mut().poll(&mut cx).is_pending(),
            "completion watch closed while a supervised child future was still alive"
        );
        assert!(!dropped.get(), "child future dropped before cancellation");

        // Connection exit: closing the cancel sender drops the child; the
        // child's drop precedes the watch close (select drops `fut` before the
        // block tail drops `_done`).
        drop(cancel_tx);
        assert!(child.as_mut().poll(&mut cx).is_ready());
        assert!(dropped.get(), "child future survived cancellation");
        assert!(
            matches!(closed.as_mut().poll(&mut cx), Poll::Ready(Err(_))),
            "completion watch did not close after the child dropped"
        );
    }
}
