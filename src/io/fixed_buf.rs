//! Shard-local fixed-buffer pool for the io_uring fixed-buffer path
//! (`IORING_REGISTER_BUFFERS` + `READ_FIXED`/`WRITE_FIXED`).
//!
//! The pool owns `count` fixed-size, page-stable data buffers. Their
//! addresses are registered with the ring once at backend construction and
//! never move for the backend's lifetime, so a `READ_FIXED`/`WRITE_FIXED`
//! SQE may name a buffer by index with no per-I/O page pinning.
//!
//! The pool is *not* a general-purpose allocator: an index is leased for the
//! duration of one file operation and returned at terminal completion. When
//! every index is leased, the caller falls back to the ordinary
//! `READ`/`WRITE` path instead of waiting. This mirrors the fixed-file
//! table's "bounded, never block the hot path" rule.
//!
//! Like [`crate::io::fixed_file`], this module performs no syscalls and its
//! index accounting is exhaustively unit-tested on every target.

// Needs justification: the only consumer is `src/io/uring.rs`, which is
// compiled only for `target_os = "linux"` + `io_backend = "io_uring"`. The
// pool is deliberately compiled (and unit-tested) on every target, so its API
// is dead code elsewhere — that is the entire point of the split.
#![allow(dead_code)]

use std::cell::Cell;

/// A generation-stamped lease on one pool index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FixedBufHandle {
    pub index: u16,
    pub generation: u32,
}

/// A contiguous, immovable backing store plus free-index bookkeeping.
#[derive(Debug)]
pub(crate) struct FixedBufferPool {
    buf_size: usize,
    /// One heap allocation per index; `len() == buf_size` always. The u8
    /// allocation pointer is stable across pool moves, which is exactly the
    /// kernel's registration contract.
    buffers: Vec<Vec<u8>>,
    /// Generation per index; bumped on every lease so stale releases are
    /// rejected.
    generations: Vec<Cell<u32>>,
    /// Indices currently free, oldest first.
    free: Vec<u16>,
    leased: Vec<bool>,
    high_water: Cell<usize>,
}

impl FixedBufferPool {
    /// Allocate `count` zeroed buffers of `buf_size` bytes.
    ///
    /// `count` must be non-zero and `buf_size` non-zero. `count` need not be
    /// a power of two (the provided *packet* ring has that constraint; this
    /// registered buffer set does not).
    pub(crate) fn new(count: u16, buf_size: usize) -> Option<Self> {
        if count == 0 || buf_size == 0 {
            return None;
        }
        let buffers: Vec<Vec<u8>> = (0..count).map(|_| vec![0u8; buf_size]).collect();
        let generations = (0..count).map(|_| Cell::new(0u32)).collect();
        let leased = vec![false; count as usize];
        let mut free: Vec<u16> = (0..count).collect();
        free.reverse(); // pop() hands out index 0 first
        Some(Self {
            buf_size,
            buffers,
            generations,
            free,
            leased,
            high_water: Cell::new(0),
        })
    }

    pub(crate) fn count(&self) -> u16 {
        self.buffers.len() as u16
    }

    pub(crate) fn buf_size(&self) -> usize {
        self.buf_size
    }

    pub(crate) fn leased(&self) -> usize {
        self.leased.iter().filter(|leased| **leased).count()
    }

    pub(crate) fn high_water(&self) -> usize {
        self.high_water.get()
    }

    /// Lease a free index, or `None` when every index is in flight.
    pub(crate) fn acquire(&mut self) -> Option<FixedBufHandle> {
        let index = self.free.pop()?;
        self.leased[index as usize] = true;
        let generation = self.generations[index as usize]
            .get()
            .wrapping_add(1)
            .max(1);
        self.generations[index as usize].set(generation);
        self.high_water
            .set(self.high_water.get().max(self.leased()));
        Some(FixedBufHandle { index, generation })
    }

    /// Return a lease. Stale/double releases are rejected and change nothing.
    pub(crate) fn release(&mut self, handle: FixedBufHandle) -> bool {
        let index = handle.index as usize;
        if index >= self.buffers.len() {
            return false;
        }
        if self.generations[index].get() != handle.generation || !self.leased[index] {
            return false;
        }
        self.leased[index] = false;
        self.free.push(handle.index);
        true
    }

    /// The immutable byte contents of `index` (tests / completion copy source).
    pub(crate) fn buffer(&self, index: u16) -> Option<&[u8]> {
        self.buffers.get(index as usize).map(Vec::as_slice)
    }

    /// The mutable region of `index` as `(base, len)`.
    ///
    /// The returned pointer is stable for the backend's lifetime; the caller
    /// must only write through it while it holds the matching lease.
    pub(crate) fn region(&self, index: u16) -> Option<(*mut u8, usize)> {
        let buffer = self.buffers.get(index as usize)?;
        Some((buffer.as_ptr() as *mut u8, self.buf_size))
    }

    /// A copy of one index's bytes (owned), used to materialize a read result.
    pub(crate) fn copy_out(&self, index: u16, len: usize) -> Option<Vec<u8>> {
        let buffer = self.buffers.get(index as usize)?;
        if len > buffer.len() {
            return None;
        }
        Some(buffer[..len].to_vec())
    }

    /// One `(base, len)` entry per index, in index order, for
    /// `IORING_REGISTER_BUFFERS`. The addresses stay valid until the pool is
    /// dropped, which is the registration's safety contract.
    pub(crate) fn registration_iovecs(&self) -> Vec<(usize, usize)> {
        self.buffers
            .iter()
            .map(|buffer| (buffer.as_ptr() as usize, self.buf_size))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_geometry() {
        assert!(FixedBufferPool::new(0, 4096).is_none());
        assert!(FixedBufferPool::new(4, 0).is_none());
    }

    #[test]
    fn acquire_returns_every_index_once_then_exhausts() {
        let mut pool = FixedBufferPool::new(3, 64).expect("valid pool");
        let a = pool.acquire().expect("first");
        let b = pool.acquire().expect("second");
        let c = pool.acquire().expect("third");
        assert_eq!(
            [a.index, b.index, c.index],
            [0, 1, 2],
            "indices are handed out oldest-first"
        );
        assert!(pool.acquire().is_none(), "no index under pressure");
        assert_eq!(pool.leased(), 3);
        assert_eq!(pool.high_water(), 3);
    }

    #[test]
    fn release_makes_index_available_again_and_rejects_double_release() {
        let mut pool = FixedBufferPool::new(1, 32).expect("valid pool");
        let handle = pool.acquire().expect("index");
        assert!(pool.release(handle));
        assert!(!pool.release(handle), "double release is a no-op");
        let again = pool.acquire().expect("released index is reusable");
        assert_eq!(again.index, handle.index);
        assert_ne!(again.generation, handle.generation, "generation bumped");
        // The stale handle must not release the new lease.
        assert!(!pool.release(handle));
        assert_eq!(pool.leased(), 1);
    }

    #[test]
    fn regions_are_contiguous_and_distinct() {
        let mut pool = FixedBufferPool::new(2, 128).expect("valid pool");
        let a = pool.acquire().unwrap();
        let b = pool.acquire().unwrap();
        let (pa, la) = pool.region(a.index).unwrap();
        let (pb, lb) = pool.region(b.index).unwrap();
        assert_eq!((la, lb), (128, 128));
        assert_ne!(pa, pb);
        // Registration entries match the pool's own regions.
        let iovecs = pool.registration_iovecs();
        assert_eq!(iovecs.len(), 2);
        assert_eq!(iovecs[0].0, pa as usize);
        assert_eq!(iovecs[1].0, pb as usize);
    }

    #[test]
    fn copy_out_bounds_are_checked() {
        let mut pool = FixedBufferPool::new(1, 16).expect("valid pool");
        let handle = pool.acquire().unwrap();
        {
            let (ptr, len) = pool.region(handle.index).unwrap();
            assert_eq!(len, 16);
            // SAFETY: the region is `len` writable bytes owned by the pool,
            // and this test holds the only lease.
            unsafe { std::ptr::write_bytes(ptr, 0xAB, len) };
        }
        assert_eq!(pool.copy_out(handle.index, 16).unwrap(), vec![0xAB; 16]);
        assert!(pool.copy_out(handle.index, 17).is_none());
        assert!(pool.copy_out(7, 1).is_none(), "out-of-range index");
    }
}
