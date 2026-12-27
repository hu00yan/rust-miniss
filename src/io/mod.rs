//! Core I/O abstractions for the runtime.
//!
//! This module defines the `IoBackend` trait, which provides a generic interface
//! for different asynchronous I/O mechanisms like `io-uring` or a
//! `mio`-based readiness backend.
//! Each CPU thread will own an instance of an `IoBackend` implementation.
//!
//! ## IO Backend Selection
//!
//! The IO backend is automatically selected at compile time based on the target platform
//! and kernel version:
//!
//! - **Linux with kernel 6.12+**: Uses `io_uring` for optimal performance
//! - **Linux (older kernels)**: Uses the `mio` readiness backend (`epoll` underneath)
//! - **macOS**: Uses the same `mio` readiness backend (`kqueue` underneath).
//!   `mio` normalizes readiness notification, but each target still needs its
//!   own correctness validation. `MioBackend::park` blocks through
//!   `mio::Poll::poll` on both epoll and kqueue. Mio also implements the
//!   `Op::ReadRent`/`Op::WriteRent` owned-buffer paths. File flushes (`Op::Fsync`,
//!   `Op::Fdatasync`) and file reads and writes run on the backend's bounded
//!   thread pool, never on the runtime thread; flushes
//!   requested by tasks in the same shard round are group-committed per inode
//!   (see `crate::io::mio_poll`). Other Unix targets are not supported or tested.
//!
//! This selection is handled by `build.rs` at compile time. Its Linux `uname`
//! probe reads the build machine's kernel and assumes build and runtime machines
//! match; cross-compiling callers should set `MINISS_IO_BACKEND` for the target.

use std::cell::Cell;
use std::collections::VecDeque;
use std::os::fd::OwnedFd;
use std::os::unix::io::RawFd;
use std::task::Poll;
use std::time::{Duration, Instant};

use crate::buffer::Buffer;
use smallvec::SmallVec;

/// Kernel listen backlog and bounded multishot-accept delivery capacity.
/// Keeping these equal prevents an accepted burst from being reset merely
/// because user-space delivery is smaller than the advertised backlog.
pub(crate) const ACCEPT_BACKLOG_CAPACITY: usize = 1024;

/// Synthetic termination marker for a multishot receive arm.
///
/// The kernel terminates a multishot arm either with a zero result (peer
/// close — surfaced as an empty `CompletionKind::RecvMultishot` payload) or
/// with an errno (ring exhausted `-ENOBUFS`, cancellation `-ECANCELED`, or a
/// socket error — surfaced as `IoError::Io`). The one kernel shape that fits
/// neither is a final data CQE (positive result, no `IORING_CQE_F_MORE`);
/// after its data is delivered, the backend queues this marker so the net
/// layer knows the arm is dead and re-arms on the next read. It never
/// escapes `AsyncTcpStream::read_rent`.
pub(crate) const MULTISHOT_ARM_TERMINATED: &str = "miniss multishot recv arm terminated";

/// Provided-buffer-ring group id shared by the io_uring backend and the net
/// layer (`Op::RecvMultishot`). Declared here — not in the Linux-only
/// `buf_ring` module — so the net layer can name it on every platform.
pub(crate) const MULTISHOT_BUF_GROUP: u16 = 1;

/// A trait for I/O resources that can be represented by a raw file descriptor.
pub trait AsRawFd {
    /// Returns the raw file descriptor of this I/O resource.
    fn as_raw_fd(&self) -> RawFd;
}

/// Shard-local ownership of the descriptor used by an accepted operation.
///
/// The user-facing descriptor may be closed and its number reused while the
/// kernel operation is still queued.  Keeping an independent duplicate alive
/// prevents that reuse from redirecting the in-flight operation.  Lease drop
/// is the terminal reclamation point; dropping `IoFuture` only abandons result
/// delivery.
/// Shared socket-classification cell for one registered descriptor.
///
/// `0` = unprobed, `1` = socket, `2` = not a socket. Every lease of a
/// registered descriptor shares one cell, so the kernel only has to be asked
pub use crate::lease::{
    desc_state, DescriptorClosed, DescriptorInFlight, DescriptorOpen, DescriptorQuarantined,
    DescriptorState, DESCRIPTOR_CLASS_NOT_SOCKET, DESCRIPTOR_CLASS_SOCKET,
    DESCRIPTOR_CLASS_UNKNOWN,
};

/// Primary registered descriptor holding ownership of a socket or file.
pub type RegisteredDescriptor = crate::lease::DescriptorLease<DescriptorOpen>;

/// In-flight operation lease passed into driver submission.
pub type DescriptorLease = crate::lease::DescriptorLease<DescriptorInFlight>;

#[cfg(all(test, unix))]
mod descriptor_lease_tests {
    use super::{DescriptorLease, RegisteredDescriptor};
    use std::os::fd::{FromRawFd, OwnedFd};

    static_assertions::assert_impl_all!(RegisteredDescriptor: Send, Sync);
    static_assertions::assert_impl_all!(DescriptorLease: Send, Sync);
    static_assertions::assert_not_impl_any!(DescriptorLease: Clone);

    #[test]
    fn lease_survives_user_fd_close_until_drop() {
        let (read_fd, write_fd) = {
            let mut fds = [0; 2];
            // SAFETY: fds points to two writable RawFd slots.
            let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
            assert_eq!(rc, 0);
            (fds[0], fds[1])
        };
        let lease = DescriptorLease::acquire(read_fd).expect("dup read end");
        // SAFETY: read_fd is still owned by this test and closed exactly once.
        unsafe { libc::close(read_fd) };
        // SAFETY: the lease holds a live duplicated descriptor; `F_GETFD` only queries it.
        assert_ne!(unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) }, -1);
        drop(lease);
        // SAFETY: write_fd is still owned by this test and closed exactly once.
        unsafe { libc::close(write_fd) };
    }

    #[test]
    fn leases_of_one_descriptor_share_the_socket_classification() {
        let (read_fd, write_fd) = {
            let mut fds = [0; 2];
            // SAFETY: fds points to two writable RawFd slots.
            let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
            assert_eq!(rc, 0);
            (fds[0], fds[1])
        };
        let registered = RegisteredDescriptor::acquire(read_fd).expect("register read end");
        // A freshly duplicated descriptor starts unclassified: a raw-fd lease
        // must not inherit the class recorded for a different descriptor that
        // once held the same number.
        let fresh = DescriptorLease::acquire(read_fd).expect("dup read end");
        // SAFETY: read_fd is still owned by this test and closed exactly once.
        unsafe { libc::close(read_fd) };

        let first = registered.lease();
        let second = registered.lease();
        assert_eq!(first.socket_class(), None);
        first.store_socket_class(true);
        assert_eq!(second.socket_class(), Some(true));

        assert_eq!(fresh.socket_class(), None);
        fresh.store_socket_class(false);
        assert_eq!(fresh.socket_class(), Some(false));
        assert_eq!(first.socket_class(), Some(true));

        drop(registered);
        drop(first);
        drop(second);
        drop(fresh);
        // SAFETY: write_fd is still owned by this test and closed exactly once.
        unsafe { libc::close(write_fd) };
    }

    #[test]
    fn registered_descriptor_shares_one_owned_identity_until_last_operation_lease() {
        let (read_fd, write_fd) = {
            let mut fds = [0; 2];
            // SAFETY: fds points to two writable RawFd slots.
            let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
            assert_eq!(rc, 0);
            (fds[0], fds[1])
        };
        let registered = RegisteredDescriptor::acquire(read_fd).expect("register read end");
        // SAFETY: read_fd is still owned by this test and closed exactly once.
        unsafe { libc::close(read_fd) };

        let first = registered.lease();
        let second = registered.lease();
        let leased_fd = first.as_raw_fd();
        assert_eq!(leased_fd, second.as_raw_fd());
        // SAFETY: `libc::stat` is plain C storage; the `fstat` below fills it entirely.
        let mut before_drop = unsafe { std::mem::zeroed::<libc::stat>() };
        // SAFETY: unique `&mut before_drop`, and the lease keeps `leased_fd` alive.
        assert_eq!(unsafe { libc::fstat(leased_fd, &mut before_drop) }, 0);

        drop(registered);
        drop(first);
        // SAFETY: `second` still holds a lease, so `leased_fd` is live; `F_GETFD` only queries it.
        assert_ne!(unsafe { libc::fcntl(leased_fd, libc::F_GETFD) }, -1);

        drop(second);
        // Another test may reuse the numeric fd immediately after the last
        // lease closes it. Distinguish that valid reuse from an unexpectedly
        // retained descriptor instead of asserting on the number alone.
        // SAFETY: `libc::stat` is plain C storage; the `fstat` below fills it entirely.
        let mut after_drop = unsafe { std::mem::zeroed::<libc::stat>() };
        // SAFETY: `fstat` on any raw fd value is memory-safe; `after_drop` is a live local.
        let rc = unsafe { libc::fstat(leased_fd, &mut after_drop) };
        if rc == 0 {
            assert_ne!(
                (before_drop.st_dev, before_drop.st_ino),
                (after_drop.st_dev, after_drop.st_ino),
                "last lease still retained the original descriptor"
            );
        } else {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EBADF)
            );
        }
        // SAFETY: write_fd is still owned by this test and closed exactly once.
        unsafe { libc::close(write_fd) };
    }

    #[test]
    fn owned_registration_keeps_original_fd_and_duplicates_only_for_shared_transfer() {
        let mut fds = [0; 2];
        // SAFETY: fds points to two writable RawFd slots.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: ownership of the read end is transferred exactly once.
        let owned = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let registered = RegisteredDescriptor::from_owned(owned);
        assert_eq!(registered.as_raw_fd(), fds[0]);

        let lease = registered.lease();
        let transferred = registered
            .into_raw_fd()
            .expect("shared transfer duplicates for caller ownership");
        assert_ne!(transferred, lease.as_raw_fd());
        // SAFETY: the lease is live and `F_GETFD` only queries the descriptor.
        assert!(unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) } >= 0);

        drop(lease);
        // SAFETY: transferred and the pipe write end remain test-owned.
        unsafe {
            libc::close(transferred);
            libc::close(fds[1]);
        }
    }
}

/// Owner-published acquire/release balance for one shard's I/O resources.
///
/// Published into [`crate::multicore::CoreTerminationSnapshot`] so shutdown
/// accounting is evidence-bearing: at quiescence every acquire must have a
/// matching release (`*_acquired == *_released`) and nothing may remain
/// in flight (`*_held == *_live == 0`). Mid-stream, `acquired − released`
/// is the legitimate in-flight set; it is asserted, not zeroed, at every
/// drain/park boundary in debug builds.
///
/// # Debug builds only (the release shape)
///
/// The acquire/release counters are maintained under
/// `cfg!(any(test, debug_assertions))`; release builds do not touch them, so
/// the data-plane hot path pays nothing for this oracle. In a release build the
/// two `*_acquired`/`*_released` pairs therefore read `0`, while `*_held` and
/// `*_live` are still the real owner-thread table counts published at worker
/// exit. `is_balanced_and_empty()` then reduces to `held == 0 && live == 0`,
/// which is still the meaningful quiescence half. Debug/test builds carry the
/// full equation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceBalanceSnapshot {
    /// Lease installs counted on this shard.
    pub descriptor_leases_acquired: u64,
    /// Terminal lease reclaims counted on this shard.
    pub descriptor_leases_released: u64,
    /// Leases still held in the backend lease table at publication time.
    pub descriptor_leases_held: u64,
    /// Operations admitted into the backend pending set.
    pub pending_ops_acquired: u64,
    /// Operations removed from the pending set (terminal CQE, cancel,
    /// submission failure).
    pub pending_ops_released: u64,
    /// Operations still pending in the backend at publication time.
    pub pending_ops_live: u64,
}

impl ResourceBalanceSnapshot {
    /// Quiescence form of the balance equation: every acquire is paired with
    /// exactly one release and nothing is in flight.
    pub fn is_balanced_and_empty(&self) -> bool {
        self.descriptor_leases_acquired == self.descriptor_leases_released
            && self.pending_ops_acquired == self.pending_ops_released
            && self.descriptor_leases_held == 0
            && self.pending_ops_live == 0
    }
}

/// Owner-thread acquire/release counters for the resources whose pairing the
/// forensics review (docs/review/defect-forensics-2026-10.md, P3) identified
/// as structurally error-prone: descriptor leases and pending operations.
///
/// These are plain `Cell<u64>` fields mutated only by the backend's owning
/// thread — the same discipline as `CoreMetrics` and MioBackend's flush
/// counters (AGENTS.md MUST #3/#6). No atomics, no locks, no cross-core
/// traffic: the only reader outside the owner thread is the termination
/// snapshot, which is collected after the owner exits.
///
/// # The balance equations
///
/// For each resource, with `A` = acquired, `R` = released, `L` = live
/// (counted by scanning the backend's own table — the ground truth, not a
/// third counter):
///
/// ```text
/// R == A − L        asserted at every drain/park boundary (debug builds)
/// R == A ∧ L == 0   asserted at quiescence via ResourceBalanceSnapshot
/// ```
///
/// The equation is *not* "always zero": in-flight operations are legitimate.
/// Counting mutations only at table transitions means the equation detects
/// *pairing* drift — a release path that clears the table without counting,
/// a counting path that clears nothing, or a slot taken from the pending set
/// and neither reinstated nor recycled (the op is lost; `L` drops below
/// `A − R` and the assert fires). It deliberately does *not* detect a
/// resource that is never released at all: an abandoned entry stays in the
/// table, so the equation still balances while `L > 0`. That class is caught
/// by the quiescence half at shutdown, where every legitimate in-flight set
/// is empty and the snapshot must be `is_balanced_and_empty()`.
///
/// Backend in-flight models:
/// - descriptor leases: an entry in the backend's lease table (installed at
///   submit/registration, removed at terminal reclaim).
/// - pending ops: an entry in the backend's pending-operation set (slab for
///   io_uring, slot table for mio). Multishot accepts stay one pending op
///   while armed; their queued-but-unconsumed results are accounted by the
///   existing `pending_operation_count`, not by this ledger.
///
/// # Cost
///
/// Every mutation site below is a compile-time-gated increment, so release
/// builds contain no ledger code at all — not the increments, not the
/// boundary table scans, not the asserts. Only the once-per-worker-exit
/// snapshot survives (see [`Self::snapshot`]): it takes the real table counts
/// and reports the debug counters as zero. This is the AGENTS.md MUST #6
/// shape — shard-local counters, aggregated off the hot path — with the
/// additional property that the debug-only half disappears from the release
/// binary instead of costing two `Cell` updates per I/O operation.
#[derive(Debug, Default)]
pub(crate) struct ResourceLedger {
    leases_acquired: Cell<u64>,
    leases_released: Cell<u64>,
    ops_acquired: Cell<u64>,
    ops_released: Cell<u64>,
}

impl ResourceLedger {
    // Each counter mutation is gated on `cfg!(any(test, debug_assertions))`.
    // That is a compile-time constant, so the release build folds the branch
    // away and the four `Cell` fields are never written — the call sites keep
    // one uniform shape while the release hot path stays byte-identical to a
    // build without this module. `cfg(test)` keeps the counters live for a
    // `cargo test --release --lib` run, where `debug_assertions` is off but the
    // test-gated asserts still want a populated ledger.

    /// Count one lease installed into the backend lease table.
    #[inline]
    pub(crate) fn lease_acquired(&self) {
        if cfg!(any(test, debug_assertions)) {
            self.leases_acquired.set(self.leases_acquired.get() + 1);
        }
    }

    /// Count one lease removed from the backend lease table.
    #[inline]
    pub(crate) fn lease_released(&self) {
        if cfg!(any(test, debug_assertions)) {
            self.leases_released.set(self.leases_released.get() + 1);
        }
    }

    /// Count one operation admitted into the backend pending set.
    #[inline]
    pub(crate) fn op_acquired(&self) {
        if cfg!(any(test, debug_assertions)) {
            self.ops_acquired.set(self.ops_acquired.get() + 1);
        }
    }

    /// Count one operation removed from the backend pending set.
    #[inline]
    pub(crate) fn op_released(&self) {
        if cfg!(any(test, debug_assertions)) {
            self.ops_released.set(self.ops_released.get() + 1);
        }
    }

    /// Assert both balance equations against the backend's live table counts.
    ///
    /// Debug/test-build only and free in release: `cfg!(any(test,
    /// debug_assertions))` is a compile-time constant, so callers pass live
    /// counts produced by table scans inside the same gated block and the
    /// scans are eliminated entirely from release builds.
    #[inline]
    pub(crate) fn assert_balanced(
        &self,
        live_leases: usize,
        live_ops: usize,
        context: &'static str,
    ) {
        if cfg!(any(test, debug_assertions)) {
            let (acquired, released) = (self.leases_acquired.get(), self.leases_released.get());
            debug_assert!(
                acquired as i128 - released as i128 == live_leases as i128,
                "descriptor lease ledger imbalance at {context}: acquired={acquired} released={released} in_flight={live_leases} (expected released == acquired - in_flight)"
            );
            let (acquired, released) = (self.ops_acquired.get(), self.ops_released.get());
            debug_assert!(
                acquired as i128 - released as i128 == live_ops as i128,
                "pending op ledger imbalance at {context}: acquired={acquired} released={released} in_flight={live_ops} (expected released == acquired - in_flight)"
            );
        }
    }

    /// Owner-published balance snapshot for termination reporting.
    /// `live_*` come from the same owner-thread table scans as the asserts.
    #[inline]
    pub(crate) fn snapshot(&self, live_leases: usize, live_ops: usize) -> ResourceBalanceSnapshot {
        ResourceBalanceSnapshot {
            descriptor_leases_acquired: self.leases_acquired.get(),
            descriptor_leases_released: self.leases_released.get(),
            descriptor_leases_held: live_leases as u64,
            pending_ops_acquired: self.ops_acquired.get(),
            pending_ops_released: self.ops_released.get(),
            pending_ops_live: live_ops as u64,
        }
    }
}

/// Pins the balance equation itself — the oracle half of the live invariant.
///
/// These are pure `Cell` arithmetic: no socket, fd, thread, sleep or clock, so
/// they stay inside the Tier 1 negative list while still pinning the exact
/// failure mode the equation exists for (a release path that mutates the
/// backend table without counting, or a count with no table transition).
#[cfg(all(test, debug_assertions))]
mod resource_ledger_tests {
    use super::ResourceLedger;

    #[test]
    fn snapshot_quiescence_requires_balance_and_emptiness() {
        let ledger = ResourceLedger::default();
        ledger.lease_acquired();
        ledger.op_acquired();

        // Mid-stream: one lease and one op in flight is the *legal* in-flight
        // set, so the equation holds and must not fire.
        ledger.assert_balanced(1, 1, "unit-test mid-stream");
        let mid = ledger.snapshot(1, 1);
        assert_eq!(mid.descriptor_leases_acquired, 1);
        assert_eq!(mid.descriptor_leases_released, 0);
        assert_eq!(mid.descriptor_leases_held, 1);
        assert_eq!(mid.pending_ops_acquired, 1);
        assert_eq!(mid.pending_ops_live, 1);
        assert!(
            !mid.is_balanced_and_empty(),
            "a live in-flight set is not quiescence: {mid:?}"
        );

        // Terminal reclaim of both resources is quiescence.
        ledger.lease_released();
        ledger.op_released();
        ledger.assert_balanced(0, 0, "unit-test quiescent");
        let done = ledger.snapshot(0, 0);
        assert_eq!(done.descriptor_leases_acquired, 1);
        assert_eq!(done.descriptor_leases_released, 1);
        assert_eq!(done.pending_ops_released, 1);
        assert!(
            done.is_balanced_and_empty(),
            "expected quiescence: {done:?}"
        );
    }

    #[test]
    #[should_panic(expected = "descriptor lease ledger imbalance at unit-test drain tail")]
    fn release_path_that_clears_the_table_without_counting_trips_the_equation() {
        let ledger = ResourceLedger::default();
        ledger.lease_acquired();
        ledger.lease_acquired();
        ledger.lease_released();
        // Two installs, one counted reclaim, one entry still in the table:
        // exactly the legal same-shape state, so this must be silent.
        ledger.assert_balanced(1, 0, "unit-test drain tail");
        // The second entry is gone from the table but was never counted as a
        // release — the pairing drift this oracle exists to catch.
        ledger.assert_balanced(0, 0, "unit-test drain tail");
    }

    #[test]
    #[should_panic(expected = "pending op ledger imbalance at unit-test park tail")]
    fn counted_release_without_an_admission_trips_the_equation() {
        let ledger = ResourceLedger::default();
        ledger.op_released();
        ledger.assert_balanced(0, 0, "unit-test park tail");
    }

    #[test]
    #[should_panic(expected = "pending op ledger imbalance at unit-test park tail")]
    fn pending_set_entry_added_without_counting_trips_the_equation() {
        let ledger = ResourceLedger::default();
        ledger.assert_balanced(0, 1, "unit-test park tail");
    }
}

/// The core asynchronous I/O backend trait.
///
/// Each CPU thread will own an instance of a type that implements this trait.
/// This design follows the thread-per-core model, avoiding locks within the
/// I/O backend implementation.
pub trait IoProvider: 'static {
    /// The type of completion event returned by the backend.
    type Completion;

    /// Submits an I/O operation to the backend.
    ///
    /// This method is non-blocking. A successful admission returns a unique
    /// `IoToken` to track the operation; rejected operations return an error
    /// without allocating a token or completion slot.
    fn submit(&self, op: Op) -> Result<IoToken, IoError>;

    fn uses_completion_io(&self) -> bool {
        false
    }

    /// Submit using descriptor ownership already imported by a shard-local
    /// resource. Backends that do not specialize this path retain the existing
    /// correctness-first per-operation lease behavior.
    fn submit_with_descriptor(
        &self,
        op: Op,
        _descriptor: DescriptorLease,
    ) -> Result<IoToken, IoError> {
        self.submit(op)
    }

    /// Drain completed I/O operations from the backend.
    ///
    /// This method is non-blocking. Returns `Poll::Ready` with completed
    /// operations, or `Poll::Pending` if none are available.
    /// Note: completion-based (io_uring/IOCP), not poll-based (epoll).
    fn drain_completions(&self) -> Poll<Vec<Self::Completion>>;

    /// Drain completed operations into a caller-provided buffer.
    ///
    /// Backends should prefer this path when the caller can reuse allocation.
    /// The default implementation falls back to `drain_completions()`.
    fn drain_completions_into(&self, completions: &mut Vec<Self::Completion>) -> Poll<()> {
        match self.drain_completions() {
            Poll::Ready(mut drained) => {
                completions.append(&mut drained);
                Poll::Ready(())
            }
            Poll::Pending => Poll::Pending,
        }
    }

    /// Flush any pending submissions to the kernel.
    /// Called at event loop boundaries to batch-submit SQEs.
    fn flush(&self) {}

    /// Number of SQEs currently queued but not yet submitted.
    /// Used by hot loops to tell whether a poll actually produced new work.
    fn pending_submission_count(&self) -> usize {
        0
    }

    /// Number of accepted operations/results that still require owner-thread
    /// drain before the driver can be reclaimed during graceful shutdown.
    fn pending_operation_count(&self) -> usize {
        0
    }

    /// Number of descriptors retained by accepted operations or completion
    /// queues. Queried only during owner-thread termination reporting.
    fn retained_descriptor_count(&self) -> usize {
        0
    }

    /// Owner-thread acquire/release balance for descriptor leases and pending
    /// operations, published once at worker exit into
    /// [`crate::multicore::CoreTerminationSnapshot`]. See [`ResourceLedger`]
    /// for the equations. Queried only after the owner stopped mutating its
    /// tables; the default is a trivially balanced, empty ledger.
    fn resource_balance(&self) -> ResourceBalanceSnapshot {
        ResourceBalanceSnapshot::default()
    }

    /// Request owner-thread cancellation while retaining operation resources
    /// until the backend publishes its terminal cancellation CQE.
    fn cancel(&self, _token: IoToken) -> bool {
        false
    }

    /// Whether this backend already holds a terminal completion result for `token`
    /// (e.g. in a multishot result queue whose terminal CQE was drained).
    fn has_terminal_completion(&self, _token: IoToken) -> bool {
        false
    }

    /// Notify the backend that the cpu-side completion slot for `token` was
    /// fully consumed and cleared, so the token's slot index may be reissued
    /// inside a future `IoToken`.
    ///
    /// Called only from the owning shard thread, and only after the slot's
    /// waker, completion, and pending-task state has been consumed or dropped
    /// and its `token_id` zeroed — a released index can therefore never carry
    /// data for the token that released it. Backends with monotonic tokens
    /// (mio/kqueue) keep the default no-op: their slot indices are never
    /// reused. The io_uring backend overrides this to recycle cpu-side slot
    /// indices, keeping `CpuIoState::io_slots` bounded by peak in-flight
    /// operations instead of cumulative operations (ledger #45).
    fn recycle_io_slot(&self, _token: IoToken) {}

    /// Whether `token`'s identity is still the live generation its backend
    /// ledger names for the slot. The real backends (io_uring, and mio
    /// where it reissues recycled identities) keep a per-slot generation
    /// table: allocation installs it, `recycle_io_slot` zeroes it, and a
    /// later reissue bumps it. Once released, the identity is dead even
    /// though its cpu-side slot may still be waiting for a late consumer
    /// to notice — and must never be stamped back in (see
    /// `cancel_and_discard`).
    ///
    /// Backends that never reissue a slot index (the default) keep the
    /// trivially-live answer: their token generations are never recycled,
    /// so no identity can be dead while a slot still names it.
    fn is_live_iotoken(&self, _token: IoToken) -> bool {
        true
    }

    /// Request cancellation for every accepted operation during owner-local
    /// escalation. Resources remain backend-owned until terminal drain or
    /// backend destruction after the bounded escalation window.
    fn cancel_all(&self) {}

    /// Park the thread, blocking for completions or timeout.
    /// Returns the number of available completions.
    fn park(&self, _timeout: Duration) -> usize {
        0
    }

    /// Drain and reset park-specific flush metrics.
    ///
    /// Used by the runtime to separate normal event-loop flush cost from
    /// flushes that happen right before blocking in park().
    fn take_park_flush_stats(&self) -> (u64, u64, u64) {
        (0, 0, 0)
    }

    /// Pop a multi-shot accept result for the given token.
    /// Returns None for non-accept ops or when no result is available.
    fn pop_accept_result(&self, _token: IoToken) -> Option<Result<CompletionKind, IoError>> {
        None
    }

    /// Whether `Op::RecvMultishot` is admitted and long-lived multishot
    /// receive completions are delivered for this backend. Readiness
    /// backends never enable it; io_uring enables it only when a provided
    /// buffer ring was successfully registered at backend creation.
    fn supports_multishot_recv(&self) -> bool {
        false
    }

    /// Pop one queued multishot-receive result for the given arm token,
    /// releasing the ring buffer that the result held (if any) back to the
    /// kernel. FIFO order: data CQEs first, the terminal result last.
    fn pop_multishot_recv_result(
        &self,
        _token: IoToken,
    ) -> Option<Result<CompletionKind, IoError>> {
        None
    }

    /// Discard and recycle any queued multishot-receive results or markers
    /// for the given token, returning any held ring buffers to the pool.
    fn discard_multishot_recv_queue(&self, _token: IoToken) {}

    /// Whether Accept operations stay armed after a completion.
    fn supports_multishot_accept(&self) -> bool {
        false
    }

    /// Whether accepted TCP streams are already created in non-blocking mode.
    fn accepted_streams_are_nonblocking(&self) -> bool {
        false
    }

    /// Fused CQE processing: iterate completions and process them inline
    /// (write to slot + wake task) without an intermediate Vec.
    /// Processes up to `batch_limit` CQEs per call.
    /// Returns `(processed_completions, saw_wakeup_poll_completion, wakeups)`.
    ///
    /// # Safety
    ///
    /// Must be called from the owning CPU thread.
    unsafe fn drain_completions_fused(
        &self,
        _wakeup_poll_token: Option<IoToken>,
        _batch_limit: usize,
    ) -> (usize, bool, usize) {
        (0, false, 0)
    }

    /// Returns an optional cross-thread interrupt callback for backends (like mio/kqueue)
    /// that need explicit signaling to interrupt a blocking kernel poll.
    fn interrupt_waker(&self) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
        None
    }
}

/// Concrete context wrapping the thread-local I/O backend for reactor operations.
///
/// In production, `IoContext` wraps the thread-affine [`IoProvider`] instance
/// for the current worker core.
pub struct IoContext<'a> {
    backend: &'a dyn IoProvider<Completion = (IoToken, Result<CompletionKind, IoError>)>,
}

impl<'a> IoContext<'a> {
    /// Create a new `IoContext` borrowing the given I/O backend.
    #[inline]
    pub fn new(
        backend: &'a dyn IoProvider<Completion = (IoToken, Result<CompletionKind, IoError>)>,
    ) -> Self {
        Self { backend }
    }

    /// Access the underlying I/O backend.
    #[inline]
    pub fn backend(
        &self,
    ) -> &dyn IoProvider<Completion = (IoToken, Result<CompletionKind, IoError>)> {
        self.backend
    }

    /// Park the worker thread, blocking until completions arrive or the timeout expires.
    #[inline]
    pub fn park(&self, timeout: Duration) -> usize {
        self.backend.park(timeout)
    }

    /// Flush any pending I/O submissions to the kernel.
    #[inline]
    pub fn flush(&self) {
        self.backend.flush();
    }

    /// Number of accepted operations that still require owner-thread drain.
    #[inline]
    pub fn pending_operation_count(&self) -> usize {
        self.backend.pending_operation_count()
    }

    /// Retrieve and clear park-specific flush metrics: `(flushes, total_us, max_us)`.
    #[inline]
    pub fn take_park_flush_stats(&self) -> (u64, u64, u64) {
        self.backend.take_park_flush_stats()
    }
}

/// Seam for driving the worker event loop and reactor.
///
/// In production, [`DefaultEventLoopDriver`] wraps [`IoContext`] to drive real OS
/// I/O via io_uring/kqueue/epoll. In tests and simulations, [`SimulatedLoopDriver`]
/// advances virtual time steps and simulates completion events without OS park or sleep.
pub trait EventLoopDriver {
    /// Park or poll the reactor for completions or timeout.
    ///
    /// Returns the number of completions processed / available.
    fn park(&mut self, timeout: Duration) -> usize;

    /// Flush pending I/O submissions to the kernel or reactor.
    fn flush(&mut self) {}

    /// Current timestamp (real wall-clock or virtual logical time).
    fn now(&self) -> Instant {
        Instant::now()
    }

    /// Retrieve and clear park-specific flush statistics: `(flushes, total_us, max_us)`.
    fn take_park_flush_stats(&mut self) -> (u64, u64, u64) {
        (0, 0, 0)
    }

    /// Total number of times `park` was invoked.
    fn park_count(&self) -> u64 {
        0
    }

    /// Pending operations in the reactor.
    fn pending_operation_count(&self) -> usize {
        0
    }
}

/// Default production event loop driver wrapping [`IoContext`].
///
/// Zero-cost, zero-overhead: inlines directly to the underlying `IoProvider`.
pub struct DefaultEventLoopDriver<'a> {
    io_context: IoContext<'a>,
    park_count: u64,
}

impl<'a> DefaultEventLoopDriver<'a> {
    /// Create a new driver wrapping the given `IoContext`.
    #[inline]
    pub fn new(io_context: IoContext<'a>) -> Self {
        Self {
            io_context,
            park_count: 0,
        }
    }

    /// Reference to the inner `IoContext`.
    #[inline]
    pub fn io_context(&self) -> &IoContext<'a> {
        &self.io_context
    }
}

impl<'a> EventLoopDriver for DefaultEventLoopDriver<'a> {
    #[inline]
    fn park(&mut self, timeout: Duration) -> usize {
        self.park_count += 1;
        self.io_context.park(timeout)
    }

    #[inline]
    fn flush(&mut self) {
        self.io_context.flush();
    }

    #[inline]
    fn now(&self) -> Instant {
        Instant::now()
    }

    #[inline]
    fn take_park_flush_stats(&mut self) -> (u64, u64, u64) {
        self.io_context.take_park_flush_stats()
    }

    #[inline]
    fn park_count(&self) -> u64 {
        self.park_count
    }

    #[inline]
    fn pending_operation_count(&self) -> usize {
        self.io_context.pending_operation_count()
    }
}

impl<'a> EventLoopDriver for IoContext<'a> {
    #[inline]
    fn park(&mut self, timeout: Duration) -> usize {
        self.backend.park(timeout)
    }

    #[inline]
    fn flush(&mut self) {
        self.backend.flush();
    }

    #[inline]
    fn now(&self) -> Instant {
        Instant::now()
    }

    #[inline]
    fn take_park_flush_stats(&mut self) -> (u64, u64, u64) {
        self.backend.take_park_flush_stats()
    }

    #[inline]
    fn park_count(&self) -> u64 {
        0
    }

    #[inline]
    fn pending_operation_count(&self) -> usize {
        self.backend.pending_operation_count()
    }
}

/// Simulated event loop driver for tests and simulation models.
///
/// Advances virtual logical time steps and provides synthetic completion counts
/// without invoking OS park or sleeping.
#[derive(Debug, Clone)]
pub struct SimulatedLoopDriver {
    current_time: Instant,
    virtual_step: Duration,
    park_count: u64,
    flush_count: u64,
    synthetic_completions: VecDeque<usize>,
    pending_ops: usize,
    park_flushes: (u64, u64, u64),
}

impl SimulatedLoopDriver {
    /// Create a new simulated driver starting at current instant.
    pub fn new() -> Self {
        Self {
            current_time: Instant::now(),
            virtual_step: Duration::from_millis(1),
            park_count: 0,
            flush_count: 0,
            synthetic_completions: VecDeque::new(),
            pending_ops: 0,
            park_flushes: (0, 0, 0),
        }
    }

    /// Create with a custom virtual time step duration.
    pub fn with_step(step: Duration) -> Self {
        Self {
            virtual_step: step,
            ..Self::new()
        }
    }

    /// Feed a synthetic completion event count to be returned by future `park()` calls.
    pub fn feed_completions(&mut self, count: usize) {
        self.synthetic_completions.push_back(count);
    }

    /// Set simulated pending operation count.
    pub fn set_pending_operations(&mut self, count: usize) {
        self.pending_ops = count;
    }

    /// Advance virtual time manually by a duration.
    pub fn advance_time(&mut self, duration: Duration) {
        self.current_time += duration;
    }

    /// Total flushes requested.
    pub fn flush_count(&self) -> u64 {
        self.flush_count
    }

    /// Current virtual time.
    pub fn virtual_time(&self) -> Instant {
        self.current_time
    }

    /// Current timestamp.
    pub fn now(&self) -> Instant {
        self.current_time
    }

    /// Total number of times `park` was invoked.
    pub fn park_count(&self) -> u64 {
        self.park_count
    }

    /// Configure park flush metrics returned by `take_park_flush_stats`.
    pub fn set_park_flush_stats(&mut self, stats: (u64, u64, u64)) {
        self.park_flushes = stats;
    }
}

impl Default for SimulatedLoopDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLoopDriver for SimulatedLoopDriver {
    fn park(&mut self, timeout: Duration) -> usize {
        self.park_count += 1;
        // Advance logical virtual time without calling OS sleep or park
        let step = if timeout < self.virtual_step {
            timeout
        } else {
            self.virtual_step
        };
        self.current_time += step;
        self.synthetic_completions.pop_front().unwrap_or(0)
    }

    fn flush(&mut self) {
        self.flush_count += 1;
    }

    fn now(&self) -> Instant {
        self.current_time
    }

    fn take_park_flush_stats(&mut self) -> (u64, u64, u64) {
        let stats = self.park_flushes;
        self.park_flushes = (0, 0, 0);
        stats
    }

    fn park_count(&self) -> u64 {
        self.park_count
    }

    fn pending_operation_count(&self) -> usize {
        self.pending_ops
    }
}

/// A no-op implementation of [`IoProvider`] for tests and synthetic simulation.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopIoProvider;

impl IoProvider for NoopIoProvider {
    type Completion = (IoToken, Result<CompletionKind, IoError>);

    fn submit(&self, _op: Op) -> Result<IoToken, IoError> {
        Ok(IoToken::from_id(1))
    }

    fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
        Poll::Pending
    }

    fn drain_completions_into(&self, _completions: &mut Vec<Self::Completion>) -> Poll<()> {
        Poll::Pending
    }

    fn park(&self, _timeout: Duration) -> usize {
        0
    }
}

/// Backend-neutral mirror of `struct open_how` (`openat2(2)`). The
/// io_uring backend transcodes it into `types::OpenHow` and the mio
/// backend into `libc::open_how`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendOpenHow {
    pub flags: u64,
    pub mode: u64,
    pub resolve: u64,
}

/// One `futex_waitv` arm: a futex word address, the expected value,
/// and futex2 flags. Backend-neutral (both backends transcode it).
#[derive(Debug, Clone, Copy)]
pub struct FutexWaitVEntry {
    pub addr: usize,
    pub val: u64,
    pub futex_flags: u32,
}

/// Represents a specific I/O operation to be performed.
#[derive(Debug, Clone)]
pub enum Op {
    Accept {
        fd: i32,
    },
    Read {
        fd: i32,
        offset: u64,
        len: usize,
    },
    WriteStatic {
        fd: i32,
        data: &'static [u8],
    },
    Fsync {
        fd: i32,
    },
    /// Flush file data without the metadata that `fsync(2)` also guarantees.
    ///
    /// `fdatasync(2)` still flushes the metadata required to read the data
    /// back (file size, block extent); it does not promise mtime durability.
    /// Callers that do not need mtime to survive a crash should prefer this.
    Fdatasync {
        fd: i32,
    },
    /// Half-close a socket (`shutdown(2)` / `IORING_OP_SHUTDOWN`). `how` is
    /// the raw `SHUT_RD`/`SHUT_WR`/`SHUT_RDWR` word. Carries the descriptor
    /// lease like every fd op: the lease pins the socket identity to
    /// terminal completion.
    /// Architecture audit: shard-local `PendingOp` only (uring) or the
    /// bounded thread pool (mio); no shared state, locks, atomics, runtime
    /// creation, blocking calls on the owner thread, or cross-core traffic.
    Shutdown {
        fd: i32,
        how: i32,
    },
    /// Allocate or deallocate file space (`fallocate(2)` /
    /// `IORING_OP_FALLOCATE`). `mode` is the raw `fallocate` mode word
    /// (0 = allocate and extend the file size as needed).
    /// Architecture audit: shard-local `PendingOp` only, descriptor lease
    /// keeps the fd identity pinned to terminal completion; no shared
    /// state, locks, atomics, runtime creation, blocking calls on the
    /// owner thread, or cross-core traffic.
    Fallocate {
        fd: i32,
        offset: u64,
        len: u64,
        mode: i32,
    },
    /// Initiate writeback of dirty pages in a byte range
    /// (`sync_file_range(2)` / `IORING_OP_SYNC_FILE_RANGE`). `flags` is the
    /// raw syscall flag word. `nbytes` is `u32` because that is the width
    /// of the io_uring SQE length field for this opcode; both backends
    /// therefore share identical range semantics (`0` means through EOF,
    /// exactly as the syscall defines it).
    /// Architecture audit: same shard-local pending-op/lease shape as
    /// `Fallocate`; no new channels, locks, or cross-core traffic.
    SyncFileRange {
        fd: i32,
        offset: u64,
        nbytes: u32,
        flags: u32,
    },
    /// `statx(2)` / `IORING_OP_STATX` on this descriptor with an empty
    /// path and `AT_EMPTY_PATH` (the descriptor is the subject). `mask`
    /// is the raw `STATX_*` request word; the completion carries an owned
    /// snapshot, never a pointer into backend storage.
    /// Architecture audit: shard-local `PendingOp` only, descriptor lease
    /// pins fd identity to terminal completion; no new channels, locks,
    /// atomics, runtime creation, or cross-core traffic.
    Statx {
        fd: i32,
        mask: u32,
    },
    /// Resize the file (`ftruncate(2)` / `IORING_OP_FTRUNCATE`).
    /// Architecture audit: same shard-local pending-op/lease shape as
    /// `Fallocate`; no new channels, locks, or cross-core traffic.
    Ftruncate {
        fd: i32,
        len: u64,
    },
    /// Declare an access pattern (`posix_fadvise(2)` /
    /// `IORING_OP_FADVISE`). `len == 0` means through EOF, exactly as
    /// the syscall defines it. Advice is a hint: the kernel may ignore
    /// it, but an invalid advice word is an error, not a silent no-op.
    /// Architecture audit: same shard-local pending-op/lease shape as
    /// `Ftruncate`; no new channels, locks, or cross-core traffic.
    Fadvise {
        fd: i32,
        offset: u64,
        len: u64,
        advice: i32,
    },
    /// Memory access advice (`madvise(2)` / `IORING_OP_MADVISE`).
    /// Unlike the file ops this carries no fd and takes no descriptor
    /// lease: the range is the caller's proof, not a registered
    /// descriptor. The completion is only valid while the range stays
    /// valid, which the caller guarantees for the whole await.
    /// Architecture audit: shard-local pending op only; no new channels,
    /// locks, atomics, runtime creation, blocking calls, or cross-core
    /// traffic.
    Madvise {
        addr: usize,
        len: usize,
        advice: i32,
    },
    /// Delete a name (`unlinkat(2)` / `IORING_OP_UNLINKAT`) relative to
    /// `dirfd` (`AT_FDCWD` for cwd-relative and absolute paths). `flags`
    /// is the raw `AT_REMOVEDIR` word: with it a directory may be
    /// removed, without it only files/symlinks. The path bytes are
    /// owned by the op (`CString`); the kernel reads them until the
    /// terminal completion, so ownership rides the pending op exactly
    /// like `WriteVectored`'s iovecs.
    /// Architecture audit: shard-local pending op plus owned path
    /// storage only; no new channels, locks, atomics, runtime creation,
    /// blocking calls on the shard thread, or cross-core traffic. No
    /// descriptor lease: `dirfd` here is a path anchor, not a leased
    /// file descriptor (the caller keeps it valid for the await, same
    /// proof as `Madvise`'s range).
    UnlinkAt {
        dirfd: i32,
        path: std::ffi::CString,
        flags: i32,
    },
    /// Create a directory (`mkdirat(2)` / `IORING_OP_MKDIRAT`) relative
    /// to `dirfd` with raw `mode` permissions (subject to umask).
    /// Architecture audit: same shard-local pending-op/path-storage
    /// shape as `UnlinkAt`; no lease, locks, or cross-core traffic.
    MkdirAt {
        dirfd: i32,
        path: std::ffi::CString,
        mode: u32,
    },
    /// Move a name (`renameat2(2)` with no extra flags /
    /// `IORING_OP_RENAMEAT`) from `oldpath` under `olddirfd` to
    /// `newpath` under `newdirfd`. Both path byte strings are owned by
    /// the op for exactly the kernel-visible lifetime (same rule as
    /// `UnlinkAt`); the two dirfd anchors are caller-kept-valid for
    /// the await (`AT_FDCWD` from the public API). No descriptor lease:
    /// anchors are not leased file descriptors.
    /// Architecture audit: shard-local pending op plus two owned path
    /// allocations only; no new channels, locks, atomics, runtime
    /// creation, blocking calls on the shard thread, or cross-core
    /// traffic.
    RenameAt {
        olddirfd: i32,
        oldpath: std::ffi::CString,
        newdirfd: i32,
        newpath: std::ffi::CString,
    },
    /// Create a hard link (`linkat(2)` / `IORING_OP_LINKAT`) without
    /// `AT_SYMLINK_FOLLOW`: the link names the path itself, never the
    /// referent the kernel would have to guess at. Same ownership and
    /// audit shape as `RenameAt`.
    LinkAt {
        olddirfd: i32,
        oldpath: std::ffi::CString,
        newdirfd: i32,
        newpath: std::ffi::CString,
    },
    /// Create a symbolic link (`symlinkat(2)` / `IORING_OP_SYMLINKAT`):
    /// `target` bytes are stored verbatim as the link contents (they
    /// are not resolved, opened, or validated), `linkpath` is created
    /// under `newdirfd`. Same ownership shape as `RenameAt`.
    SymlinkAt {
        target: std::ffi::CString,
        newdirfd: i32,
        linkpath: std::ffi::CString,
    },
    /// Open a file by path (`openat(2)` / `IORING_OP_OPENAT`): the
    /// completion owns the freshly opened descriptor, which the caller
    /// must immediately take ownership of — it is not registered with
    /// any backend table. `flags` must already contain `O_NONBLOCK`
    /// (the `AsyncFile` nonblocking invariant); `mode` applies only
    /// when `O_CREAT` is present. No lease: there is no caller-owned
    /// descriptor yet, and the `dirfd` anchor is caller-kept-valid
    /// (`AT_FDCWD` from the public API).
    /// Architecture audit: shard-local pending op plus one owned path
    /// allocation; the new descriptor is born inside the completion
    /// value and moved straight into the caller's `RegisteredDescriptor`
    /// — no backend registry, no locks, no atomics, no runtime creation,
    /// no blocking calls on the shard thread, no cross-core traffic.
    OpenAt {
        dirfd: i32,
        path: std::ffi::CString,
        flags: i32,
        mode: u32,
    },
    /// `openat2(2)` / `IORING_OP_OPENAT2`. Like `OpenAt`, but the
    /// resolver policy rides along in a backend-owned `how` copy.
    /// No lease: no caller-owned descriptor exists yet.
    /// Architecture audit: shard-local pending op plus owned path/how
    /// allocations only; no shared state, locks, atomics, runtime
    /// creation, blocking calls on the shard thread, or cross-core traffic.
    OpenAt2 {
        dirfd: i32,
        path: std::ffi::CString,
        how: BackendOpenHow,
    },
    /// `pipe2(2)` / `IORING_OP_PIPE`. Creates a connected pipe pair in
    /// one backend operation; both descriptors are born inside the
    /// completion (mirroring `OpenAt`). No lease: no caller-owned
    /// descriptor exists yet.
    /// Architecture audit: shard-local pending op plus one owned
    /// two-fd array only; no shared state, locks, atomics, runtime
    /// creation, blocking calls on the shard thread, or cross-core traffic.
    Pipe {
        flags: u32,
    },
    /// Create a listening TCP socket end-to-end (socket+bind+listen) as
    /// one backend operation: the descriptor is born inside the
    /// completion (mirroring `OpenAt`) and is never registered with any
    /// backend table. `backlog` is the listen queue depth (the
    /// listener capacity constant at the public API); `reuse_port`
    /// requests `SO_REUSEPORT` (one listener per shard). No lease: no
    /// caller-owned descriptor exists yet.
    /// Architecture audit: shard-local pending op plus one address;
    /// sockopt configuration runs inside the backend's existing
    /// thread-pool job (epoll) or not at all (io_uring `Bind`/`Listen`
    /// SQEs carry no sockopts, so configuration is a backend-side
    /// constant), no locks, no atomics, no runtime creation, no
    /// blocking calls on the shard thread, no cross-core traffic.
    SocketBindListener {
        addr: std::net::SocketAddr,
        backlog: i32,
        reuse_port: bool,
    },
    /// Move bytes between two descriptors in-kernel (`splice(2)`):
    /// `len` bytes from `fd_in` at `off_in` to `fd_out` at `off_out`
    /// (either offset may be -1 for stream-style position tracking).
    /// `flags` is the raw `SPLICE_F_*` word.
    ///
    /// The first dual-descriptor operation in this layer: BOTH ends
    /// must stay alive for the whole flight, so it takes two leases.
    /// The caller supplies the `fd_in` lease via `submit_with_descriptor`
    /// (the primary lease, exactly like every other fd op); the
    /// backend acquires the `fd_out` lease itself by `dup` at submit
    /// and holds it in the second lease table until the terminal CQE,
    /// so an abandoned future or a closed target can never recycle
    /// either descriptor number mid-flight.
    /// Architecture audit: shard-local pending op plus two leases
    /// (one caller-supplied, one backend-duped); no shared state, no
    /// locks, no atomics, no runtime creation, no blocking calls on
    /// the shard thread, no cross-core traffic.
    Splice {
        fd_in: i32,
        off_in: i64,
        fd_out: i32,
        off_out: i64,
        len: u32,
        flags: u32,
    },
    /// `tee(2)`: like `Splice` but without consuming `fd_in` and
    /// without offsets (both ends are pipes). Same dual-lease shape:
    /// primary lease covers `fd_in`, backend holds the dup'ed second
    /// lease for `fd_out` until the terminal CQE.
    /// Architecture audit: shard-local pending op plus two leases;
    /// no shared state, locks, atomics, runtime creation, blocking
    /// calls on the shard thread, or cross-core traffic.
    Tee {
        fd_in: i32,
        fd_out: i32,
        len: u32,
        flags: u32,
    },
    /// `waitid(P_PIDFD, id, infop, options)`: `fd` is the pidfd; the
    /// kernel writes a `siginfo_t` into backend-owned storage which
    /// the terminal completion copies field-wise into
    /// `CompletionKind::WaitId`. The pidfd rides the primary lease.
    /// Architecture audit: shard-local pending op plus one lease;
    /// no shared state, locks, atomics, runtime creation, blocking
    /// calls on the shard thread, or cross-core traffic.
    WaitId {
        fd: i32,
        options: i32,
    },
    /// `IORING_OP_FUTEX_WAIT` (futex2 form): wait while `*addr == val`
    /// (mask-matched). No descriptor; the address is caller-owned
    /// shared memory whose lifetime is the caller's proof obligation,
    /// mirroring `Madvise`. Terminal `CompletionKind::FutexWait`.
    /// Architecture audit: shard-local pending op; no shared state,
    /// locks, atomics, runtime creation, blocking calls on the shard
    /// thread, or cross-core traffic. Backend-internal.
    FutexWait {
        addr: usize,
        val: u64,
        mask: u64,
        futex_flags: u32,
    },
    /// `IORING_OP_FUTEX_WAKE` (futex2 form): wake up to `val` waiters
    /// whose bitset intersects `mask`. Terminal carries the woken
    /// count. Same audit shape as `FutexWait`.
    FutexWake {
        addr: usize,
        val: u64,
        mask: u64,
        futex_flags: u32,
    },
    /// `IORING_OP_FUTEX_WAITV`: wait on several futex words at once;
    /// the terminal CQE result is the index of the woken entry. The
    /// entries are copied into backend-owned storage at submit (the
    /// caller's slice is not retained): the pending op owns the array
    /// the kernel reads. Same audit shape as `FutexWait`.
    FutexWaitV {
        entries: Vec<FutexWaitVEntry>,
    },
    /// `fsetxattr(fd, name, value, flags)`: the name and value bytes
    /// are backend-owned copies for the flight (the SQE names them);
    /// `fd` rides the primary lease. Architecture audit: shard-local
    /// pending op + descriptor lease only; no shared state, locks,
    /// atomics, runtime creation, blocking calls on the shard thread,
    /// or cross-core traffic.
    SetXattr {
        fd: i32,
        name: std::ffi::CString,
        value: Vec<u8>,
        flags: i32,
    },
    /// `fgetxattr(fd, name, buf, buf_len)`: kernel fills a
    /// backend-owned buffer of `buf_len` bytes; terminal carries the
    /// copied-out value (shorter than the buffer when the value fits,
    /// the required size when `buf_len == 0`).
    GetXattr {
        fd: i32,
        name: std::ffi::CString,
        buf_len: usize,
    },
    /// `fremovexattr(fd, name)`.
    RemoveXattr {
        fd: i32,
        name: std::ffi::CString,
    },
    /// `flistxattr(fd, buf, buf_len)`: same value shape as `GetXattr`
    /// (terminal carries the copied-out NUL-separated name list;
    /// `buf_len == 0` is the size probe).
    ListXattr {
        fd: i32,
        buf_len: usize,
    },
    /// `setxattr(path, name, value, flags)`: path twin of `SetXattr`
    /// (follows symlinks, like the syscall). No lease: there is no
    /// caller-owned descriptor; path bytes are owned by the op for
    /// the flight (same rule as `UnlinkAt`).
    SetXattrAt {
        path: std::ffi::CString,
        name: std::ffi::CString,
        value: Vec<u8>,
        flags: i32,
    },
    /// `getxattr(path, name, buf, buf_len)`: path twin of `GetXattr`
    /// with the same terminal shape.
    GetXattrAt {
        path: std::ffi::CString,
        name: std::ffi::CString,
        buf_len: usize,
    },
    /// Kernel-side relative timeout (`IORING_OP_TIMEOUT`, no count):
    /// the backend completes it with the kernel `ETIME` error once
    /// `duration` elapses. No descriptor and no lease: there is nothing
    /// to pin but a backend-owned timespec, which rides the pending op.
    /// This is the kernel-backed sibling of the timer wheel's
    /// `timer::sleep`; the linked form (`IORING_OP_LINK_TIMEOUT`) gets
    /// no public op because the existing `cancel(token)` contract
    /// already provides the timed-cancel promise on both backends
    /// (measured VM probe + pin in `tests/async_file_tests.rs`).
    /// Architecture audit: shard-local pending op only; no shared
    /// state, locks, atomics, runtime creation, blocking calls on the
    /// shard thread, or cross-core traffic.
    KernelTimeout {
        duration: std::time::Duration,
    },
    Close {
        fd: i32,
    },
    ReadFile {
        fd: i32,
        offset: u64,
        buffer: Buffer,
    },
    WriteFile {
        fd: i32,
        offset: u64,
        data: Buffer,
    },
    UdpRecv {
        fd: RawFd,
        buffer: Buffer,
    },
    UdpSend {
        fd: RawFd,
        data: Buffer,
        addr: SocketAddr,
    },
    UdpRecvVectored {
        fd: RawFd,
        iovecs: SmallVec<[Buffer; 4]>,
    },
    UdpSendVectored {
        fd: RawFd,
        iovecs: SmallVec<[Buffer; 4]>,
        addr: SocketAddr,
    },
    ReadVectored {
        fd: i32,
        buffers: SmallVec<[Buffer; 4]>,
    },
    /// Positioned vectored file write (`pwritev(2)` /
    /// `IORING_OP_WRITEV` with an offset). Distinct from the deleted TCP
    /// queued write vectored: this names one positioned kernel write whose
    /// completion reports a prefix length.
    /// Architecture audit: shard-local `PendingOp` only, descriptor lease
    /// pins fd identity to terminal completion; the IOV_MAX bound is
    /// enforced before submit so both backends reject identically. No new
    /// channels, locks, atomics, runtime creation, or cross-core traffic.
    WriteVectored {
        fd: i32,
        offset: u64,
        shards: SmallVec<[Buffer; 4]>,
    },
    Connect {
        fd: i32,
        addr: SocketAddr,
    },
    /// Pure readiness arm: register interest in `fd` and report the first event.
    ///
    /// Carries no payload, so it has no completion-scoped owner — which is
    /// exactly why it needs the RAII/type-state guard: arm it through
    /// [`crate::io::arm_readiness`] and you get a [`crate::io::ReadinessArm`]
    /// whose `Drop` retires the registration instead of abandoning it (D24 /
    /// findings #43). Submitting this variant directly is the unguarded escape
    /// hatch and must pair the token with an explicit cancel by hand; existing
    /// manual call sites are listed in `docs/review/runtime-safety-findings.md`
    /// #43 as the migration follow-up.
    PollAdd {
        fd: i32,
        events: u32,
        multishot: bool,
    },
    /// No-op operation for io_uring throughput benchmarking.
    Nop,
    ReadRent {
        fd: i32,
        buffer: Buffer,
    },
    WriteRent {
        fd: i32,
        data: Buffer,
    },
    /// Zero-copy send on a socket descriptor using `IORING_OP_SEND_ZC` (Linux 6.0+).
    ///
    /// The caller's rented [`Buffer`] is held by the backend until the kernel completes
    /// transmission and posts its memory release notification (`IORING_CQE_F_NOTIF`).
    /// Unconditionally executes zero-copy send without payload size branching.
    SendZc {
        fd: i32,
        data: Buffer,
    },
    /// Zero-copy msghdr send (`IORING_OP_SENDMSG_ZC`, Linux 6.1+).
    ///
    /// Twin of [`Op::SendZc`] with a destination address: the backend
    /// builds the `msghdr` (single iovec over `data`, `msg_name` copied
    /// into backend-owned storage) and holds the caller's rented
    /// [`Buffer`] until the terminal notification CQE. On the epoll
    /// backend this is a plain `sendmsg` loopback of the same promise
    /// (bytes written + buffer returned); zero-copy itself is a ring-only
    /// property and needs a real NIC to matter.
    SendMsgZc {
        fd: i32,
        data: Buffer,
        addr: Option<SocketAddr>,
    },
    /// Arm one long-lived multishot receive on `fd`.
    ///
    /// Requires the io_uring backend with a provided buffer ring
    /// (`MINISS_URING_BUF_RING`): the kernel rejects
    /// `IORING_RECV_MULTISHOT` at prep time unless the SQE carries
    /// `IOSQE_BUFFER_SELECT`, which is only satisfiable against a registered
    /// `IORING_REGISTER_PBUF_RING` group (kernel 5.19+). The arm posts one
    /// data CQE per receive (each carrying a buffer id from the group) and a
    /// final CQE without `IORING_CQE_F_MORE` on termination (peer close,
    /// ring exhausted, or error); re-arming is the caller's job.
    ///
    /// Readiness backends reject this variant with a clear error instead of
    /// silently degrading the semantics.
    RecvMultishot {
        fd: i32,
        buf_group: u16,
    },
    /// Arm one long-lived multishot read on `fd`
    /// (`IORING_OP_READ_MULTISHOT`, Linux 6.7+).
    ///
    /// File twin of [`Op::RecvMultishot`]: same provided-buffer-ring group,
    /// same queue-twice-then-EOF-marker completion stream, but the source
    /// is a regular file / pipe / block device and each CQE carries a
    /// positioned read into a ring buffer selected by the kernel. The
    /// offset advances by each delivered chunk inside the kernel; a
    /// zero-length final CQE is the EOF marker (empty `data` payload),
    /// exactly like the socket arm.
    ///
    /// Readiness backends reject this variant with a clear error.
    ReadMultishot {
        fd: i32,
        buf_group: u16,
        len: u32,
        offset: u64,
    },
    /// Install one registered-file slot as a fresh process fd
    /// (`IORING_OP_FIXED_FD_INSTALL`, Linux 6.8+).
    ///
    /// Ring-only half of the fixed-file pair: the slot named by `fd`
    /// must already be registered (here: installed by the backend's
    /// fixed-file table on first sight of a persistent lease), and the
    /// completion owns the newly created descriptor, exactly like
    /// `OpenAt`. `no_cloexec` writes `IORING_FIXED_FD_NO_CLOEXEC` into
    /// `install_fd_flags`. Requires the fixed-file feature on and
    /// kernel 6.8+; submits without support are refused at the
    /// scheduler, never queued. The readiness backend refuses
    /// explicitly (no registered-table notion); a plain `dup` is the
    /// documented substitute there.
    /// Architecture audit: shard-local pending op only; the new
    /// descriptor is born inside the completion value. No shared state,
    /// locks, atomics, runtime creation, blocking calls on the shard
    /// thread, or cross-core traffic.
    FixedFdInstall {
        fd: i32,
        no_cloexec: bool,
    },
}

/// A unique identifier for a submitted I/O operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IoToken {
    id: u64,
}

thread_local! {
    static TOKEN_COUNTER: Cell<u64> = const { Cell::new(1) };
}

impl Default for IoToken {
    fn default() -> Self {
        Self::new()
    }
}

impl IoToken {
    /// Creates a new `IoToken` from a thread-local counter.
    ///
    /// Tokens only need to be unique within the owning I/O backend. Keeping
    /// this counter thread-local avoids a cross-core atomic fetch_add on every
    /// I/O submission.
    pub fn new() -> Self {
        TOKEN_COUNTER.with(|counter| {
            let id = counter.get();
            counter.set(id.wrapping_add(1).max(1));
            Self { id }
        })
    }

    /// Returns the underlying `u64` ID of the token.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn from_id(id: u64) -> Self {
        Self { id }
    }

    /// Returns the shard-local table index encoded in this token.
    ///
    /// io_uring tokens pack a generation in the high 32 bits and the backend
    /// slab slot in the low 32 bits. Other backends currently use small
    /// monotonic IDs, so this is equivalent to `id()` for them.
    #[inline(always)]
    pub(crate) fn slot_index(&self) -> usize {
        (self.id as u32) as usize
    }

    /// Returns the generation encoded in the high 32 bits of this token.
    #[inline(always)]
    pub(crate) fn generation(&self) -> u32 {
        (self.id >> 32) as u32
    }
}

/// Describes the result of a successfully completed I/O operation.
use std::net::SocketAddr;

#[derive(Debug)]
pub enum CompletionKind {
    Accept {
        fd: OwnedFd,
        addr: Option<SocketAddr>,
    },
    Read {
        bytes_read: usize,
        data: Buffer,
    },
    Write {
        bytes_written: usize,
    },
    ReadVectored {
        bytes_read: usize,
        buffers: SmallVec<[Buffer; 4]>,
    },
    /// Terminal result of [`Op::WriteVectored`]. `shards` are the caller's
    /// buffers handed back whole; a short write is reported through
    /// `bytes_written` and never by truncating a shard.
    WriteVectored {
        bytes_written: usize,
        shards: SmallVec<[Buffer; 4]>,
    },
    Fsync,
    /// Terminal result of [`Op::Fdatasync`]. Distinct from `Fsync` so callers
    /// can tell which guarantee they were given, even when group commit served
    /// their request with a stronger `fsync(2)`.
    Fdatasync,
    /// Terminal result of [`Op::Shutdown`].
    Shutdown,
    /// Terminal result of [`Op::Fallocate`].
    Fallocate,
    /// Terminal result of [`Op::SyncFileRange`].
    SyncFileRange,
    /// Terminal result of [`Op::Statx`]: an owned snapshot decoded from
    /// the kernel-filled buffer. Unreported fields are zero; `mask` on
    /// the snapshot says which fields are real.
    Statx(crate::fs::FileMetadata),
    /// Terminal result of [`Op::Ftruncate`].
    Ftruncate,
    /// Terminal result of [`Op::Fadvise`].
    Fadvise,
    /// Terminal result of [`Op::Madvise`].
    Madvise,
    /// Terminal result of [`Op::UnlinkAt`].
    UnlinkAt,
    /// Terminal result of [`Op::MkdirAt`].
    MkdirAt,
    /// Terminal result of [`Op::RenameAt`].
    RenameAt,
    /// Terminal result of [`Op::LinkAt`].
    LinkAt,
    /// Terminal result of [`Op::SymlinkAt`].
    SymlinkAt,
    /// Terminal result of [`Op::OpenAt`]: the newly opened descriptor,
    /// owned by the completion until the caller wraps it.
    OpenAt {
        fd: std::os::fd::OwnedFd,
    },
    /// Terminal result of [`Op::OpenAt2`]: the newly opened descriptor.
    OpenAt2 {
        fd: std::os::fd::OwnedFd,
    },
    /// Terminal result of [`Op::Pipe`]: `(read, write)` ends, each a
    /// single-owned descriptor the caller wraps immediately.
    Pipe {
        read: std::os::fd::OwnedFd,
        write: std::os::fd::OwnedFd,
    },
    /// Terminal result of [`Op::SocketBindListener`]: the newly created
    /// listening descriptor, owned by the completion until the caller
    /// wraps it (mirrors `OpenAt`).
    SocketBindListener {
        fd: std::os::fd::OwnedFd,
    },
    /// Terminal result of [`Op::Splice`]: bytes transferred.
    Splice {
        bytes_transferred: usize,
    },
    /// `tee(2)` terminal: bytes copied (source NOT consumed).
    Tee {
        bytes_transferred: usize,
    },
    /// `waitid` terminal: the four `siginfo_t` fields callers consume
    /// (kernel-filled; copied out of backend storage before release).
    WaitId {
        signo: i32,
        code: i32,
        status: i32,
        pid: i32,
    },
    /// Futex wait released (woken, or value changed under us).
    FutexWait,
    SetXattr,
    GetXattr {
        value: Vec<u8>,
    },
    RemoveXattr,
    /// Terminal result of [`Op::ListXattr`]: the raw NUL-separated name
    /// list exactly as the kernel wrote it.
    ListXattr {
        value: Vec<u8>,
    },
    /// Terminal result of [`Op::KernelTimeout`]. Never delivered as
    /// `Ok` in practice: expiry reports `ETIME` through the error arm,
    /// and a zero result is mapped by the decode arms to the same
    /// `ETIME` error so callers see one shape.
    KernelTimeout,
    /// Vectored futex wait terminal: index of the woken entry.
    FutexWaitV {
        index: usize,
    },
    /// Futex wake terminal: number of waiters woken.
    FutexWake {
        woken: usize,
    },
    Close,
    ReadFile {
        bytes_read: usize,
        data: Buffer,
    },
    /// Terminal result of [`Op::WriteFile`]. `data` is the caller's buffer,
    /// handed back the way [`ReadFile`](Self::ReadFile) hands back the buffer it
    /// filled; a failed write drops it with the operation.
    WriteFile {
        bytes_written: usize,
        data: Buffer,
    },
    UdpRecv {
        bytes_read: usize,
        buffer: Buffer,
        addr: SocketAddr,
    },
    UdpSend {
        bytes_written: usize,
        data: Buffer,
    },
    UdpRecvVectored {
        bytes_read: usize,
        addr: SocketAddr,
        iovecs: SmallVec<[Buffer; 4]>,
    },
    UdpSendVectored {
        bytes_written: usize,
    },
    Connect,
    ReadRent {
        buffer: Buffer,
    },
    WriteRent {
        bytes_written: usize,
        data: Buffer,
    },
    SendZc {
        bytes_written: usize,
        data: Buffer,
    },
    SendMsgZc {
        bytes_written: usize,
        data: Buffer,
    },
    PollAdd {
        events: u32,
    },
    /// No-op completion — used for io_uring NOP benchmarking.
    Nop,
    /// One delivered multishot-receive chunk.
    ///
    /// `buffer_id` is the provided-buffer-ring id the kernel picked (upper 16
    /// bits of the CQE flags). `data` is an owned copy of the delivered bytes:
    /// the backend copies out of the ring buffer at drain time and recycles
    /// the ring slot when the completion is consumed, so net-layer code never
    /// touches ring memory.
    ///
    /// An **empty** `data` payload is the terminal end-of-stream marker: the
    /// kernel posted the final CQE (`IORING_CQE_F_MORE` unset) with a zero
    /// receive result, i.e. the peer closed. Non-empty payloads are always
    /// data CQEs; termination for other reasons surfaces as `Err`.
    RecvMultishot {
        buffer_id: u16,
        data: Buffer,
    },
    /// One delivered multishot-read chunk. Semantics mirror
    /// [`CompletionKind::RecvMultishot`] on the file side: an empty
    /// `data` payload is the EOF marker.
    ReadMultishot {
        buffer_id: u16,
        data: Buffer,
    },
    /// Freshly installed fd from `Op::FixedFdInstall`: single owner is
    /// this completion, exactly like `Accept`.
    FixedFdInstall {
        fd: OwnedFd,
    },
}

/// Test-only oracle for 'this descriptor was closed' that does not depend on
/// the descriptor number: a sibling lib test can recycle a closed number
/// between the drop and an `fcntl(F_GETFD)` probe (findings #54/#65).
#[cfg(all(test, unix))]
pub(crate) mod test_support {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// Returns both ends of a connected `AF_UNIX`/`SOCK_STREAM` socketpair.
    /// Ownership of each end passes to the caller as an `OwnedFd`.
    pub(crate) fn socket_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [-1; 2];
        // SAFETY: `fds` points to two writable `RawFd` slots for `socketpair` to fill.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        // SAFETY: `socketpair` returned two fresh descriptors owned by this function.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    /// True iff the other end of `peer`'s socketpair has been closed: a
    /// non-blocking receive on a connected stream returns 0 (EOF) only after
    /// the peer descriptor is gone, and no bytes are ever written. The answer
    /// is socket kernel state, independent of descriptor-number reuse.
    pub(crate) fn peer_is_closed(peer: &OwnedFd) -> bool {
        let mut byte = 0u8;
        // SAFETY: `peer` owns a live socket descriptor; `byte` is a valid
        // one-byte buffer for the duration of the call, and no bytes are ever
        // sent so a successful read cannot consume test data.
        unsafe {
            libc::recv(
                peer.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_DONTWAIT,
            ) == 0
        }
    }
}

#[cfg(all(test, unix))]
mod accept_ownership_tests {
    use super::test_support::{peer_is_closed, socket_pair};
    use super::CompletionKind;

    #[test]
    fn accepted_descriptor_closes_when_completion_is_dropped() {
        let (accepted, peer) = socket_pair();
        drop(CompletionKind::Accept {
            fd: accepted,
            addr: None,
        });
        assert!(
            peer_is_closed(&peer),
            "dropping an Accept completion must close the accepted descriptor"
        );
    }
}

/// Represents an error that can occur during an I/O operation.
#[derive(Debug)]
pub enum IoError {
    /// An error originating from the underlying `std::io` module.
    Io(std::io::Error),
    /// Another type of error, represented as a string.
    Other(String),
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IoError::Io(err) => write!(f, "IO error: {err}"),
            IoError::Other(msg) => write!(f, "Other error: {msg}"),
        }
    }
}

impl std::error::Error for IoError {}

impl From<IoError> for std::io::Error {
    fn from(e: IoError) -> Self {
        match e {
            IoError::Io(err) => err,
            IoError::Other(s) => std::io::Error::other(s),
        }
    }
}

// Conditional compilation for different I/O backend implementations.
// These modules will contain the concrete implementations of the `IoBackend` trait.

#[cfg(any(io_backend = "epoll", all(unix, not(target_os = "linux"))))]
pub mod mio_poll;

/// Per-shard io-backend counters for the completion mechanisms added on this
/// branch (AGENTS.md MUST #3, MUST #6): shard-local thread-local `Cell`s,
/// written only on the owning shard and folded into `CoreMetricsSnapshot` at
/// the existing publication boundary. No shared state, locks, atomics, or
/// cross-core traffic.
pub(crate) mod stats {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct IoShardStats {
        /// `Op::KernelTimeout` deadlines that expired and delivered their
        /// `ETIME` completion on this shard (epoll deadline queue and io_uring
        /// `IORING_OP_TIMEOUT` CQEs alike).
        pub(crate) kernel_timeouts_fired: u64,
    }

    thread_local! {
        static SHARD_IO_STATS: Cell<IoShardStats> = const {
            Cell::new(IoShardStats {
                kernel_timeouts_fired: 0,
            })
        };
    }

    /// Records one expired kernel timeout. Owner shard thread only.
    pub(crate) fn record_kernel_timeout_fired() {
        SHARD_IO_STATS.with(|cell| {
            let mut stats = cell.get();
            stats.kernel_timeouts_fired = stats.kernel_timeouts_fired.saturating_add(1);
            cell.set(stats);
        });
    }

    /// Control-plane read for the shard's `CollectMetrics` handler (worker
    /// threads only; each runtime's workers are fresh, so counters never leak
    /// across runtimes).
    pub(crate) fn snapshot() -> IoShardStats {
        SHARD_IO_STATS.with(|cell| cell.get())
    }
}

#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
pub mod uring;

/// The io_uring feature knobs (`MINISS_URING_<FEATURE>=auto|on|off`), the
/// one table-driven constraint resolver and the structured setup errors.
/// Backend-independent: compiled on every target so the exhaustive
/// constraint-table tests run everywhere; only `src/io/uring.rs` applies
/// the resolved flags.
pub mod uring_features;

#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
pub(crate) mod buf_ring;

/// Shard-local registered-file table (`IORING_REGISTER_FILES` +
/// `IOSQE_FIXED_FILE`). Backend-independent pure logic so its generation,
/// refcount and eviction invariants are exhaustively unit-tested on every
/// target; only the Linux io_uring backend performs the registration
/// syscalls.
pub(crate) mod fixed_file;

/// Shard-local fixed-buffer pool (`IORING_REGISTER_BUFFERS` +
/// `READ_FIXED`/`WRITE_FIXED`). Same testability split as
/// [`fixed_file`](self::fixed_file).
pub(crate) mod fixed_buf;

pub mod future;

/// Readiness-arm ownership: the guard that makes an abandoned readiness
/// registration unrepresentable (D24 / findings #43, forensics item 10).
/// Backend-independent: it arms through [`IoProvider::submit`] and retires
/// through [`CpuIoState::cancel_and_discard`](crate::cpu::CpuIoState), so both
/// readiness backends share one guard shape.
pub mod readiness;

pub use readiness::{
    arm_readiness, arm_readiness_reserved, unrouted_readiness_arm_releases, ReadinessArm,
    ReleaseRoute, RetirementReservation,
};

#[cfg(any(io_backend = "epoll", all(unix, not(target_os = "linux"))))]
pub use mio_poll::MioBackend;
