//! Signal handling module
//!
//! Graceful shutdown for long-running services: `SIGINT`, `SIGTERM` and
//! `SIGHUP` are turned into one orderly sequence per process —
//!
//! 1. the embedder's **drain hook** runs, while every worker is still serving
//!    (bounded by the caller's window; this is where a gRPC/HTTP server handle
//!    drains in-flight requests),
//! 2. the workers are told to stop (one `CoreMessage::Shutdown` per core, then
//!    each core's owner flag),
//! 3. the previous signal dispositions are restored and the wake pipe is closed,
//!    so the handler does not outlive the runtime it belongs to.
//!
//! A second signal during the drain exits the process immediately (`SIGTERM`
//! during a deployment, a second Ctrl-C during development).
//!
//! # Why a self-pipe instead of `sigwait`
//!
//! The first implementation blocked the three signals in a dedicated thread and
//! called `SigSet::wait` there. That cannot receive a process-directed signal:
//! the kernel picks any thread that does **not** block it — the main thread or a
//! worker — so `SIGTERM` took the default action and killed the process
//! (measured: exit 143, `examples/signal_probe.rs`). Blocking the signals in
//! every thread would have been the alternative, but it silently makes Ctrl-C
//! stop working for any embedder that never installs a handler.
//!
//! So the handler is a real process-wide `sigaction` whose job is a single
//! async-signal-safe `write(2)` of the signal number into a close-on-exec pipe.
//! A dedicated waiter thread does the actual work, which keeps every
//! non-async-signal-safe operation (logging, allocation, threads, shutdown
//! messages) out of signal context.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};

/// A callback registered for one signal number, run after the workers are told
/// to stop (post-shutdown notification). Kept for embedders that want a "we are
/// going down" hook; draining belongs in the [`DrainHook`].
pub type SignalCallback = Arc<dyn Fn(i32) + Send + Sync>;

/// Work an embedder must finish *before* the workers stop.
///
/// Runs on a dedicated control-plane thread on the first signal, with every
/// worker still polling. It is bounded by the window passed to
/// [`SignalHandler::with_drain`]: if it overruns, the runtime logs a warning and
/// stops the workers anyway, so a wedged drain can never turn a `SIGTERM` into a
/// process that never exits.
pub type DrainHook = Arc<dyn Fn() + Send + Sync>;

/// The runtime's own bounded stop sequence, run after the drain hook.
///
/// The signal path does not reimplement "stop the workers": it calls the same
/// entry point the control plane uses (`shutdown` → graceful window → forced
/// owner-local teardown), so a shard task that never finishes cannot turn a
/// `SIGTERM` into a process that ignores it until `SIGKILL`.
pub type StopHook = Arc<dyn Fn() + Send + Sync>;

/// Signals the runtime turns into a shutdown sequence.
const HANDLED_SIGNALS: [Signal; 3] = [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP];

/// Pipe marker written by the drain hook when it finished. `0` is not a signal
/// number, so one pipe carries both "signal N" and "drain complete".
const DRAIN_COMPLETE: i32 = 0;

/// Write end of the process-wide wake pipe, or `-1` when no handler is
/// installed. Read by the async-signal-safe handler and therefore an atomic
/// rather than a `static mut` (AGENTS.md MUST NOT #4).
static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

/// Async-signal-safe delivery: copy the signal number into the wake pipe.
///
/// The only work done in signal context is one `write(2)` of four bytes (atomic
/// for a pipe), which is on POSIX's async-signal-safe list. Everything else
/// happens on the waiter thread.
extern "C" fn record_signal(signal: libc::c_int) {
    let fd = WAKE_WRITE_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let value: libc::c_int = signal;
    let ptr = (&value as *const libc::c_int).cast::<libc::c_void>();
    // SAFETY: `write(2)` is async-signal-safe; `fd` is the pipe write end this
    // module keeps open for as long as `WAKE_WRITE_FD` is non-negative; the
    // pointer/length name a live stack `c_int` and its exact size. A failed
    // write (EBADF after teardown, a full pipe) is deliberately ignored: the
    // signal has already been consumed, and no recovery is possible here.
    unsafe {
        let _ = libc::write(fd, ptr, std::mem::size_of::<libc::c_int>());
    }
}

/// Signal handler that manages graceful shutdown on signals.
///
/// Process-wide and single-runtime: installing again replaces the handler for
/// the whole process (the previous waiter thread stays parked on its own pipe
/// until the process exits).
pub struct SignalHandler {
    shutdown_flag: Arc<AtomicBool>,
    stop: Option<StopHook>,
    callbacks: HashMap<i32, Vec<SignalCallback>>,
    drain: Option<DrainHook>,
    drain_timeout: Duration,
}

impl SignalHandler {
    /// `shutdown_flag` records that a shutdown sequence has started; the second
    /// signal is the force-exit signal.
    pub fn new(shutdown_flag: Arc<AtomicBool>) -> Self {
        Self {
            shutdown_flag,
            stop: None,
            callbacks: HashMap::new(),
            drain: None,
            drain_timeout: Duration::ZERO,
        }
    }

    /// Sets the runtime stop sequence that runs after the drain hook.
    pub fn with_stop<F>(mut self, stop: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.stop = Some(Arc::new(stop));
        self
    }

    /// Installs the drain hook and the window that bounds it.
    ///
    /// The hook runs on its own thread on the first signal, before any worker is
    /// told to stop. When `drain_timeout` elapses first, the runtime logs a
    /// warning and proceeds with the worker stop. A zero window does not wait for
    /// the hook at all (the hook still starts; shutdown just does not wait on it),
    /// so pass the real drain budget you want to give it.
    pub fn with_drain<F>(mut self, drain_timeout: Duration, drain: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.drain = Some(Arc::new(drain));
        self.drain_timeout = drain_timeout;
        self
    }

    pub fn register_callback<F>(&mut self, signal: i32, callback: F)
    where
        F: Fn(i32) + Send + Sync + 'static,
    {
        self.callbacks
            .entry(signal)
            .or_default()
            .push(Arc::new(callback));
    }

    /// Installs the process-wide handler and starts the waiter thread.
    ///
    /// Returns once the dispositions are installed, so a caller (or a test) may
    /// send a signal immediately after this returns without racing the default
    /// action. Fails only if the wake pipe or a `sigaction` call fails; in that
    /// case the previously installed dispositions are restored and nothing is
    /// left installed.
    pub fn start(&self) -> io::Result<()> {
        let (read_end, write_end) = wake_pipe()?;
        // The drain hook reports completion through a duplicate of the same
        // pipe; the waiter keeps ownership of the original write end so teardown
        // can close it after the handler has been disarmed.
        let hook_write = write_end.try_clone()?;
        WAKE_WRITE_FD.store(write_end.as_raw_fd(), Ordering::Release);

        let action = SigAction::new(
            SigHandler::Handler(record_signal),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        let mut previous: Vec<(Signal, SigAction)> = Vec::with_capacity(HANDLED_SIGNALS.len());
        for signal in HANDLED_SIGNALS {
            // SAFETY: `record_signal` is async-signal-safe (one `write`), the
            // action outlives this call, and `previous` is used to restore the
            // exact disposition that was installed before us.
            match unsafe { sigaction(signal, &action) } {
                Ok(old) => previous.push((signal, old)),
                Err(error) => {
                    for (installed, old) in previous {
                        // SAFETY: restoring the disposition this module replaced.
                        unsafe {
                            let _ = sigaction(installed, &old);
                        }
                    }
                    WAKE_WRITE_FD.store(-1, Ordering::Release);
                    return Err(io::Error::from(error));
                }
            }
        }

        let shutdown_flag = self.shutdown_flag.clone();
        let stop = self.stop.clone();
        let callbacks = self.callbacks.clone();
        let drain = self.drain.clone();
        let drain_timeout = self.drain_timeout;

        thread::Builder::new()
            .name("miniss-signal".to_string())
            .spawn(move || {
                waiter_loop(
                    read_end,
                    write_end,
                    hook_write,
                    previous,
                    shutdown_flag,
                    stop,
                    callbacks,
                    drain,
                    drain_timeout,
                )
            })
            .inspect_err(|_| WAKE_WRITE_FD.store(-1, Ordering::Release))?;
        Ok(())
    }
}

/// Creates the wake pipe with close-on-exec on both ends.
///
/// macOS has no `pipe2`, so the flag is applied with `fcntl` instead of
/// relying on the atomic `O_CLOEXEC` form. A child process must never inherit
/// this descriptor: it is process-wide signal state.
fn wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (read_fd, write_fd) = nix::unistd::pipe().map_err(io::Error::from)?;
    // SAFETY: `pipe` just returned these two fresh descriptors and this is the
    // first owner of each.
    let (read_end, write_end) = unsafe {
        (
            OwnedFd::from_raw_fd(read_fd),
            OwnedFd::from_raw_fd(write_fd),
        )
    };
    for end in [&read_end, &write_end] {
        nix::fcntl::fcntl(
            end.as_raw_fd(),
            nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
        )
        .map_err(io::Error::from)?;
    }
    Ok((read_end, write_end))
}

/// The waiter thread: blocking pipe reads (no polling, no wall clock) until the
/// shutdown sequence completes.
#[allow(clippy::too_many_arguments)]
fn waiter_loop(
    read_end: OwnedFd,
    write_end: OwnedFd,
    hook_write: OwnedFd,
    previous: Vec<(Signal, SigAction)>,
    shutdown_flag: Arc<AtomicBool>,
    stop: Option<StopHook>,
    callbacks: HashMap<i32, Vec<SignalCallback>>,
    drain: Option<DrainHook>,
    drain_timeout: Duration,
) {
    let Some(first) = read_signal(&read_end) else {
        return;
    };
    if first == DRAIN_COMPLETE {
        return;
    }
    tracing::info!(signal = first, "Received signal for graceful shutdown");
    if shutdown_flag.swap(true, Ordering::AcqRel) {
        tracing::warn!("Received second signal, forcing exit");
        std::process::exit(1);
    }

    let drained = match drain {
        Some(hook) => run_drain(&read_end, hook_write, hook, drain_timeout),
        None => true,
    };
    if drained {
        tracing::info!("Drain window completed; stopping worker cores");
    } else {
        tracing::warn!(
            window = ?drain_timeout,
            "Drain hook did not finish inside its window; stopping worker cores anyway"
        );
    }

    // The runtime's own bounded stop: shutdown, one graceful window, then the
    // owner-local forced teardown. Bounded on both sides, so this waiter thread
    // is never parked on a shard task that refuses to finish.
    if let Some(stop) = stop {
        stop();
    }

    if let Some(signal_callbacks) = callbacks.get(&first) {
        for callback in signal_callbacks {
            callback(first);
        }
    }

    // Teardown: disarm before closing so a late signal cannot write into an fd
    // number that has been reused, then restore the dispositions this process
    // had before the runtime was installed.
    WAKE_WRITE_FD.store(-1, Ordering::Release);
    for (signal, action) in previous {
        // SAFETY: restoring the exact disposition captured at install time.
        unsafe {
            let _ = sigaction(signal, &action);
        }
    }
    drop(write_end);
    tracing::info!("Graceful shutdown initiated");
}

/// Runs the drain hook on its own thread and waits for it, bounded.
///
/// Returns `true` when the hook finished inside `window`. A second signal while
/// draining exits the process immediately, which is what "force" means for an
/// operator.
fn run_drain(read_end: &OwnedFd, hook_write: OwnedFd, hook: DrainHook, window: Duration) -> bool {
    let spawn = thread::Builder::new()
        .name("miniss-signal-drain".to_string())
        .spawn(move || {
            hook();
            write_marker(&hook_write, DRAIN_COMPLETE);
        });
    if let Err(error) = spawn {
        tracing::error!(?error, "could not start the drain hook thread");
        return false;
    }

    if window.is_zero() || !wait_readable(read_end, window) {
        return false;
    }
    match read_signal(read_end) {
        Some(DRAIN_COMPLETE) => true,
        Some(second) => {
            tracing::warn!(
                signal = second,
                "Received signal while draining, forcing exit"
            );
            std::process::exit(1);
        }
        None => false,
    }
}

/// Blocking read of one four-byte pipe message.
///
/// `None` means the pipe is finished (EOF or an unrecoverable read error), which
/// only happens during teardown.
fn read_signal(read_end: &OwnedFd) -> Option<i32> {
    let mut value: i32 = -1;
    let size = std::mem::size_of::<i32>();
    loop {
        let ptr = (&mut value as *mut i32).cast::<libc::c_void>();
        // SAFETY: `read(2)` into a live four-byte stack slot; the fd is the pipe
        // read end owned by this thread.
        let read = unsafe { libc::read(read_end.as_raw_fd(), ptr, size) };
        if read == size as isize {
            return Some(value);
        }
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            tracing::warn!(?error, "signal wake pipe read failed");
        }
        // EOF, or a short read that a four-byte pipe write cannot produce.
        return None;
    }
}

/// Waits until the pipe is readable or `timeout` elapses.
///
/// `poll` is not restarted by `SA_RESTART`, so a signal that arrives while the
/// drain window is running interrupts it with `EINTR`; the wait resumes with the
/// time that is left instead of being mistaken for an expired window.
fn wait_readable(read_end: &OwnedFd, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut pollfd = libc::pollfd {
            fd: read_end.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized `pollfd` naming the pipe read end owned here;
        // the timeout is a plain millisecond count.
        let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            tracing::warn!(?error, "signal wake pipe poll failed");
            return false;
        }
        return ready > 0 && (pollfd.revents & libc::POLLIN) != 0;
    }
}

/// Writes one four-byte marker into the wake pipe (drain completion).
fn write_marker(write_end: &OwnedFd, value: i32) {
    let ptr = (&value as *const i32).cast::<libc::c_void>();
    // SAFETY: `write(2)` of a live four-byte stack slot into the pipe write end
    // owned by the caller.
    unsafe {
        let _ = libc::write(write_end.as_raw_fd(), ptr, std::mem::size_of::<i32>());
    }
}
