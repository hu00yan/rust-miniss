//! Affine/linear type-state primitives for buffer and descriptor leases.
//!
//! This module implements the Type State Architecture in Miniss.
//! It eliminates use-after-free, double-free, and stale descriptor aliasing
//! by encoding resource lifecycle invariants directly into the type system:
//!
//! - [`RentLease<B, State>`]: Enforces that memory rented to the kernel or worker
//!   pool cannot be read, mutated, or recycled until terminal completion.
//! - [`DescriptorLease<State>`]: Ensures file descriptor lifecycles are linear and
//!   that in-flight kernel operations maintain descriptor ownership across cancellations.
//! - Shard quarantine pools: When an in-flight lease is abandoned (e.g. timeout or cancelled future),
//!   dropping the lease safely quarantines the buffer or descriptor in shard-local storage
//!   until the terminal CQE arrives, rather than prematurely freeing it.
//!
//! # Readiness registrations
//!
//! Readiness arms carry no payload, so they do not need the quarantine pools —
//! but they need the same *linearity*: an arm is a descriptor lease with no
//! completion to reclaim it. [`crate::io::readiness`] applies this module's
//! philosophy to them: `arm_readiness` returns a [`crate::io::ReadinessArm`]
//! guard, drop = cancel-and-record through the owning shard's single
//! terminal-reclaim point, and a foreign-thread drop routes back to the owner
//! (AGENTS.md MUST #9). That makes the D24 / findings #43 abandonment — an armed
//! registration holding a lease that nothing will ever release —
//! unrepresentable rather than detectable.
//!
//! # Quarantine Reclaim Contract
//!
//! The quarantine pools are shard-local (thread-per-core compliant) and
//! bounded by active in-flight operations. [`reclaim_buffer_quarantine`] and [`reclaim_descriptor_quarantine`]
//! only reclaim resources whose operations have reached **terminal completion** (CQE arrived or confirmed
//! terminal). Attempted premature reclaims while operations are still in flight are rejected and recorded
//! in [`premature_reclaims_detected`].
//!
//! # Compile-time Prevention of In-flight Buffer Access
//!
//! ```compile_fail
//! use rust_miniss::buffer::Buffer;
//! use rust_miniss::lease::RentLease;
//!
//! let buf = Buffer::from_slice(b"hello world");
//! let lease = RentLease::new(buf);
//! let submitted = lease.submit();
//! // Buffer access is denied at compile time in `Submitted` state:
//! let _ = submitted.as_slice(); // Compile error: method not found
//! ```
//!
//! # Linearity: Single-use State Transitions
//!
//! ```compile_fail
//! use rust_miniss::buffer::Buffer;
//! use rust_miniss::lease::RentLease;
//!
//! let buf = Buffer::from_slice(b"hello world");
//! let lease = RentLease::new(buf);
//! let _submitted = lease.submit();
//! // Using `lease` after transition is rejected by borrow checker:
//! let _ = lease.as_slice(); // Compile error: use of moved value `lease`
//! ```
//!
//! # Linearity: In-flight Descriptor Cannot Be Re-submitted
//!
//! ```compile_fail
//! use rust_miniss::lease::{DescriptorInFlight, DescriptorLease};
//!
//! fn check(lease: DescriptorLease<DescriptorInFlight>) {
//!     // Submitting an in-flight descriptor is forbidden at compile time:
//!     lease.submit(); // Compile error: method not found
//! }
//! ```

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::atomic::AtomicU8;
use std::sync::Arc;

use crate::buffer::{Buffer, RentBuffer};
use crate::io::IoToken;

pub const DESCRIPTOR_CLASS_UNKNOWN: u8 = 0;
pub const DESCRIPTOR_CLASS_SOCKET: u8 = 1;
pub const DESCRIPTOR_CLASS_NOT_SOCKET: u8 = 2;

// ─────────────────────────────────────────────────────────────────────────────
// Shard Quarantine Pools (Thread-Local, Thread-Per-Core Compliant)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
struct QuarantinedBufferEntry {
    buffer: Buffer,
    token: Option<IoToken>,
    terminal_confirmed: bool,
}

#[derive(Debug)]
struct QuarantinedDescriptorEntry {
    fd: Arc<OwnedFd>,
    token: Option<IoToken>,
    terminal_confirmed: bool,
}

thread_local! {
    static SHARD_BUFFER_QUARANTINE: RefCell<Vec<QuarantinedBufferEntry>> = const { RefCell::new(Vec::new()) };
    static SHARD_DESCRIPTOR_QUARANTINE: RefCell<Vec<QuarantinedDescriptorEntry>> = const { RefCell::new(Vec::new()) };
    static PREMATURE_RECLAIM_ATTEMPTS: Cell<usize> = const { Cell::new(0) };
    // Per-pool emptiness fast flags, maintained by the quarantine insert and
    // drain paths. `confirm_terminal_token` runs at every I/O slot release —
    // with an empty quarantine the flags keep that hot path to two thread-
    // local boolean loads instead of two `RefCell::borrow_mut` scans.
    // Architecture audit: shard-local `Cell<bool>`, no locks/atomics/cross-core.
    static BUFFER_QUARANTINE_NON_EMPTY: Cell<bool> = const { Cell::new(false) };
    static DESCRIPTOR_QUARANTINE_NON_EMPTY: Cell<bool> = const { Cell::new(false) };
}

/// Adds a buffer to the shard-local quarantine pool without token binding.
pub fn quarantine_buffer(buf: Buffer) {
    BUFFER_QUARANTINE_NON_EMPTY.set(true);
    SHARD_BUFFER_QUARANTINE.with(|q| {
        q.borrow_mut().push(QuarantinedBufferEntry {
            buffer: buf,
            token: None,
            terminal_confirmed: false,
        });
    });
}

/// Adds a buffer to the shard-local quarantine pool bound to `token`.
pub fn quarantine_buffer_with_token(buf: Buffer, token: IoToken) {
    BUFFER_QUARANTINE_NON_EMPTY.set(true);
    SHARD_BUFFER_QUARANTINE.with(|q| {
        q.borrow_mut().push(QuarantinedBufferEntry {
            buffer: buf,
            token: Some(token),
            terminal_confirmed: false,
        });
    });
}

/// Marks any quarantined entries associated with `token` as terminal confirmed.
pub fn confirm_terminal_token(token: IoToken) {
    if BUFFER_QUARANTINE_NON_EMPTY.get() {
        SHARD_BUFFER_QUARANTINE.with(|q| {
            for entry in q.borrow_mut().iter_mut() {
                if entry.token == Some(token) {
                    entry.terminal_confirmed = true;
                }
            }
        });
    }
    if DESCRIPTOR_QUARANTINE_NON_EMPTY.get() {
        SHARD_DESCRIPTOR_QUARANTINE.with(|q| {
            for entry in q.borrow_mut().iter_mut() {
                if entry.token == Some(token) {
                    entry.terminal_confirmed = true;
                }
            }
        });
    }
}

/// Marks all currently quarantined entries as terminal confirmed (for driver shutdown/drain).
pub fn confirm_all_terminal() {
    SHARD_BUFFER_QUARANTINE.with(|q| {
        for entry in q.borrow_mut().iter_mut() {
            entry.terminal_confirmed = true;
        }
    });
    SHARD_DESCRIPTOR_QUARANTINE.with(|q| {
        for entry in q.borrow_mut().iter_mut() {
            entry.terminal_confirmed = true;
        }
    });
}

/// Returns the number of buffers currently quarantined on this shard.
pub fn quarantined_buffer_count() -> usize {
    SHARD_BUFFER_QUARANTINE.with(|q| q.borrow().len())
}

/// Returns the number of premature reclaim attempts detected on this shard.
pub fn premature_reclaims_detected() -> usize {
    PREMATURE_RECLAIM_ATTEMPTS.with(|c| c.get())
}

/// Resets the premature reclaim counter and clears test state.
pub fn purge_quarantine_for_test() {
    SHARD_BUFFER_QUARANTINE.with(|q| q.borrow_mut().clear());
    SHARD_DESCRIPTOR_QUARANTINE.with(|q| q.borrow_mut().clear());
    PREMATURE_RECLAIM_ATTEMPTS.with(|c| c.set(0));
    BUFFER_QUARANTINE_NON_EMPTY.set(false);
    DESCRIPTOR_QUARANTINE_NON_EMPTY.set(false);
}

/// Drains quarantined buffers from this shard whose operations have reached terminal completion.
///
/// Unconfirmed entries remain in quarantine. If unconfirmed entries exist,
/// premature reclaim counter is incremented.
pub fn drain_buffer_quarantine() -> Vec<Buffer> {
    let (drained, unconfirmed) = drain_buffer_quarantine_inner();
    if unconfirmed > 0 {
        PREMATURE_RECLAIM_ATTEMPTS.with(|c| c.set(c.get() + 1));
    }
    drained
}

/// Shared drain core: returns `(drained, unconfirmed_count)` without touching
/// the premature-reclaim counter. Routine reclamation runs this constantly on
/// the event-loop boundary; only the explicit observability drain above counts
/// unconfirmed entries as "premature".
fn drain_buffer_quarantine_inner() -> (Vec<Buffer>, usize) {
    SHARD_BUFFER_QUARANTINE.with(|q| {
        let mut list = q.borrow_mut();
        // Fast exit: with nothing confirmed nothing can be released. Leave the
        // list untouched so a resident unconfirmed entry (e.g. a tokenless
        // abandoned lease waiting for shutdown) costs zero allocation and zero
        // restructuring per event-loop pass instead of a drain-and-rebuild.
        if !list.iter().any(|entry| entry.terminal_confirmed) {
            if list.is_empty() {
                BUFFER_QUARANTINE_NON_EMPTY.set(false);
            }
            let unconfirmed_count = list.len();
            return (Vec::new(), unconfirmed_count);
        }
        let mut unconfirmed = Vec::new();
        let mut drained = Vec::new();
        for entry in list.drain(..) {
            if entry.terminal_confirmed {
                drained.push(entry.buffer);
            } else {
                unconfirmed.push(entry);
            }
        }
        let unconfirmed_count = unconfirmed.len();
        *list = unconfirmed;
        if list.is_empty() {
            BUFFER_QUARANTINE_NON_EMPTY.set(false);
        }
        (drained, unconfirmed_count)
    })
}

/// Reclaims quarantined buffers on this shard whose operations have reached terminal completion,
/// returning their underlying vectors to the thread-local [`crate::buffer::Buffer`] pool.
///
/// Called on event-loop boundaries (see the shard work loop); a no-op when
/// the quarantine is empty. Unconfirmed entries remain quarantined until
/// their token is confirmed or the driver drains at shutdown.
pub fn reclaim_buffer_quarantine() -> usize {
    if quarantined_buffer_count() == 0 {
        return 0;
    }
    let (drained, _) = drain_buffer_quarantine_inner();
    // Dropping the drained buffers recycles their vectors into the
    // thread-local `Buffer` pool.
    let count = drained.len();
    drop(drained);
    count
}

/// Adds a descriptor to the shard-local quarantine pool without token binding.
pub fn quarantine_descriptor(fd: Arc<OwnedFd>) {
    DESCRIPTOR_QUARANTINE_NON_EMPTY.set(true);
    SHARD_DESCRIPTOR_QUARANTINE.with(|q| {
        q.borrow_mut().push(QuarantinedDescriptorEntry {
            fd,
            token: None,
            terminal_confirmed: false,
        });
    });
}

/// Adds a descriptor to the shard-local quarantine pool bound to `token`.
pub fn quarantine_descriptor_with_token(fd: Arc<OwnedFd>, token: IoToken) {
    DESCRIPTOR_QUARANTINE_NON_EMPTY.set(true);
    SHARD_DESCRIPTOR_QUARANTINE.with(|q| {
        q.borrow_mut().push(QuarantinedDescriptorEntry {
            fd,
            token: Some(token),
            terminal_confirmed: false,
        });
    });
}

/// Returns the number of descriptors currently quarantined on this shard.
pub fn quarantined_descriptor_count() -> usize {
    SHARD_DESCRIPTOR_QUARANTINE.with(|q| q.borrow().len())
}

/// Drains quarantined descriptors from this shard whose operations have reached terminal completion.
///
/// Unconfirmed entries remain in quarantine. If unconfirmed entries exist,
/// premature reclaim counter is incremented.
pub fn drain_descriptor_quarantine() -> Vec<Arc<OwnedFd>> {
    let (drained, unconfirmed) = drain_descriptor_quarantine_inner();
    if unconfirmed > 0 {
        PREMATURE_RECLAIM_ATTEMPTS.with(|c| c.set(c.get() + 1));
    }
    drained
}

/// Shared drain core for descriptors; see [`drain_buffer_quarantine_inner`].
fn drain_descriptor_quarantine_inner() -> (Vec<Arc<OwnedFd>>, usize) {
    SHARD_DESCRIPTOR_QUARANTINE.with(|q| {
        let mut list = q.borrow_mut();
        // Fast exit: same rationale as the buffer pool — an unconfirmed
        // resident must not cost a drain-and-rebuild per event-loop pass.
        if !list.iter().any(|entry| entry.terminal_confirmed) {
            if list.is_empty() {
                DESCRIPTOR_QUARANTINE_NON_EMPTY.set(false);
            }
            let unconfirmed_count = list.len();
            return (Vec::new(), unconfirmed_count);
        }
        let mut unconfirmed = Vec::new();
        let mut drained = Vec::new();
        for entry in list.drain(..) {
            if entry.terminal_confirmed {
                drained.push(entry.fd);
            } else {
                unconfirmed.push(entry);
            }
        }
        let unconfirmed_count = unconfirmed.len();
        *list = unconfirmed;
        if list.is_empty() {
            DESCRIPTOR_QUARANTINE_NON_EMPTY.set(false);
        }
        (drained, unconfirmed_count)
    })
}

/// Reclaims quarantined descriptors on this shard whose operations have reached terminal completion by dropping them.
///
/// Called on event-loop boundaries; a no-op when the quarantine is empty.
/// Returns the number of descriptors reclaimed. Unconfirmed descriptors stay open.
pub fn reclaim_descriptor_quarantine() -> usize {
    if quarantined_descriptor_count() == 0 {
        return 0;
    }
    let (drained, _) = drain_descriptor_quarantine_inner();
    // Dropping the drained `Arc<OwnedFd>`s closes descriptors that have no
    // other reference.
    let count = drained.len();
    drop(drained);
    count
}

// ─────────────────────────────────────────────────────────────────────────────
// RentLease Type States & Transitions
// ─────────────────────────────────────────────────────────────────────────────

/// Type states for [`RentLease`].
pub mod rent_state {
    /// Initial unsubmitted state. Buffer is accessible for read/write.
    #[derive(Debug)]
    pub struct Unsubmitted;

    /// Submitted to kernel / I/O engine. Buffer access is completely denied at compile time.
    #[derive(Debug)]
    pub struct Submitted;

    /// Quarantined after cancellation/abandonment until completion arrives.
    #[derive(Debug)]
    pub struct Quarantined;

    /// Terminal completion state. Buffer has been safely recovered or recycled.
    #[derive(Debug)]
    pub struct Returned;

    // Type aliases matching the blueprint terminology
    pub type UserOwned = Unsubmitted;
    pub type KernelRented = Submitted;
    pub type AbandonedWaitingKernel = Quarantined;
    pub type Recycled = Returned;
}

pub use rent_state::{Quarantined, Returned, Submitted, Unsubmitted};

/// Marker trait implemented by all valid [`RentLease`] states.
pub trait RentState: 'static {
    const IS_SUBMITTED: bool = false;
    const IS_QUARANTINED: bool = false;
}

impl RentState for Unsubmitted {}
impl RentState for Submitted {
    const IS_SUBMITTED: bool = true;
}
impl RentState for Quarantined {
    const IS_QUARANTINED: bool = true;
}
impl RentState for Returned {}

/// Affine type-state wrapper around an owned buffer `B: RentBuffer`.
///
/// Ensures compile-time enforcement of buffer access permissions:
/// - In [`Unsubmitted`]: User task has exclusive access to inspect or mutate bytes.
/// - In [`Submitted`]: Buffer is pinned in kernel / I/O engine; zero access methods exist.
/// - On [`Submitted::complete`]: Buffer ownership is safely recovered and returned.
/// - On [`Submitted`] drop: Buffer is safely moved into the shard quarantine pool, preventing UAF.
#[derive(Debug)]
pub struct RentLease<B: RentBuffer, State: RentState = Unsubmitted> {
    buffer: Option<B>,
    token: Option<IoToken>,
    _state: PhantomData<State>,
}

impl<B: RentBuffer> RentLease<B, Unsubmitted> {
    /// Creates a new unsubmitted lease wrapping the given buffer.
    #[inline]
    pub fn new(buffer: B) -> Self {
        Self {
            buffer: Some(buffer),
            token: None,
            _state: PhantomData,
        }
    }

    /// Submits the buffer for an I/O operation, transitioning to [`Submitted`].
    ///
    /// Consumes `self` by value. Once submitted, buffer access is denied at compile time.
    #[inline]
    pub fn submit(mut self) -> RentLease<B, Submitted> {
        let buffer = self.buffer.take();
        let token = self.token;
        std::mem::forget(self);
        RentLease {
            buffer,
            token,
            _state: PhantomData,
        }
    }

    /// Submits the buffer bound to an `IoToken`.
    #[inline]
    pub fn submit_with_token(mut self, token: IoToken) -> RentLease<B, Submitted> {
        let buffer = self.buffer.take();
        std::mem::forget(self);
        RentLease {
            buffer,
            token: Some(token),
            _state: PhantomData,
        }
    }

    /// Blueprint alias for [`Self::submit`].
    #[inline]
    pub fn rent_to_kernel(self) -> RentLease<B, Submitted> {
        self.submit()
    }

    /// Consumes the unsubmitted lease and returns the inner buffer.
    #[inline]
    pub fn into_inner(mut self) -> B {
        let buffer = self.buffer.take().expect("buffer present");
        std::mem::forget(self);
        buffer
    }

    /// Returns a shared reference to the inner buffer.
    #[inline]
    pub fn buffer_ref(&self) -> &B {
        self.buffer.as_ref().expect("buffer present")
    }

    /// Returns a mutable reference to the inner buffer.
    #[inline]
    pub fn buffer_mut(&mut self) -> &mut B {
        self.buffer.as_mut().expect("buffer present")
    }
}

impl<B: RentBuffer + AsRef<[u8]>> RentLease<B, Unsubmitted> {
    /// Returns the buffer contents as an immutable byte slice.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        self.buffer_ref().as_ref()
    }

    /// Returns the length of the buffer in bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// Returns whether the buffer contains no bytes.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl<B: RentBuffer + AsMut<[u8]>> RentLease<B, Unsubmitted> {
    /// Returns the buffer contents as a mutable byte slice.
    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.buffer_mut().as_mut()
    }
}

impl RentLease<Buffer, Unsubmitted> {
    /// Returns the allocation capacity of the inner [`Buffer`].
    #[inline]
    pub fn capacity(&self) -> usize {
        self.buffer_ref().capacity()
    }
}

impl RentLease<Vec<u8>, Unsubmitted> {
    /// Returns the allocation capacity of the inner `Vec<u8>`.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.buffer_ref().capacity()
    }
}

impl<B: RentBuffer> From<RentLease<B, Unsubmitted>> for Buffer {
    #[inline]
    fn from(lease: RentLease<B, Unsubmitted>) -> Self {
        lease.into_inner().into()
    }
}

impl<B: RentBuffer> From<Buffer> for RentLease<B, Unsubmitted> {
    #[inline]
    fn from(buf: Buffer) -> Self {
        RentLease::new(B::from(buf))
    }
}

impl<B: RentBuffer> RentLease<B, Submitted> {
    /// Binds an `IoToken` to this submitted lease.
    #[inline]
    pub fn bind_token(&mut self, token: IoToken) {
        self.token = Some(token);
    }

    /// Returns the bound `IoToken`, if any.
    #[inline]
    pub fn token(&self) -> Option<IoToken> {
        self.token
    }

    /// Completes the I/O operation on terminal completion, recovering the buffer.
    ///
    /// Consumes `self` by value, returning `(B, RentLease<B, Returned>)`.
    #[inline]
    pub fn complete(mut self) -> (B, RentLease<B, Returned>) {
        let buffer = self
            .buffer
            .take()
            .expect("buffer present in submitted lease");
        let token = self.token;
        std::mem::forget(self);
        let returned = RentLease {
            buffer: None,
            token,
            _state: PhantomData,
        };
        (buffer, returned)
    }

    /// Completes a read operation with the number of bytes transferred by the kernel.
    ///
    /// Sets the logical length of the recovered buffer to `bytes_read`.
    /// Returns `Err((self, io::Error))` if `bytes_read` exceeds allocation capacity.
    pub fn complete_with_len(
        mut self,
        bytes_read: usize,
    ) -> Result<(B, RentLease<B, Returned>), (Self, std::io::Error)> {
        let buffer = self
            .buffer
            .take()
            .expect("buffer present in submitted lease");
        let mut raw: Buffer = buffer.into();
        if raw.publish_read_len(bytes_read) {
            let token = self.token;
            std::mem::forget(self);
            let recovered = B::from(raw);
            let returned = RentLease {
                buffer: None,
                token,
                _state: PhantomData,
            };
            Ok((recovered, returned))
        } else {
            // Restore buffer and return self in Err
            self.buffer = Some(B::from(raw));
            Err((
                self,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "bytes_read exceeds buffer capacity",
                ),
            ))
        }
    }

    /// Transitions to [`Quarantined`] when an operation is cancelled or future dropped.
    #[inline]
    pub fn abandon_to_quarantine(mut self) -> RentLease<B, Quarantined> {
        let buffer = self.buffer.take();
        let token = self.token;
        std::mem::forget(self);
        RentLease {
            buffer,
            token,
            _state: PhantomData,
        }
    }

    /// Alias for [`Self::abandon_to_quarantine`].
    #[inline]
    pub fn quarantine(self) -> RentLease<B, Quarantined> {
        self.abandon_to_quarantine()
    }
}

impl<B: RentBuffer> RentLease<B, Quarantined> {
    /// Terminal completion for an abandoned operation: recovers the buffer.
    #[inline]
    pub fn terminal_complete(mut self) -> (B, RentLease<B, Returned>) {
        let buffer = self
            .buffer
            .take()
            .expect("buffer present in quarantined lease");
        let token = self.token;
        std::mem::forget(self);
        let returned = RentLease {
            buffer: None,
            token,
            _state: PhantomData,
        };
        (buffer, returned)
    }

    /// Terminal recycle for an abandoned operation: directly recycles buffer to pool.
    #[inline]
    pub fn terminal_recycle(mut self) -> RentLease<B, Returned> {
        let buffer = self
            .buffer
            .take()
            .expect("buffer present in quarantined lease");
        let token = self.token;
        std::mem::forget(self);
        let raw: Buffer = buffer.into();
        raw.recycle();
        RentLease {
            buffer: None,
            token,
            _state: PhantomData,
        }
    }
}

impl<B: RentBuffer> RentLease<B, Returned> {
    /// Returns true confirming terminal completion.
    #[inline]
    pub fn is_completed(&self) -> bool {
        true
    }
}

impl<B: RentBuffer, State: RentState> Drop for RentLease<B, State> {
    fn drop(&mut self) {
        if let Some(buf) = self.buffer.take() {
            if State::IS_SUBMITTED || State::IS_QUARANTINED {
                // Buffer was abandoned while still submitted/quarantined in kernel.
                // Move it into the shard quarantine pool to prevent use-after-free.
                let raw: Buffer = buf.into();
                if let Some(token) = self.token {
                    quarantine_buffer_with_token(raw, token);
                } else {
                    quarantine_buffer(raw);
                }
            } else {
                // Unsubmitted: normal drop (which recycles to BUFFER_POOL for Buffer)
                drop(buf);
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DescriptorLease Type States & Transitions
// ─────────────────────────────────────────────────────────────────────────────

/// Type states for [`DescriptorLease`].
pub mod desc_state {
    /// Descriptor is open and ready to issue operations.
    #[derive(Debug)]
    pub struct DescriptorOpen;

    /// Descriptor is in-flight in an active kernel / threadpool operation.
    #[derive(Debug)]
    pub struct DescriptorInFlight;

    /// Descriptor has been quarantined after future abandonment.
    #[derive(Debug)]
    pub struct DescriptorQuarantined;

    /// Descriptor has reached terminal completion and is closed.
    #[derive(Debug)]
    pub struct DescriptorClosed;

    // Type aliases matching the blueprint terminology
    pub type Registered = DescriptorOpen;
    pub type LeasedInFlight = DescriptorInFlight;
    pub type Quarantined = DescriptorQuarantined;
    pub type Reclaimed = DescriptorClosed;
}

pub use desc_state::{DescriptorClosed, DescriptorInFlight, DescriptorOpen, DescriptorQuarantined};

/// Marker trait implemented by all valid [`DescriptorLease`] states.
pub trait DescriptorState: 'static {
    const IS_IN_FLIGHT: bool = false;
    const IS_QUARANTINED: bool = false;
}

impl DescriptorState for DescriptorOpen {}
impl DescriptorState for DescriptorInFlight {
    const IS_IN_FLIGHT: bool = true;
}
impl DescriptorState for DescriptorQuarantined {
    const IS_QUARANTINED: bool = true;
}
impl DescriptorState for DescriptorClosed {}

/// Linear type-state descriptor lease wrapping `Arc<OwnedFd>`.
///
/// Prevents numeric file descriptor reuse from hijacking pending kernel operations (Finding #43).
/// In-flight leases keep the underlying OS file descriptor open until terminal completion arrives.
#[derive(Debug)]
pub struct DescriptorLease<State: DescriptorState = DescriptorOpen> {
    fd: Option<Arc<OwnedFd>>,
    class: Option<Arc<AtomicU8>>,
    token: Option<IoToken>,
    _state: PhantomData<State>,
}

impl DescriptorLease<DescriptorOpen> {
    /// Creates an open descriptor lease from an exclusively owned file descriptor.
    #[inline]
    pub fn new(owned: OwnedFd) -> Self {
        Self {
            fd: Some(Arc::new(owned)),
            class: Some(Arc::new(AtomicU8::new(DESCRIPTOR_CLASS_UNKNOWN))),
            token: None,
            _state: PhantomData,
        }
    }

    /// Convenience constructor from an owned descriptor.
    #[inline]
    pub fn from_owned(owned: OwnedFd) -> Self {
        Self::new(owned)
    }

    /// Creates an open descriptor lease from an existing `Arc<OwnedFd>`.
    #[inline]
    pub fn from_arc(fd: Arc<OwnedFd>) -> Self {
        Self {
            fd: Some(fd),
            class: Some(Arc::new(AtomicU8::new(DESCRIPTOR_CLASS_UNKNOWN))),
            token: None,
            _state: PhantomData,
        }
    }

    /// Duplicates `fd` via `libc::dup` and imports it into an open lease.
    pub fn acquire(fd: RawFd) -> std::io::Result<Self> {
        // SAFETY: dup creates a fresh descriptor exclusively owned by this call on success.
        let duplicate = unsafe { libc::dup(fd) };
        if duplicate < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: duplicate is newly created and transferred exclusively to OwnedFd.
        let owned = unsafe { OwnedFd::from_raw_fd(duplicate) };
        Ok(Self::new(owned))
    }

    /// Consumes the open lease and submits it into in-flight state.
    #[inline]
    pub fn submit(mut self) -> DescriptorLease<DescriptorInFlight> {
        let fd = self.fd.take();
        let class = self.class.take();
        let token = self.token;
        std::mem::forget(self);
        DescriptorLease {
            fd,
            class,
            token,
            _state: PhantomData,
        }
    }

    /// Submits the open lease bound to an `IoToken`.
    #[inline]
    pub fn submit_with_token(mut self, token: IoToken) -> DescriptorLease<DescriptorInFlight> {
        let fd = self.fd.take();
        let class = self.class.take();
        std::mem::forget(self);
        DescriptorLease {
            fd,
            class,
            token: Some(token),
            _state: PhantomData,
        }
    }

    /// Creates an in-flight operation lease without consuming the open registration.
    /// Increases the `Arc` strong count.
    #[inline]
    pub fn lease_for_op(&self) -> DescriptorLease<DescriptorInFlight> {
        DescriptorLease {
            fd: self.fd.clone(),
            class: self.class.clone(),
            token: self.token,
            _state: PhantomData,
        }
    }

    /// Alias for [`Self::lease_for_op`].
    #[inline]
    pub fn lease(&self) -> DescriptorLease<DescriptorInFlight> {
        self.lease_for_op()
    }

    /// Creates an in-flight operation lease bound to an `IoToken`.
    #[inline]
    pub fn lease_for_token(&self, token: IoToken) -> DescriptorLease<DescriptorInFlight> {
        DescriptorLease {
            fd: self.fd.clone(),
            class: self.class.clone(),
            token: Some(token),
            _state: PhantomData,
        }
    }

    /// Explicitly closes the open descriptor lease.
    #[inline]
    pub fn close(mut self) -> DescriptorLease<DescriptorClosed> {
        let _ = self.fd.take();
        let _ = self.class.take();
        std::mem::forget(self);
        DescriptorLease {
            fd: None,
            class: None,
            token: None,
            _state: PhantomData,
        }
    }

    /// Consumes the lease and unwraps the inner `OwnedFd` if there are no other references.
    #[inline]
    pub fn into_inner(mut self) -> Result<OwnedFd, Self> {
        if let Some(fd_arc) = self.fd.take() {
            match Arc::try_unwrap(fd_arc) {
                Ok(owned) => {
                    let _ = self.class.take();
                    std::mem::forget(self);
                    Ok(owned)
                }
                Err(shared) => {
                    self.fd = Some(shared);
                    Err(self)
                }
            }
        } else {
            Err(self)
        }
    }

    /// Transfer the descriptor to a raw-fd caller. If an in-flight lease is active,
    /// returns a duplicated descriptor so the original stays valid until completion.
    ///
    /// On `dup` failure the lease keeps its reference (the error is returned
    /// with ownership unchanged), so a failed transfer can never close or
    /// orphan the underlying descriptor.
    pub fn into_raw_fd(mut self) -> std::io::Result<RawFd> {
        if let Some(fd_arc) = self.fd.take() {
            match Arc::try_unwrap(fd_arc) {
                Ok(owned) => {
                    let _ = self.class.take();
                    std::mem::forget(self);
                    Ok(owned.into_raw_fd())
                }
                Err(shared) => {
                    // SAFETY: dup creates a new descriptor owned by caller on
                    // success; on failure nothing is transferred.
                    let duplicate = unsafe { libc::dup(shared.as_raw_fd()) };
                    if duplicate < 0 {
                        // `try_unwrap` failed, so at least one other reference
                        // holds the descriptor open; restoring our reference
                        // keeps the lease coherent and the drop below is a
                        // plain refcount decrement.
                        self.fd = Some(shared);
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(duplicate)
                    }
                }
            }
        } else {
            Err(std::io::Error::other("descriptor already closed"))
        }
    }
}

macro_rules! impl_as_raw_fd_for_active_states {
    ($($state:ty),*) => {
        $(
            impl DescriptorLease<$state> {
                /// Returns the raw file descriptor number.
                ///
                /// Only exposed on states that still hold the descriptor
                /// ([`DescriptorOpen`], [`DescriptorInFlight`],
                /// [`DescriptorQuarantined`]). A closed lease carries no fd,
                /// so `as_raw_fd` is unrepresentable on
                /// [`DescriptorClosed`] instead of panicking.
                ///
                /// ```compile_fail
                /// use rust_miniss::lease::{DescriptorLease, desc_state};
                /// fn check(lease: DescriptorLease<desc_state::DescriptorClosed>) {
                ///     // Compile error: method not found on the closed state.
                ///     let _fd = lease.as_raw_fd();
                /// }
                /// ```
                #[inline]
                pub fn as_raw_fd(&self) -> RawFd {
                    self.fd
                        .as_ref()
                        .expect("fd present in active lease")
                        .as_raw_fd()
                }
            }
        )*
    };
}

impl_as_raw_fd_for_active_states!(DescriptorOpen, DescriptorInFlight, DescriptorQuarantined);

impl<State: DescriptorState> DescriptorLease<State> {
    /// Clone the shared descriptor handle, if this lease still owns one.
    ///
    /// Used by the io_uring fixed-file path to hold the underlying file open
    /// (and therefore keep its fd number un-reusable) for as long as a slot
    /// in the registered-file table references it. The extra `Arc` reference
    /// is released when the slot is retired, which is also when the kernel
    /// table entry is cleared — so a registered descriptor is never closed
    /// while the kernel still points at it.
    #[allow(dead_code)] // consumed only by the Linux-only io_uring backend
    #[inline]
    pub(crate) fn shared_owned_fd(&self) -> Option<Arc<OwnedFd>> {
        self.fd.clone()
    }

    /// Cached socket classification for this descriptor, if probed.
    #[inline]
    pub fn socket_class(&self) -> Option<bool> {
        let class = self.class.as_ref()?;
        match class.load(std::sync::atomic::Ordering::Relaxed) {
            DESCRIPTOR_CLASS_SOCKET => Some(true),
            DESCRIPTOR_CLASS_NOT_SOCKET => Some(false),
            _ => None,
        }
    }

    /// Stores socket classification for this descriptor.
    #[inline]
    pub fn store_socket_class(&self, is_socket: bool) {
        if let Some(class) = self.class.as_ref() {
            let val = if is_socket {
                DESCRIPTOR_CLASS_SOCKET
            } else {
                DESCRIPTOR_CLASS_NOT_SOCKET
            };
            class.store(val, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl DescriptorLease<DescriptorInFlight> {
    /// Duplicates the in-flight lease for offloading (e.g. thread pool execution).
    #[inline]
    pub fn lease(&self) -> Self {
        Self {
            fd: self.fd.clone(),
            class: self.class.clone(),
            token: self.token,
            _state: PhantomData,
        }
    }

    /// Imports a duplicated descriptor into an in-flight lease directly.
    pub fn acquire(fd: RawFd) -> std::io::Result<Self> {
        DescriptorLease::<DescriptorOpen>::acquire(fd).map(|open| open.lease_for_op())
    }

    /// Binds an `IoToken` to this in-flight lease.
    #[inline]
    pub fn bind_token(&mut self, token: IoToken) {
        self.token = Some(token);
    }

    /// Returns the bound `IoToken`, if any.
    #[inline]
    pub fn token(&self) -> Option<IoToken> {
        self.token
    }

    /// Reclaims the lease upon terminal completion, transitioning to [`DescriptorClosed`].
    #[inline]
    pub fn complete(mut self) -> DescriptorLease<DescriptorClosed> {
        let _ = self.fd.take();
        let _ = self.class.take();
        std::mem::forget(self);
        DescriptorLease {
            fd: None,
            class: None,
            token: None,
            _state: PhantomData,
        }
    }

    /// Alias for [`Self::complete`].
    #[inline]
    pub fn terminal_reclaim(self) -> DescriptorLease<DescriptorClosed> {
        self.complete()
    }

    /// Quarantines the in-flight lease when an operation is cancelled.
    #[inline]
    pub fn abandon_to_quarantine(mut self) -> DescriptorLease<DescriptorQuarantined> {
        let fd = self.fd.take();
        let class = self.class.take();
        let token = self.token;
        std::mem::forget(self);
        DescriptorLease {
            fd,
            class,
            token,
            _state: PhantomData,
        }
    }

    /// Alias for [`Self::abandon_to_quarantine`].
    #[inline]
    pub fn quarantine(self) -> DescriptorLease<DescriptorQuarantined> {
        self.abandon_to_quarantine()
    }
}

impl DescriptorLease<DescriptorQuarantined> {
    /// Closes the quarantined descriptor on terminal CQE drain.
    #[inline]
    pub fn terminal_close(mut self) -> DescriptorLease<DescriptorClosed> {
        let _ = self.fd.take();
        let _ = self.class.take();
        std::mem::forget(self);
        DescriptorLease {
            fd: None,
            class: None,
            token: None,
            _state: PhantomData,
        }
    }
}

impl DescriptorLease<DescriptorClosed> {
    /// Returns true confirming descriptor closure.
    #[inline]
    pub fn is_closed(&self) -> bool {
        true
    }
}

impl<State: DescriptorState> Drop for DescriptorLease<State> {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            if State::IS_QUARANTINED || (State::IS_IN_FLIGHT && self.token.is_some()) {
                // In-flight operation lease with bound token or explicit quarantine:
                // keep fd open in shard quarantine so numeric reuse cannot hijack the op.
                if let Some(token) = self.token {
                    quarantine_descriptor_with_token(fd, token);
                } else {
                    quarantine_descriptor(fd);
                }
            } else {
                // Open or un-quarantined in-flight: normal drop.
                // Arc decrement ensures the fd closes when the last lease drops.
                drop(fd);
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-CPU Unit Tests (Tier 1 Compliant: Zero Sockets, Zero Threads, Zero Sleep)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // Compile-time static assertions ensuring linear ownership and zero-access invariants
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Unsubmitted>: Clone);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Submitted>: Clone);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Quarantined>: Clone);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Returned>: Clone);

    static_assertions::assert_not_impl_any!(RentLease<Buffer, Submitted>: std::ops::Deref);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Submitted>: std::ops::DerefMut);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Submitted>: AsRef<[u8]>);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Submitted>: AsMut<[u8]>);

    static_assertions::assert_not_impl_any!(RentLease<Buffer, Quarantined>: std::ops::Deref);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Quarantined>: std::ops::DerefMut);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Quarantined>: AsRef<[u8]>);
    static_assertions::assert_not_impl_any!(RentLease<Buffer, Quarantined>: AsMut<[u8]>);

    static_assertions::assert_impl_all!(RentLease<Buffer, Unsubmitted>: Send);
    static_assertions::assert_impl_all!(RentLease<Buffer, Submitted>: Send);
    static_assertions::assert_impl_all!(RentLease<Buffer, Quarantined>: Send);
    static_assertions::assert_impl_all!(RentLease<Buffer, Returned>: Send);

    static_assertions::assert_not_impl_any!(DescriptorLease<DescriptorOpen>: Clone);
    static_assertions::assert_not_impl_any!(DescriptorLease<DescriptorInFlight>: Clone);
    static_assertions::assert_not_impl_any!(DescriptorLease<DescriptorQuarantined>: Clone);
    static_assertions::assert_not_impl_any!(DescriptorLease<DescriptorClosed>: Clone);

    static_assertions::assert_impl_all!(DescriptorLease<DescriptorOpen>: Send, Sync);
    static_assertions::assert_impl_all!(DescriptorLease<DescriptorInFlight>: Send, Sync);
    static_assertions::assert_impl_all!(DescriptorLease<DescriptorQuarantined>: Send, Sync);
    static_assertions::assert_impl_all!(DescriptorLease<DescriptorClosed>: Send, Sync);

    #[test]
    fn rent_lease_normal_lifecycle_with_buffer() {
        purge_quarantine_for_test();

        let initial_data = b"hello miniss type state";
        let buf = Buffer::from_slice(initial_data);
        let mut lease = RentLease::new(buf);

        // Verify unsubmitted inspection and mutation
        assert_eq!(lease.as_slice(), initial_data);
        assert_eq!(lease.len(), initial_data.len());
        assert!(!lease.is_empty());
        assert!(lease.capacity() >= initial_data.len());

        lease.as_mut_slice()[0] = b'H';
        assert_eq!(lease.as_slice(), b"Hello miniss type state");

        // Submit transition (consumes lease by value)
        let submitted = lease.submit();

        // Complete transition (recovers buffer by value)
        let (recovered, returned) = submitted.complete();
        assert_eq!(recovered.as_ref(), b"Hello miniss type state");
        assert!(returned.is_completed());

        // Verify quarantine is clean
        assert_eq!(quarantined_buffer_count(), 0);
    }

    #[test]
    fn rent_lease_lifecycle_with_vec_and_box() {
        purge_quarantine_for_test();

        // Test with std::vec::Vec<u8>
        let vec_data = vec![1, 2, 3, 4, 5];
        let mut vec_lease = RentLease::new(vec_data);
        vec_lease.as_mut_slice()[0] = 99;
        let submitted_vec = vec_lease.submit();
        let (rec_vec, ret_vec) = submitted_vec.complete();
        assert_eq!(rec_vec, vec![99, 2, 3, 4, 5]);
        assert!(ret_vec.is_completed());

        // Test with Box<[u8]>
        let box_data: Box<[u8]> = Box::new([10, 20, 30]);
        let mut box_lease = RentLease::new(box_data);
        box_lease.as_mut_slice()[1] = 42;
        let submitted_box = box_lease.submit();
        let (rec_box, ret_box) = submitted_box.complete();
        assert_eq!(&*rec_box, &[10, 42, 30]);
        assert!(ret_box.is_completed());

        assert_eq!(quarantined_buffer_count(), 0);
    }

    #[test]
    fn rent_lease_drop_while_submitted_triggers_quarantine() {
        purge_quarantine_for_test();

        let buf = Buffer::from_slice(b"quarantine test payload");
        let lease = RentLease::new(buf);
        let submitted = lease.submit();

        assert_eq!(quarantined_buffer_count(), 0);

        // Dropping while submitted (e.g. cancelled future / timeout)
        drop(submitted);

        // Structural guarantee: buffer was automatically moved to quarantine!
        assert_eq!(quarantined_buffer_count(), 1);

        // Premature drain is rejected because completion has not arrived:
        let drained = drain_buffer_quarantine();
        assert_eq!(drained.len(), 0);
        assert_eq!(quarantined_buffer_count(), 1);

        // Confirm terminal completion, then drain:
        confirm_all_terminal();
        let confirmed = drain_buffer_quarantine();
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].as_ref(), b"quarantine test payload");
        assert_eq!(quarantined_buffer_count(), 0);
    }

    #[test]
    fn rent_lease_explicit_quarantine_and_terminal_recycle() {
        purge_quarantine_for_test();

        let buf = Buffer::from_slice(b"abandoned stream buffer");
        let lease = RentLease::new(buf);
        let submitted = lease.submit();

        // Explicit abandonment to quarantine
        let quarantined = submitted.quarantine();
        assert_eq!(quarantined_buffer_count(), 0);

        // Terminal recycle directly reclaims to buffer pool
        let returned = quarantined.terminal_recycle();
        assert!(returned.is_completed());
        assert_eq!(quarantined_buffer_count(), 0);
    }

    #[test]
    fn runtime_release_path_confirms_and_reclaims_quarantined_lease() {
        purge_quarantine_for_test();

        let buf = Buffer::from_slice(b"abandoned by a dropped future");
        let lease = RentLease::new(buf);
        let submitted = lease.submit_with_token(IoToken::from_id(0xABCD));
        // Dropped while submitted -> shard quarantine.
        drop(submitted);
        assert_eq!(quarantined_buffer_count(), 1);

        // Before the runtime confirms the token, routine reclaim must not
        // release the buffer: the kernel may still hold a pointer into it.
        assert_eq!(reclaim_buffer_quarantine(), 0);
        assert_eq!(quarantined_buffer_count(), 1);

        // The runtime release path (clear_slot / take_discarded / synchronous
        // cancel retire) confirms the token on terminal completion.
        confirm_terminal_token(IoToken::from_id(0xABCD));
        assert_eq!(reclaim_buffer_quarantine(), 1);
        assert_eq!(quarantined_buffer_count(), 0);
        // Routine reclaim does not count as a premature attempt.
        assert_eq!(premature_reclaims_detected(), 0);
    }

    #[test]
    fn tokenless_submitted_lease_stays_quarantined_until_shutdown_drain() {
        purge_quarantine_for_test();

        let submitted = RentLease::new(Buffer::from_slice(b"no token bound")).submit();
        drop(submitted);
        assert_eq!(quarantined_buffer_count(), 1);

        // No token to confirm: routine reclaim cannot release it (the kernel
        // may still write into it), so it stays quarantined — this is the
        // documented cost of abandoning a lease without binding a token.
        assert_eq!(reclaim_buffer_quarantine(), 0);
        assert_eq!(quarantined_buffer_count(), 1);

        // Only the driver shutdown drain (confirm_all_terminal) releases it.
        confirm_all_terminal();
        assert_eq!(reclaim_buffer_quarantine(), 1);
        assert_eq!(quarantined_buffer_count(), 0);
    }

    #[test]
    fn rent_lease_complete_with_len_bounds_check() {
        purge_quarantine_for_test();

        let buf = Buffer::new_zeroed(32);
        let lease = RentLease::new(buf);
        let submitted = lease.submit();

        // Case 1: valid length (12 <= 32)
        let (recovered, returned) = submitted
            .complete_with_len(12)
            .expect("length is within capacity");
        assert_eq!(recovered.len(), 12);
        assert!(returned.is_completed());

        // Case 2: invalid length exceeds capacity
        let small_buf = Buffer::new_zeroed(16);
        let small_lease = RentLease::new(small_buf);
        let small_submitted = small_lease.submit();
        let err_res = small_submitted.complete_with_len(100);
        assert!(err_res.is_err());
        let (recovered_lease, io_err) = err_res.err().unwrap();
        assert_eq!(io_err.kind(), std::io::ErrorKind::InvalidInput);

        // The lease was preserved on error, so we can complete it normally
        let (buf, _) = recovered_lease.complete();
        assert_eq!(buf.len(), 16);
    }
}
