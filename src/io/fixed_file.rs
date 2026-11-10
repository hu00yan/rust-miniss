//! Shard-local registered-file table for the io_uring fixed-file path
//! (`IORING_REGISTER_FILES` + `IOSQE_FIXED_FILE`).
//!
//! # Why a table at all
//!
//! The io_uring backend submits socket/file I/O with a *stable*, shard-owned
//! descriptor (the `Arc<OwnedFd>` inside a [`DescriptorLease`]), not a
//! per-operation `dup`. A registered-file table lets those submissions carry
//! an `IOSQE_FIXED_FILE` index instead of repeatedly walking the process fd
//! table in the kernel, while keeping every kernel reference pinned until the
//! table slot is retired.
//!
//! # Correctness properties (all unit-tested on every target)
//!
//! - **Generation-stamped slots.** Every handle carries the slot generation
//!   it was acquired under. `release`/`rollback` of an unknown or stale
//!   generation is a no-op, so a double release can never free a slot that a
//!   newer operation now owns.
//! - **The table holds the fd open.** A registered slot keeps an
//!   `Arc<OwnedFd>`, so the integer fd number cannot be reused by the process
//!   while the slot is live. The fd number is therefore a safe table key: a
//!   later `open`/`accept` cannot alias a registered file.
//! - **No slot is retired while referenced.** `evict_idle` only considers
//!   slots with zero in-flight references, so an eviction can never re-point
//!   a kernel table index that an outstanding SQE still uses.
//! - **Bounded.** Capacity is fixed at construction; when every slot is
//!   referenced *and* the table is full, the caller falls back to a normal
//!   descriptor. The kernel table is never grown in the hot path.
//!
//! This module performs **no syscalls** — the caller owns registration and
//! `register_files_update`. That keeps the table exhaustively testable
//! without an io_uring instance (and on non-Linux targets, where the backend
//! itself is not compiled).

// Needs justification: the only consumer is `src/io/uring.rs`, which is
// compiled only for `target_os = "linux"` + `io_backend = "io_uring"`. The
// table itself is deliberately compiled (and unit-tested) on every target, so
// its API is dead code elsewhere — that is the entire point of the split.
#![allow(dead_code)]

use std::collections::HashMap;
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;

/// A generation-stamped handle to one occupied fixed-file slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FixedFileHandle {
    /// Kernel file-table index, also the `IOSQE_FIXED_FILE` value.
    pub index: u32,
    /// Slot generation this handle was acquired under.
    pub generation: u32,
}

#[derive(Debug)]
struct Slot {
    /// The registered file, held to keep the fd number allocated. `None`
    /// once the slot is idle and never installed, or after eviction.
    fd: Option<Arc<OwnedFd>>,
    /// Bumped on every install; generation 0 is reserved for "never used".
    generation: u32,
    /// Number of in-flight operations referencing the slot.
    refs: u32,
}

/// One retired slot handed back to the caller for `register_files_update`.
#[derive(Debug)]
pub(crate) struct EvictedSlot {
    pub index: u32,
    pub owned: Arc<OwnedFd>,
}

/// A bounded, generation-safe, shard-local registered-file table.
#[derive(Debug)]
pub(crate) struct FixedFileTable {
    slots: Vec<Slot>,
    by_fd: HashMap<RawFd, u32>,
    free: Vec<u32>,
    high_water: usize,
}

impl FixedFileTable {
    /// Build a table of `capacity` never-registered slots.
    ///
    /// `capacity` must be non-zero and fit the kernel's `u32` file index.
    pub(crate) fn new(capacity: u32) -> Self {
        assert!(capacity > 0, "fixed-file table capacity must be non-zero");
        let mut free: Vec<u32> = (0..capacity).collect();
        // `pop()` from the end: reverse so index 0 is handed out first.
        free.reverse();
        let slots = (0..capacity)
            .map(|_| Slot {
                fd: None,
                generation: 0,
                refs: 0,
            })
            .collect();
        Self {
            slots,
            by_fd: HashMap::new(),
            free,
            high_water: 0,
        }
    }

    pub(crate) fn capacity(&self) -> u32 {
        self.slots.len() as u32
    }

    /// Number of currently installed (registered) files.
    pub(crate) fn occupied(&self) -> usize {
        self.by_fd.len()
    }

    /// Number of idle installed slots available for eviction.
    pub(crate) fn idle(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.fd.is_some() && slot.refs == 0)
            .count()
    }

    /// Total in-flight references across all slots.
    pub(crate) fn in_flight(&self) -> u64 {
        self.slots.iter().map(|slot| u64::from(slot.refs)).sum()
    }

    /// Peak number of simultaneously occupied slots (diagnostics).
    pub(crate) fn high_water(&self) -> usize {
        self.high_water
    }

    /// Look up an already-installed fd and add one operation reference.
    ///
    /// Returns `None` when the fd was never installed.
    pub(crate) fn acquire_existing(&mut self, fd: RawFd) -> Option<FixedFileHandle> {
        let index = *self.by_fd.get(&fd)?;
        let slot = &mut self.slots[index as usize];
        slot.refs = slot.refs.checked_add(1)?;
        Some(FixedFileHandle {
            index,
            generation: slot.generation,
        })
    }

    /// Install a newly seen fd into a free slot and take the first reference.
    ///
    /// Returns `None` when every slot is either occupied or has been handed
    /// out for an in-flight operation (call [`Self::evict_idle`] first).
    pub(crate) fn insert(&mut self, fd: RawFd, owned: Arc<OwnedFd>) -> Option<FixedFileHandle> {
        let index = self.free.pop()?;
        let slot = &mut self.slots[index as usize];
        debug_assert!(slot.fd.is_none(), "free slot must have no installed fd");
        debug_assert_eq!(slot.refs, 0, "free slot must have no references");
        slot.fd = Some(owned);
        slot.generation = slot.generation.wrapping_add(1).max(1);
        slot.refs = 1;
        self.by_fd.insert(fd, index);
        self.high_water = self.high_water.max(self.by_fd.len());
        Some(FixedFileHandle {
            index,
            generation: slot.generation,
        })
    }

    /// Undo an [`Self::insert`] whose `register_files_update` syscall failed.
    ///
    /// Returns the owned fd so the caller can drop it after the kernel table
    /// index is cleared. Stale or already-rolled-back handles are ignored.
    pub(crate) fn rollback_insert(&mut self, handle: FixedFileHandle) -> Option<Arc<OwnedFd>> {
        let slot = self.slots.get_mut(handle.index as usize)?;
        if slot.generation != handle.generation || slot.refs != 1 {
            return None;
        }
        let fd = slot.fd.take();
        slot.refs = 0;
        if let Some(fd) = fd.as_ref() {
            self.by_fd.remove(&fd.as_raw_fd());
        }
        self.free.push(handle.index);
        fd
    }

    /// Drop one operation reference.
    ///
    /// Returns `true` when the reference was accepted. A stale or
    /// double-released handle returns `false` and changes nothing.
    pub(crate) fn release(&mut self, handle: FixedFileHandle) -> bool {
        let Some(slot) = self.slots.get_mut(handle.index as usize) else {
            return false;
        };
        if slot.generation != handle.generation || slot.refs == 0 {
            return false;
        }
        slot.refs -= 1;
        true
    }

    /// Retire one installed slot with zero references.
    ///
    /// The caller must `register_files_update(index, [-1])` and then drop the
    /// returned [`EvictedSlot::owned`]. The slot index returns to the free
    /// pool immediately; the caller must not reuse it for a new
    /// `register_files_update` until the `-1` update has been issued.
    pub(crate) fn evict_idle(&mut self) -> Option<EvictedSlot> {
        let index = self
            .slots
            .iter()
            .position(|slot| slot.fd.is_some() && slot.refs == 0)?;
        self.retire_index(index as u32)
    }

    /// Retire a specific installed, unreferenced slot (used when a caller
    /// knows the exact fd is gone). Returns `None` for an unknown/live slot.
    pub(crate) fn evict_fd(&mut self, fd: RawFd) -> Option<EvictedSlot> {
        let index = *self.by_fd.get(&fd)?;
        let slot = &self.slots[index as usize];
        if slot.refs != 0 {
            return None;
        }
        self.retire_index(index)
    }

    fn retire_index(&mut self, index: u32) -> Option<EvictedSlot> {
        let slot = &mut self.slots[index as usize];
        let owned = slot.fd.take()?;
        slot.refs = 0;
        self.by_fd.remove(&owned.as_raw_fd());
        self.free.push(index);
        Some(EvictedSlot { index, owned })
    }

    /// The fd currently installed at `index`, if any (diagnostics/tests).
    #[cfg(test)]
    pub(crate) fn installed_fd(&self, index: u32) -> Option<RawFd> {
        self.slots
            .get(index as usize)
            .and_then(|slot| slot.fd.as_ref())
            .map(AsRawFd::as_raw_fd)
    }

    /// The in-flight reference count for `index` (diagnostics/tests).
    #[cfg(test)]
    pub(crate) fn refs(&self, index: u32) -> u32 {
        self.slots.get(index as usize).map_or(0, |slot| slot.refs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::FromRawFd;

    /// Create a `dup`ed fd that `FixedFileTable` can take ownership of.
    /// Pure fds, no sockets, no threads — tier-1 safe.
    fn owned_fd() -> Arc<OwnedFd> {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` points at two writable slots for `pipe` to fill.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // Reuse the read end as the registered descriptor; close the writer.
        // SAFETY: `pipe` returned ownership of both ends to this test.
        unsafe { libc::close(fds[1]) };
        // SAFETY: `fds[0]` is a fresh descriptor owned exclusively here.
        Arc::new(unsafe { OwnedFd::from_raw_fd(fds[0]) })
    }

    /// Insert a fresh, distinct fd. The table holds the Arc, so the fd number
    /// stays allocated and cannot be recycled by a later `owned_fd()`.
    fn insert_new(table: &mut FixedFileTable) -> FixedFileHandle {
        let fd = owned_fd();
        let raw = fd.as_raw_fd();
        table.insert(raw, fd).expect("free slot")
    }

    #[test]
    fn insert_acquire_release_round_trip() {
        let mut table = FixedFileTable::new(4);
        let fd = owned_fd();
        let raw = fd.as_raw_fd();
        let handle = table.insert(raw, fd).expect("free slot");
        assert_eq!(handle.index, 0, "index 0 handed out first");
        assert_eq!(table.occupied(), 1);
        assert_eq!(table.refs(handle.index), 1);

        // A second acquire of the same fd shares the slot and adds a ref.
        let same = table.acquire_existing(raw).expect("registered fd");
        assert_eq!(same, handle);
        assert_eq!(table.refs(handle.index), 2);
        assert_eq!(table.occupied(), 1, "same fd never installs twice");

        assert!(table.release(handle));
        assert!(table.release(same));
        assert!(!table.release(handle), "double release is a no-op");
        assert_eq!(table.refs(handle.index), 0);
        assert_eq!(table.occupied(), 1, "idle slot stays installed");
    }

    #[test]
    fn stale_generation_release_is_ignored() {
        let mut table = FixedFileTable::new(2);
        let first = insert_new(&mut table);
        assert!(table.release(first));
        // Evict and reuse: the index comes back with a new generation.
        let evicted = table.evict_idle().expect("idle slot");
        drop(evicted);
        let second = insert_new(&mut table);
        assert_eq!(second.index, first.index);
        assert_ne!(second.generation, first.generation);
        // A delayed release of the old handle must not touch the new slot.
        assert!(!table.release(first));
        assert_eq!(table.refs(second.index), 1);
    }

    #[test]
    fn insert_fails_when_table_is_full_and_all_live() {
        let mut table = FixedFileTable::new(2);
        let a = insert_new(&mut table);
        let b = insert_new(&mut table);
        assert_ne!(a.index, b.index);
        let third = owned_fd();
        let raw = third.as_raw_fd();
        assert!(table.insert(raw, third).is_none(), "no slot under pressure");
        assert_eq!(table.occupied(), 2);
    }

    #[test]
    fn evict_idle_never_touches_a_referenced_slot() {
        let mut table = FixedFileTable::new(2);
        let a = insert_new(&mut table);
        let _b = insert_new(&mut table);
        // Both referenced: nothing is evictable.
        assert!(table.evict_idle().is_none());
        assert_eq!(table.refs(a.index), 1);
        // Drop one reference; only that slot becomes evictable.
        assert!(table.release(a));
        let evicted = table.evict_idle().expect("idle slot");
        assert_eq!(evicted.index, a.index);
        assert_eq!(table.occupied(), 1);
    }

    #[test]
    fn rollback_insert_frees_the_slot_and_returns_the_fd() {
        let mut table = FixedFileTable::new(1);
        let fd = owned_fd();
        let raw = fd.as_raw_fd();
        let handle = table.insert(raw, fd).unwrap();
        let returned = table.rollback_insert(handle).expect("rollback returns fd");
        assert_eq!(returned.as_raw_fd(), raw);
        assert_eq!(table.occupied(), 0);
        assert_eq!(table.capacity(), 1);
        assert!(table.insert(raw, returned).is_some(), "slot is free again");
        // Rolling back twice is a no-op.
        assert!(table.rollback_insert(handle).is_none());
    }

    #[test]
    fn evict_fd_refuses_a_live_fd() {
        let mut table = FixedFileTable::new(2);
        let fd = owned_fd();
        let raw = fd.as_raw_fd();
        let handle = table.insert(raw, fd).unwrap();
        assert!(table.evict_fd(raw).is_none(), "live slot is not evictable");
        assert!(table.release(handle));
        assert!(table.evict_fd(raw).is_some());
    }

    #[test]
    fn capacity_and_high_water_track_occupancy() {
        let mut table = FixedFileTable::new(3);
        for _ in 0..3 {
            insert_new(&mut table);
        }
        assert_eq!(table.occupied(), 3);
        assert_eq!(table.high_water(), 3);
        assert_eq!(table.capacity(), 3);
    }
}
