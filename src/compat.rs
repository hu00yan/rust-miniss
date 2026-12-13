//! Tokio-ecosystem compatibility: native `tokio::io` impls on miniss types,
//! plus the `futures::io` ⇄ `tokio::io` bridge for everything else.
//!
//! Two things live here:
//!
//! 1. `tokio::io::AsyncRead` / `tokio::io::AsyncWrite` implemented **directly
//!    on [`crate::net::AsyncTcpStream`]** (foreign trait, local type — the
//!    orphan rule permits it). An `AsyncTcpStream` can therefore be handed to
//!    any Tokio-ecosystem consumer (`tokio-rustls`, `tokio-util` codecs,
//!    hyper/tonic stream plumbing) with **no `.compat()` call and no wrapper
//!    newtype**. This is the whole compatibility surface for I/O.
//! 2. The [`tokio_util::compat`] re-exports, still needed for the other
//!    direction: any type that implements `futures::io`
//!    `AsyncRead`/`AsyncWrite` and is *not* a miniss stream still has to be
//!    wrapped in [`Compat`] before a `tokio::io` consumer will accept it
//!    (`src/tls.rs` uses `TokioAsyncReadCompatExt` this way).
//!
//! # There is deliberately no `miniss::tokio` namespace
//!
//! Owner ruling (2026-11-11, recorded in `docs/DECISION_LOG.md`): a
//! Tokio-shaped module tree would be a pretense. Work stealing versus
//! thread-per-core means ported code can never be *identical* anyway — the goal
//! is that users do as little low-level work as possible, not that they write
//! Tokio verbatim. So there is no re-export namespace for `time` / `task` /
//! `sync`; use the miniss names that already exist:
//! `timer::sleep` / `timer::timeout` / `timer::Interval` /
//! `MultiCoreRuntime::spawn_local` / `rust_miniss::sync`.
//!
//! What remains, and is the real porting win, is that the *trait surface*
//! ecosystem libraries bound on is satisfied by the miniss types themselves.
//!
//! # Semantics mapping — `tokio::io::AsyncRead` (AGENTS.md MUST #10)
//!
//! Source: the `tokio::io::AsyncRead` contract. Target:
//! [`crate::net::AsyncTcpStream`]'s `futures::io::AsyncRead` impl in
//! `src/net.rs`. Pins: `tests/tokio_io_native.rs` (every wait there is bounded;
//! the promise being removed makes the named test **fail**, never hang).
//!
//! | tokio trait semantics | miniss type semantics | wait / blocking difference | pinning test |
//! |---|---|---|---|
//! | `poll_read(Pin<&mut Self>, cx, &mut ReadBuf)`: fill whatever fits, return `Ok(())` | delegates to `futures::io::AsyncRead::poll_read`, i.e. the borrowed-slice read family (`read(2)` fast path, armed rent read on `EAGAIN`) | same async wait: one poll either progresses or returns `Pending` with the shard's waker; it never blocks the shard. `ReadBuf::initialize_unfilled()` zeroes the not-yet-initialized tail before the fill (miniss fills a `&mut [u8]`; tokio's own default `poll_read` pays the same zeroing), so only the first poll of a fresh buffer pays it | `native_tcp_stream_roundtrip_without_compat` |
//! | `Ok(())` with empty `filled()` means EOF; later polls keep reporting EOF | same | none | `native_tcp_stream_shutdown_sends_eof_to_the_peer` (the peer observes the FIN) |
//! | `poll_read_vectored` (default: fill the first non-empty buffer) | not overridden — the tokio default applies | one `read(2)` per call instead of one `readv(2)`; scatter reads use `futures::io::AsyncRead::poll_read_vectored` or `AsyncTcpStream::read_rent` | — (inherited default, not a promise of this module) |
//!
//! # Semantics mapping — `tokio::io::AsyncWrite` (AGENTS.md MUST #10)
//!
//! | tokio trait semantics | miniss type semantics | wait / blocking difference | pinning test |
//! |---|---|---|---|
//! | `poll_write`: return the bytes written, `Ok(0)` is not EOF | delegates to `futures::io::AsyncWrite::poll_write` (borrowed write family) | same async wait; a partial write returns its count and the caller loops (`write_all`) | `native_tcp_stream_roundtrip_without_compat` |
//! | `poll_write_vectored` + `is_write_vectored()` | real `writev`; this impl reports `true` (the same claim `HyperWrite` makes on the same code path) | none | `native_tcp_stream_reports_vectored_writes` |
//! | `poll_flush` | delegates to `futures::io::AsyncWrite::poll_flush`; miniss has no user-space write buffer, so it completes immediately | never waits | `native_tcp_stream_roundtrip_without_compat` |
//! | `poll_shutdown`: flush then close the write side | delegates to `poll_close`, which submits `Op::Shutdown{SHUT_WR}` and parks until the backend completion (inline `shutdown(2)` only on submit failure) — half-close, the socket stays readable | awaits the completion across re-polls | `native_tcp_stream_shutdown_sends_eof_to_the_peer`; the `shutdown_read`/`shutdown_write`/`shutdown_both` rows are pinned by `native_tcp_stream_shutdown_read_reports_eof`, `native_tcp_stream_shutdown_write_sends_eof_but_stays_readable`, `native_tcp_stream_shutdown_both_closes_both_directions` |
//!
//! Two global differences apply to every row above:
//!
//! 1. **One shard only.** `AsyncTcpStream` is `!Send + !Sync` by construction
//!    (`PhantomData<Rc<()>>`, AGENTS.md MUST #3), so its tokio traits are only
//!    usable on the shard that created the stream. Tokio's `TcpStream` is
//!    `Send + Sync` and migratable; ours is not, by design.
//! 2. **One in-flight operation per direction.** Re-polling the same direction
//!    is expected (that is the trait contract); polling one stream from two
//!    tasks at once is a caller error, exactly as with the borrowed
//!    `poll_read`/`poll_write` family it delegates to.
//!
//! # Not provided here — use the miniss name instead
//!
//! | Tokio surface | miniss counterpart | pinning test |
//! |---|---|---|
//! | `tokio::time::{sleep, timeout, interval, Interval}` | `timer::sleep`, `timer::timeout`, `timer::Interval` | `native_timer_sleep_completes_under_a_bounded_deadline`, `native_timer_timeout_reports_elapsed`, `native_timer_interval_ticks` |
//! | `tokio::task::spawn_local` | `MultiCoreRuntime::spawn_local(&runtime, future) -> Result<TaskId>`: the runtime handle is an argument (no thread-local runtime lookup) and there is no `JoinHandle` — signal completion with `sync::oneshot` | `native_spawn_local_runs_on_a_worker_shard`, `native_spawn_local_rejects_a_non_worker_thread` |
//! | `tokio::net::TcpListener` | `AsyncTcpListener::{bind, bind_reuse_port, local_addr, accept}` — already async fns; `accept` yields `(AsyncTcpStream, Option<SocketAddr>)` where the address is `None` on completions that do not decode it | `native_tcp_listener_accept_returns_a_connected_stream` |
//! | `tokio::net::UdpSocket` | `AsyncUdpSocket::{bind, local_addr, recv_from, send_to, recv_from_rent, send_to_rent}` — already native async fns, and the type is `Send + Sync` (no wrapper needed) | `native_udp_socket_roundtrip`, `native_udp_socket_truncates_a_long_datagram` |
//! | `tokio::sync::{oneshot, mpsc, watch, Notify, Semaphore, Mutex, RwLock}` | `rust_miniss::sync` (shard-local `!Send` primitives, own semantics tables) | `native_sync_oneshot_resolves_under_a_bounded_deadline`, plus `tests/sync_primitives.rs` |
//! | `tokio::task::spawn` (multi-thread), `spawn_blocking`, `tokio::process`, `tokio::signal`, `tokio::fs`, `tokio::runtime`/`Builder` | **not provided**: cross-core task shipping is retired (AGENTS.md MUST NOT #11), blocking a shard is forbidden (MUST NOT #3), and creating a runtime after startup is forbidden (MUST #2) | — |
//!
//! # Example
//!
//! Hand the miniss stream straight to Tokio-shaped code — no `Compat`:
//!
//! ```rust,no_run
//! use rust_miniss::net::AsyncTcpStream;
//! use std::net::SocketAddr;
//! use tokio::io::{AsyncReadExt, AsyncWriteExt};
//!
//! # async fn example(addr: SocketAddr) -> std::io::Result<()> {
//! let mut stream = AsyncTcpStream::connect(addr).await?;
//! stream.write_all(b"ping").await?;      // tokio::io::AsyncWrite
//! let mut buf = [0u8; 4];
//! stream.read_exact(&mut buf).await?;    // tokio::io::AsyncRead
//! # Ok(())
//! # }
//! ```
//!
//! Wrap a *foreign* `futures::io` type when a `tokio::io` consumer demands it:
//!
//! ```rust,no_run
//! use rust_miniss::compat::FuturesAsyncReadCompatExt;
//! // `foreign` implements futures::io::AsyncRead/AsyncWrite, not tokio::io.
//! # fn example<F: futures::io::AsyncRead + futures::io::AsyncWrite>(foreign: F) {
//! let mut compat = foreign.compat();
//! # let _ = &mut compat;
//! # }
//! ```
//!
//! # Architecture audit
//!
//! No new state: the impls forward field-for-field to the existing
//! shard-local `AsyncTcpStream` machinery (descriptor lease, borrowed read/write
//! adapter, shard waker). No locks, no atomics, no runtime creation, no
//! blocking call, no unbounded queue, no cross-core traffic — the type stays
//! `!Send`, so a stream cannot even be carried to another shard through these
//! traits.

use crate::net::AsyncTcpStream;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

pub use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt};

impl ::tokio::io::AsyncRead for AsyncTcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ::tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // `initialize_unfilled` is what makes this sound: miniss fills a
        // `&mut [u8]`, and forming one over tokio's possibly-uninitialized
        // tail would be undefined behaviour. Tokio's own default `poll_read`
        // zeroes the unfilled tail the same way.
        let dst = buf.initialize_unfilled();
        match futures::io::AsyncRead::poll_read(self, cx, dst) {
            Poll::Ready(Ok(filled)) => {
                buf.advance(filled);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl ::tokio::io::AsyncWrite for AsyncTcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        futures::io::AsyncWrite::poll_write(self, cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        futures::io::AsyncWrite::poll_write_vectored(self, cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        // `AsyncTcpStream` implements real `writev`; `HyperWrite` claims the
        // same capability on the same code path.
        true
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        futures::io::AsyncWrite::poll_flush(self, cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // `poll_close` half-closes via `Op::Shutdown{SHUT_WR}`: the socket stays readable.
        futures::io::AsyncWrite::poll_close(self, cx)
    }
}
