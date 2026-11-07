use std::cell::UnsafeCell;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};

const MAX_RECYCLED_CAPACITY: usize = 64 * 1024;

// Thread-local buffer pool — eliminates cross-core cache contention.
thread_local! {
    static BUFFER_POOL: UnsafeCell<Vec<Vec<u8>>> = const { UnsafeCell::new(Vec::new()) };
}

const POOL_CAPACITY: usize = 256;

/// Pooled byte buffer used across the runtime to reduce heap allocations.
///
/// Automatically recycles the inner `Vec<u8>` to a thread-local pool on drop,
/// so subsequent allocations can reuse the memory without heap syscalls.
/// The `ManuallyDrop` wrapper allows us to move the Vec out in `Drop`.
#[derive(Debug, Default)]
pub struct Buffer {
    inner: ManuallyDrop<Vec<u8>>,
    max_publish_len: usize,
    offset: usize,
}

/// Owned buffer abstraction for rent-style I/O.
///
/// The runtime converts the caller's buffer into its internal owned buffer
/// representation, submits the I/O, then converts the completed buffer back
/// into the caller's type without adding another copy.
pub trait RentBuffer: Sized + Into<Buffer> + From<Buffer> {}

impl<T> RentBuffer for T where T: Sized + Into<Buffer> + From<Buffer> {}

impl Buffer {
    fn recycle_vec(vec: Vec<u8>) {
        if vec.capacity() > MAX_RECYCLED_CAPACITY {
            return;
        }
        let _ = BUFFER_POOL.try_with(|pool| {
            // SAFETY: BUFFER_POOL is thread-local. Runtime accesses it only
            // from owning worker thread, so no concurrent aliases exist.
            unsafe {
                let pool = &mut *pool.get();
                if pool.len() < POOL_CAPACITY {
                    pool.push(vec);
                }
            }
        });
    }

    fn acquire_vec(capacity: usize) -> Option<Vec<u8>> {
        BUFFER_POOL
            .try_with(|pool| {
                // SAFETY: BUFFER_POOL is thread-local. Runtime accesses it only
                // from owning worker thread, so no concurrent aliases exist.
                unsafe {
                    let pool = &mut *pool.get();
                    // Take the most recently recycled buffer (hot in cache).
                    // If it's not large enough, just skip — heap alloc is fine.
                    let buf = pool.pop()?;
                    if buf.capacity() >= capacity {
                        Some(buf)
                    } else {
                        // Return smaller buffer for reuse at its own capacity.
                        if buf.capacity() >= 64 && pool.len() < POOL_CAPACITY {
                            pool.push(buf);
                        }
                        None
                    }
                }
            })
            .ok()
            .flatten()
    }

    /// Creates a buffer with zeroed contents of the requested length.
    pub fn new_zeroed(len: usize) -> Self {
        if let Some(mut vec) = Self::acquire_vec(len) {
            vec.clear();
            vec.resize(len, 0);
            return Self {
                inner: ManuallyDrop::new(vec),
                max_publish_len: len,
                offset: 0,
            };
        }
        Self {
            inner: ManuallyDrop::new(vec![0u8; len]),
            max_publish_len: len,
            offset: 0,
        }
    }

    /// Creates a buffer without zeroing (for kernel read destinations).
    /// The returned buffer has `len() == 0` and at least `len` bytes of
    /// capacity. The I/O backend passes the raw pointer and requested length to
    /// the kernel, then sets the logical length to the completed byte count.
    pub fn new_uninitialized(len: usize) -> Self {
        if let Some(mut vec) = Self::acquire_vec(len) {
            vec.clear();
            return Self {
                inner: ManuallyDrop::new(vec),
                max_publish_len: len,
                offset: 0,
            };
        }
        Self {
            inner: ManuallyDrop::new(Vec::with_capacity(len)),
            max_publish_len: len,
            offset: 0,
        }
    }

    /// Creates an uninitialized buffer whose raw pointer is guaranteed to be aligned
    /// to at least `align` bytes (must be a power of two).
    ///
    /// This is essential for Linux `O_DIRECT` file and block I/O where the kernel
    /// enforces memory alignment to sector/page boundaries (typically 512 or 4096 bytes).
    pub fn new_aligned_uninitialized(len: usize, align: usize) -> Self {
        assert!(align.is_power_of_two());
        let mut vec = Vec::with_capacity(len + align);
        let ptr = vec.as_mut_ptr() as usize;
        let offset = (align - (ptr % align)) % align;
        Self {
            inner: ManuallyDrop::new(vec),
            max_publish_len: len,
            offset,
        }
    }

    /// Creates a zero-cost empty buffer (no heap allocation).
    pub fn empty() -> Self {
        Self {
            inner: ManuallyDrop::new(Vec::new()),
            max_publish_len: 0,
            offset: 0,
        }
    }

    /// Creates an empty buffer with at least the provided capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        if let Some(mut vec) = Self::acquire_vec(capacity) {
            vec.clear();
            return Self {
                inner: ManuallyDrop::new(vec),
                max_publish_len: capacity,
                offset: 0,
            };
        }
        Self {
            inner: ManuallyDrop::new(Vec::with_capacity(capacity)),
            max_publish_len: capacity,
            offset: 0,
        }
    }

    /// Creates a buffer and copies the provided slice into it.
    pub fn from_slice(data: &[u8]) -> Self {
        let len = data.len();
        if let Some(mut vec) = Self::acquire_vec(len) {
            vec.clear();
            vec.extend_from_slice(data);
            return Self {
                inner: ManuallyDrop::new(vec),
                max_publish_len: len,
                offset: 0,
            };
        }
        Self {
            inner: ManuallyDrop::new(data.to_vec()),
            max_publish_len: len,
            offset: 0,
        }
    }

    /// Returns the underlying raw pointer for FFI operations.
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        // SAFETY: self.offset + len <= capacity is guaranteed by construction.
        unsafe { self.inner.as_mut_ptr().add(self.offset) }
    }

    /// Returns the underlying raw const pointer.
    pub fn as_ptr(&self) -> *const u8 {
        // SAFETY: self.offset + len <= capacity is guaranteed by construction.
        unsafe { self.inner.as_ptr().add(self.offset) }
    }

    /// Returns the length of the buffer.
    pub fn len(&self) -> usize {
        self.inner.len().saturating_sub(self.offset)
    }

    /// Returns the maximum length that may be published via `publish_read_len`.
    // Only the fallback epoll/kqueue backend (`io/mio_poll.rs`) calls this;
    // io_uring builds still compile the containment API, so allow the lint.
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn max_publish_len(&self) -> usize {
        self.max_publish_len
    }

    /// Length the kernel may fill on a read into this buffer.
    ///
    /// This is the single cross-backend contract for read sizing: the
    /// requested publish length when one was set (`new_uninitialized`,
    /// `new_zeroed`, `from_slice`), otherwise the full usable capacity for a
    /// cleared buffer. Both the length handed to the kernel (SQE, `read(2)`
    /// slice) and the completion-time publish check must use this value, so
    /// io_uring and the readiness backend accept exactly the same reads for
    /// the same buffer.
    #[inline]
    pub(crate) fn read_window(&self) -> usize {
        if self.max_publish_len > 0 {
            self.max_publish_len.min(self.capacity())
        } else {
            self.capacity()
        }
    }

    /// Returns whether the buffer contains no bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Advances the internal cursor by `n` bytes.
    pub fn advance(&mut self, n: usize) {
        let new_offset = self.offset.saturating_add(n);
        assert!(
            new_offset <= self.inner.len(),
            "advance beyond buffer length"
        );
        self.offset = new_offset;
    }

    /// Resets the internal offset cursor back to 0.
    pub fn reset_cursor(&mut self) {
        self.offset = 0;
    }

    /// Clears the buffer, resetting offset and length to 0 while preserving capacity.
    pub fn clear(&mut self) {
        self.offset = 0;
        self.inner.clear();
        self.max_publish_len = 0;
    }

    /// Returns the capacity of the buffer.
    pub fn capacity(&self) -> usize {
        self.inner.capacity().saturating_sub(self.offset)
    }

    /// Makes the complete allocation safe to expose as a mutable byte slice.
    ///
    /// This is the containment path for APIs such as `Read::read` and
    /// `UdpSocket::recv_from`: those APIs require a `&mut [u8]`, which may not
    /// cover uninitialized spare capacity. Call [`Self::publish_read_len`] with
    /// the actual byte count after the operation completes.
    // Only the epoll/kqueue fallback calls this. Linux io_uring builds do not
    // compile that backend, but keep the containment API available to it.
    #[allow(dead_code)]
    pub(crate) fn prepare_for_safe_read(&mut self) {
        let target_len = self.read_window();
        self.inner.resize(self.offset + target_len, 0);
        self.max_publish_len = target_len;
    }

    /// Publishes bytes written by a kernel read into this buffer.
    ///
    /// Returns `false` and leaves the logical length unchanged when `len`
    /// exceeds the read window that was in effect when the operation was
    /// queued (see [`Self::read_window`]). Callers must only use this after
    /// the kernel or a safe read API has initialized the reported range.
    // Called by both backends' completion paths and unit tests.
    pub(crate) fn publish_read_len(&mut self, len: usize) -> bool {
        if len > self.read_window() {
            return false;
        }
        // SAFETY: the caller contract above ensures the newly exposed range
        // was initialized; the window bound was checked immediately above.
        unsafe { self.inner.set_len(self.offset + len) };
        // A cleared buffer (max_publish_len == 0) reads from its full
        // capacity window: promoting the first short read's size into the
        // publish ceiling would lock every later read on this buffer to that
        // size, so the bound is only raised when the caller set one.
        if self.max_publish_len > 0 {
            self.max_publish_len = self.max_publish_len.max(len);
        }
        true
    }

    /// Resizes the buffer to the requested length, zero-filling new bytes.
    pub fn resize(&mut self, new_len: usize, value: u8) {
        self.inner.resize(self.offset + new_len, value);
        self.max_publish_len = self.max_publish_len.max(new_len);
    }

    /// Truncates the buffer to the specified length.
    pub fn truncate(&mut self, len: usize) {
        self.inner.truncate(self.offset + len);
    }

    /// Appends a slice of bytes to the buffer.
    pub fn extend_from_slice(&mut self, other: &[u8]) {
        self.inner.extend_from_slice(other);
        self.max_publish_len = self.max_publish_len.max(self.len());
    }

    /// Sets the logical length of the buffer without initializing new bytes.
    ///
    /// # Safety
    ///
    /// The caller must ensure `len <= capacity()` and that every byte in the
    /// range from the old length to `len` has been initialized before it is read.
    pub unsafe fn set_len(&mut self, len: usize) {
        self.inner.set_len(self.offset + len);
        // Same protection as `publish_read_len`: publishing into an unbounded
        // (max_publish_len == 0) buffer must not promote this length into the
        // publish ceiling, or a later read on the reused buffer locks to this
        // size. Current callers (the Readv completion path) pass fixed-size
        // chunks with the bound already set, so behavior there is unchanged.
        if self.max_publish_len > 0 {
            self.max_publish_len = self.max_publish_len.max(len);
        }
    }

    /// Consumes the buffer and recycles its storage back into the pool if
    /// possible. `Drop` also recycles, so this is redundant — kept for
    /// compatibility with `BufferPool`.
    pub fn recycle(mut self) {
        if self.offset == 0 {
            // SAFETY: ManuallyDrop allows taking the value without dropping it.
            // We forget(self) to prevent Drop from running on the already-moved value.
            let vec = unsafe { ManuallyDrop::take(&mut self.inner) };
            Self::recycle_vec(vec);
            std::mem::forget(self);
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // Take ownership of the Vec and recycle it to the thread-local pool.
        // Without this, the buffer pool is never populated and every
        // Buffer::new_zeroed() allocates fresh memory.
        if self.offset == 0 {
            // SAFETY: ManuallyDrop lets us take the inner Vec even though
            // we have Drop. After taking, self.inner is an empty Vec.
            let vec = unsafe { ManuallyDrop::take(&mut self.inner) };
            if vec.capacity() > 0 {
                Self::recycle_vec(vec);
            }
        } else {
            // SAFETY: Offset is non-zero so this buffer was created with custom alignment
            // and should not be recycled into the general pool. Drop the inner Vec cleanly.
            unsafe {
                ManuallyDrop::drop(&mut self.inner);
            }
        }
    }
}

impl Clone for Buffer {
    fn clone(&self) -> Self {
        Self::from_slice(self.as_ref())
    }
}

impl From<Vec<u8>> for Buffer {
    fn from(inner: Vec<u8>) -> Self {
        let cap = inner.capacity();
        Self {
            inner: ManuallyDrop::new(inner),
            max_publish_len: cap,
            offset: 0,
        }
    }
}

impl From<Buffer> for Vec<u8> {
    fn from(mut buffer: Buffer) -> Self {
        if buffer.offset == 0 {
            // SAFETY: ManuallyDrop allows taking the value without running Drop.
            let vec = unsafe { ManuallyDrop::take(&mut buffer.inner) };
            std::mem::forget(buffer);
            vec
        } else {
            buffer.as_ref().to_vec()
        }
    }
}

impl From<Box<[u8]>> for Buffer {
    fn from(slice: Box<[u8]>) -> Self {
        Self::from(slice.into_vec())
    }
}

impl From<Buffer> for Box<[u8]> {
    fn from(buffer: Buffer) -> Self {
        Vec::<u8>::from(buffer).into_boxed_slice()
    }
}

impl Deref for Buffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        let len = self.len();
        &self.inner[self.offset..self.offset + len]
    }
}

impl DerefMut for Buffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        let len = self.len();
        &mut self.inner[self.offset..self.offset + len]
    }
}

impl AsRef<[u8]> for Buffer {
    fn as_ref(&self) -> &[u8] {
        self.deref()
    }
}

impl AsMut<[u8]> for Buffer {
    fn as_mut(&mut self) -> &mut [u8] {
        self.deref_mut()
    }
}

/// Simple buffer pool helpers used by legacy tests and utilities.
pub struct BufferPool;

impl BufferPool {
    pub fn get(capacity: usize) -> Buffer {
        Buffer::with_capacity(capacity)
    }

    pub fn recycle(buffer: Buffer) {
        buffer.recycle();
    }
}

#[cfg(test)]
mod tests {
    use super::Buffer;
    use std::io::Read;

    #[test]
    fn safe_read_destination_is_initialized_before_slice_exposure() {
        let mut buffer = Buffer::new_uninitialized(8);
        buffer.prepare_for_safe_read();

        assert_eq!(buffer.len(), 8);
        assert_eq!(buffer.as_ref(), &[0; 8]);

        let bytes_read = (&b"abc"[..]).read(buffer.as_mut()).unwrap();
        assert_eq!(bytes_read, 3);
        assert!(buffer.publish_read_len(bytes_read));
        assert_eq!(buffer.as_ref(), b"abc");
    }

    #[test]
    fn read_length_outside_capacity_is_rejected_without_publishing() {
        let mut buffer = Buffer::new_uninitialized(4);
        assert!(!buffer.publish_read_len(5));
        assert_eq!(buffer.len(), 0);
    }

    #[test]
    fn eof_publishes_an_empty_logical_buffer() {
        let mut buffer = Buffer::new_uninitialized(4);
        buffer.prepare_for_safe_read();

        let bytes_read = (&b""[..]).read(buffer.as_mut()).unwrap();
        assert_eq!(bytes_read, 0);
        assert!(buffer.publish_read_len(bytes_read));
        assert!(buffer.is_empty());
    }

    #[test]
    fn read_error_leaves_only_initialized_bytes_exposed() {
        struct FailingReader;
        impl Read for FailingReader {
            fn read(&mut self, _dst: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("expected read failure"))
            }
        }

        let mut buffer = Buffer::new_uninitialized(4);
        buffer.prepare_for_safe_read();
        assert!(FailingReader.read(buffer.as_mut()).is_err());
        assert_eq!(buffer.as_ref(), &[0; 4]);
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Adversarial pool probes (chaos/attack-probes). Pure CPU: no sockets,
    // fds, threads, sleeps, or wall clocks (Tier 1 negative list). Each probe
    // attacks one seam of the pool/publish discipline and records a verdict.
    // ─────────────────────────────────────────────────────────────────────────

    /// VERDICT: FIXED (defense-in-depth bound enforced).
    ///
    /// Fix: `publish_read_len` bounds against both `max_publish_len` (the size
    /// requested when the buffer was allocated) and allocation capacity.
    /// A small `new_uninitialized` request popping an oversized pooled vec
    /// can only publish up to the requested size.
    #[test]
    fn adversarial_publish_read_len_exposes_pooled_capacity_beyond_the_requested_size() {
        // Seed the pool with a large recycled vec.
        drop(Buffer::with_capacity(4096));
        // A small request pops the oversized pooled vec.
        let mut buffer = Buffer::new_uninitialized(8);
        assert_eq!(buffer.capacity(), 4096);
        // The kernel was asked to fill 8 bytes; publishing 4096 is rejected.
        assert!(!buffer.publish_read_len(4096));
        assert_eq!(buffer.len(), 0);
        assert!(buffer.publish_read_len(8));
        assert_eq!(buffer.len(), 8);
        assert_eq!(buffer.as_ref().len(), 8);
    }

    /// VERDICT: FIXED.
    ///
    /// `publish_read_len` rejects publishing beyond the requested size even
    /// when spare capacity exists.
    #[test]
    fn adversarial_publish_read_len_accepts_the_full_allocation_uninitialized() {
        let mut buffer = Buffer::new_uninitialized(8);
        assert!(!buffer.publish_read_len(9));
        assert!(buffer.publish_read_len(8));
        assert_eq!(buffer.len(), 8);
        assert_eq!(buffer.as_ref().len(), 8);
    }

    /// VERDICT: HELD.
    ///
    /// The capacity bound itself holds: lengths beyond the allocation are
    /// rejected (including `usize::MAX`) and the logical length stays
    /// unchanged, so `set_len` can never be driven out of bounds.
    #[test]
    fn adversarial_publish_read_len_rejects_overflow_beyond_capacity() {
        let mut buffer = Buffer::new_uninitialized(8);
        assert!(!buffer.publish_read_len(usize::MAX));
        assert!(!buffer.publish_read_len(buffer.capacity() + 1));
        assert_eq!(buffer.len(), 0);
    }

    /// VERDICT: HELD (no safe-API aliasing) — evidence for the lease-layer
    /// report: the pool rehands a recycled allocation immediately, with no
    /// quarantine or poison. The only thing standing between a stale kernel
    /// write and the new owner is the lease typestate's compile-time move
    /// discipline (see tests/lease_adversarial.rs for the runtime-side
    /// quarantine abuse).
    #[test]
    fn adversarial_recycled_allocation_is_rehanded_immediately() {
        let mut a = Buffer::with_capacity(512);
        let ptr = a.as_mut_ptr();
        a.recycle();
        let mut b = Buffer::with_capacity(512);
        assert_eq!(
            b.as_mut_ptr(),
            ptr,
            "pool rehands the recycled allocation with no quarantine or poison"
        );
    }

    /// VERDICT: HELD (length discipline).
    ///
    /// Pooled oversized vecs keep the requested logical length for
    /// `from_slice` and `new_zeroed`: the len is set by
    /// extend/resize, never inherited from the pooled allocation, so the
    /// pooled-capacity exposure is confined to `publish_read_len`.
    #[test]
    fn adversarial_pooled_oversized_vec_keeps_len_discipline() {
        drop(Buffer::with_capacity(1024));
        let from_slice = Buffer::from_slice(b"abcd");
        assert_eq!(from_slice.len(), 4);
        assert_eq!(from_slice.as_ref(), b"abcd");
        assert_eq!(from_slice.capacity(), 1024);

        let zeroed = Buffer::new_zeroed(16);
        assert_eq!(zeroed.len(), 16);
        assert!(zeroed.as_ref().iter().all(|byte| *byte == 0));
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Read-window contract (cross-backend unification, 2026-11-07). Both
    // backends size the kernel fill and the completion publish by
    // `read_window()`; these probes pin the pure-CPU half of that contract.
    // ─────────────────────────────────────────────────────────────────────────

    /// VERDICT: FIXED (read-window unification).
    ///
    /// A cleared buffer reads from empty, so its window is the usable
    /// capacity — not zero. Before the unification the readiness backend
    /// computed `min(max_publish_len=0, capacity) = 0` and a read after
    /// `clear()` falsely reported EOF.
    #[test]
    fn read_window_for_cleared_buffer_is_capacity() {
        let mut buffer = Buffer::new_zeroed(16);
        buffer.clear();
        assert_eq!(buffer.read_window(), 16);
        assert!(buffer.publish_read_len(16));
        assert_eq!(buffer.len(), 16);
    }

    /// VERDICT: FIXED.
    ///
    /// A pooled oversized allocation handed to a small `new_uninitialized`
    /// request reads and publishes only the requested size on every backend —
    /// this is the contract the io_uring prep used to violate by handing the
    /// kernel the raw capacity.
    #[test]
    fn read_window_is_bounded_by_the_requested_publish_len() {
        drop(Buffer::with_capacity(4096));
        let mut buffer = Buffer::new_uninitialized(8);
        assert_eq!(buffer.capacity(), 4096);
        assert_eq!(buffer.read_window(), 8);
        assert!(!buffer.publish_read_len(9));
        assert!(buffer.publish_read_len(8));
    }

    /// `from_slice` semantics carry over: the slice length is the publish
    /// ceiling even when pooled spare capacity exists.
    #[test]
    fn read_window_for_from_slice_is_the_slice_len() {
        drop(Buffer::with_capacity(1024));
        let buffer = Buffer::from_slice(b"abcd");
        assert_eq!(buffer.read_window(), 4);
    }

    /// VERDICT: FIXED (window-lock regression caught in review of the
    /// read-window unification).
    ///
    /// A cleared buffer that takes a short read must keep its full capacity
    /// window: publishing into an unbounded (max_publish_len == 0) buffer
    /// must not promote the short read's size into the publish ceiling, or
    /// streaming reads on a reused buffer lock to the first short read.
    #[test]
    fn short_read_does_not_lock_a_cleared_buffers_window() {
        let mut buffer = Buffer::new_zeroed(4096);
        buffer.clear();
        assert!(buffer.publish_read_len(64));
        assert_eq!(buffer.len(), 64);
        assert_eq!(buffer.read_window(), 4096);
        buffer.advance(64);
        assert_eq!(buffer.read_window(), 4096 - 64);
    }

    /// `set_len` shares `publish_read_len`'s ceiling discipline: an unbounded
    /// buffer stays unbounded after a publish, so a later read keeps the full
    /// capacity window.
    #[test]
    fn set_len_does_not_lock_an_unbounded_buffers_window() {
        let mut buffer = Buffer::new_zeroed(2048);
        buffer.clear();
        // SAFETY: 64 <= capacity, and this test touches no uninitialized
        // byte beyond the freshly zeroed contents.
        unsafe { buffer.set_len(64) };
        assert_eq!(buffer.read_window(), 2048);
    }
}
