//! Custom Waker implementation
//!
//! This module provides a custom Waker that integrates with our executor
//! to schedule tasks when they become ready.
//!
//! Wakers own bounded, Arc-backed notifier state. They remain safe when moved
//! to another thread or retained after task cancellation/shutdown.

use crossbeam_queue::ArrayQueue;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, AtomicU16, Ordering},
    Arc,
};
use std::task::Waker;

#[cfg(loom)]
use loom::sync::atomic::{AtomicU8 as ControlAtomicU8, Ordering as ControlOrdering};
#[cfg(not(loom))]
use std::sync::atomic::{AtomicU8 as ControlAtomicU8, Ordering as ControlOrdering};

/// Full generational identity for a task slot.
///
/// `slot` is owned by `shard`; `generation` changes on every reuse.  Keeping
/// all four components in the identity prevents a delayed wake/cancel from
/// addressing a replacement task (ABA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskKey {
    pub runtime_generation: u16,
    pub shard: u16,
    pub slot: u16,
    pub generation: u16,
}

static NEXT_RUNTIME_GENERATION: AtomicU16 = AtomicU16::new(1);

fn allocate_runtime_generation(counter: &AtomicU16) -> u16 {
    loop {
        let current = counter.load(Ordering::Acquire);
        assert_ne!(current, 0, "runtime generation space exhausted");
        let next = current.wrapping_add(1);
        if counter
            .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return current;
        }
    }
}

/// Allocate a non-zero runtime identity for task keys. Once the compact key
/// space is exhausted, fail closed instead of reusing a live identity.
pub(crate) fn next_runtime_generation() -> u16 {
    allocate_runtime_generation(&NEXT_RUNTIME_GENERATION)
}

impl TaskKey {
    pub const fn new(runtime_generation: u16, shard: u16, slot: u16, generation: u16) -> Self {
        Self {
            runtime_generation,
            shard,
            slot,
            generation,
        }
    }

    pub const fn is_live(self) -> bool {
        self.generation != 0
    }
}

/// Bounded shard-local arena with generational slot allocation.
///
/// A slot is returned to the free structure only through `remove`; `reserve`
/// then advances its generation before handing it out again. Once a slot
/// reaches `u16::MAX`, it is permanently retired rather than wrapping to a
/// prior key. Keys from a prior occupant therefore cannot alias a later task.
pub struct TaskArena<T> {
    runtime_generation: u16,
    shard: u16,
    slots: Vec<Option<T>>,
    generations: Vec<u16>,
    /// Free-slot stack. Stack order (LIFO) is not part of any contract:
    /// cross-shard and local admission keys come from monotonic per-core
    /// counters and `reserve` only needs *a* vacant slot. Membership is
    /// indexed by `free_pos`, which is what makes external admission O(1):
    /// the admitted slot is evicted with one swap_remove instead of the
    /// O(|free|) linear scan this structure used before (65,536 entries at
    /// arena creation, scanned once per admitted task — the 175x spawn-storm
    /// admission cost, DECISION_LOG 2026-10-31).
    free: Vec<u16>,
    /// `free_pos[slot]` is the slot's index in `free`, or [`NOT_IN_FREE`].
    /// Invariant: a slot appears in `free` at most once, and only while it is
    /// vacant — `insert` rejects and `insert_external` evicts on this
    /// structure, so no admission path can push a duplicate.
    free_pos: Vec<u32>,
    #[cfg(test)]
    scan_steps: usize,
    _local: PhantomData<Rc<()>>,
}

/// Sentinel in [`TaskArena::free_pos`] for a slot absent from the free
/// structure. `u32` (not `u16`) keeps the sentinel disjoint from real
/// indices at the 65,536-slot capacity bound.
const NOT_IN_FREE: u32 = u32::MAX;

impl<T> TaskArena<T> {
    pub fn with_capacity(runtime_generation: u16, shard: u16, capacity: usize) -> Self {
        assert!(
            capacity <= u16::MAX as usize + 1,
            "task arena capacity exceeds key space"
        );
        let mut free = Vec::with_capacity(capacity);
        let mut free_pos = Vec::with_capacity(capacity);
        for slot in 0..capacity {
            free.push(slot as u16);
            free_pos.push(slot as u32);
        }
        Self {
            runtime_generation,
            shard,
            slots: (0..capacity).map(|_| None).collect(),
            generations: vec![0; capacity],
            free,
            free_pos,
            #[cfg(test)]
            scan_steps: 0,
            _local: PhantomData,
        }
    }

    /// Reserve a vacant slot. `None` means bounded capacity is exhausted or
    /// every remaining slot has exhausted its generation space.
    pub fn reserve(&mut self) -> Option<TaskKey> {
        while let Some(slot) = self.free.pop() {
            self.note_scan(1);
            self.free_pos[slot as usize] = NOT_IN_FREE;
            let Some(generation) = self.generations[slot as usize].checked_add(1) else {
                // Reusing this slot would eventually recreate a stale TaskKey.
                // Keep it out of the free structure permanently instead.
                continue;
            };
            self.generations[slot as usize] = generation;
            return Some(TaskKey::new(
                self.runtime_generation,
                self.shard,
                slot,
                generation,
            ));
        }
        None
    }

    pub fn insert(&mut self, key: TaskKey, value: T) -> bool {
        let Some(slot) = self.slots.get_mut(key.slot as usize) else {
            return false;
        };
        if key.runtime_generation != self.runtime_generation
            || key.shard != self.shard
            || key.generation == 0
            || self.generations[key.slot as usize] != key.generation
            || slot.is_some()
            // A vacant slot that is still in the free structure belongs to no
            // live key: admitting a replayed completed key here would occupy
            // a slot that `reserve` can still hand out, which is the
            // resurrection the no-duplicate-slot invariant exists to prevent.
            || self.free_pos[key.slot as usize] != NOT_IN_FREE
        {
            return false;
        }
        *slot = Some(value);
        true
    }

    /// Admit an externally allocated key (for example, a bounded cross-shard
    /// message). The first key initializes a vacant slot; every reuse must
    /// advance the arena generation without wrapping, so a delayed old message
    /// cannot recreate a terminal occupant.
    ///
    /// O(1) worst case: the admitted slot leaves the free structure through
    /// one indexed swap_remove, never a scan.
    pub fn insert_external(&mut self, key: TaskKey, value: T) -> bool {
        if !self.can_insert_external(key) {
            return false;
        }
        let slot_index = key.slot as usize;
        self.generations[slot_index] = key.generation;
        self.evict_from_free(slot_index);
        self.slots[slot_index] = Some(value);
        true
    }

    /// Resolve an externally minted key to the key the arena can actually
    /// admit: the requested key when its slot is vacant and its generation
    /// advances, otherwise a vacant slot from [`TaskArena::reserve`].
    ///
    /// External keys come from a monotonic per-shard sequence counter whose
    /// `slot` field is `sequence as u16`, so the 65,537th spawn names the same
    /// slot as the first. A long-lived first task would occupy it forever and
    /// every later spawn would wait for a slot that never frees. Relocating to
    /// a vacant slot turns that wrap into ordinary admission.
    pub fn admit_external_key(&mut self, key: TaskKey) -> Option<TaskKey> {
        if self.can_insert_external(key) {
            return Some(key);
        }
        self.reserve()
    }

    /// Insert under a key returned by [`TaskArena::admit_external_key`] (or
    /// [`TaskArena::reserve`]).
    ///
    /// Unlike [`TaskArena::insert_external`] this accepts a key whose
    /// generation was already advanced by `reserve`, while still refusing a
    /// key older than the slot's current generation.
    pub fn insert_admitted(&mut self, key: TaskKey, value: T) -> bool {
        if key.runtime_generation != self.runtime_generation
            || key.shard != self.shard
            || key.generation == 0
        {
            return false;
        }
        let slot_index = key.slot as usize;
        if slot_index >= self.slots.len()
            || self.slots[slot_index].is_some()
            || key.generation < self.generations[slot_index]
        {
            return false;
        }
        self.generations[slot_index] = key.generation;
        self.evict_from_free(slot_index);
        self.slots[slot_index] = Some(value);
        true
    }

    /// Remove `slot_index` from the free structure in O(1).
    fn evict_from_free(&mut self, slot_index: usize) {
        self.note_scan(1);
        let pos = self.free_pos[slot_index];
        if pos == NOT_IN_FREE {
            // Vacant slot that was never re-queued (a reserved-but-dropped
            // key): nothing to evict.
            return;
        }
        debug_assert!((pos as usize) < self.free.len());
        self.free_pos[slot_index] = NOT_IN_FREE;
        let last = self.free.len() - 1;
        self.free.swap_remove(pos as usize);
        if pos as usize != last {
            // Fix the position of the element swapped into the vacated index.
            let moved = self.free[pos as usize] as usize;
            self.free_pos[moved] = pos;
        }
    }

    /// Return a just-vacated slot to the free structure in O(1).
    fn return_to_free(&mut self, slot: u16) {
        self.note_scan(1);
        if self.free_pos[slot as usize] != NOT_IN_FREE {
            // Unreachable while "occupied implies not in free" holds; the
            // guard keeps a duplicate push structurally impossible even if a
            // future path breaks that invariant.
            return;
        }
        self.free_pos[slot as usize] = self.free.len() as u32;
        self.free.push(slot);
    }

    /// Check owner-side admission without consuming the task value. This lets
    /// a bounded caller retain an already accepted task while its selected
    /// slot is still occupied, then retry after terminal cleanup.
    pub(crate) fn can_insert_external(&self, key: TaskKey) -> bool {
        if key.runtime_generation != self.runtime_generation
            || key.shard != self.shard
            || key.generation == 0
        {
            return false;
        }
        let slot_index = key.slot as usize;
        if self.slots.get(slot_index).is_none_or(Option::is_some) {
            return false;
        }
        let current_generation = self.generations[slot_index];
        current_generation == 0 || key.generation > current_generation
    }

    pub fn get(&self, key: TaskKey) -> Option<&T> {
        if self.matches(key) {
            self.slots[key.slot as usize].as_ref()
        } else {
            None
        }
    }

    pub fn get_mut(&mut self, key: TaskKey) -> Option<&mut T> {
        if self.matches(key) {
            self.slots[key.slot as usize].as_mut()
        } else {
            None
        }
    }

    pub fn remove(&mut self, key: TaskKey) -> Option<T> {
        if !self.matches(key) {
            return None;
        }
        let value = self.slots[key.slot as usize].take();
        if value.is_some() {
            self.return_to_free(key.slot);
        }
        value
    }

    pub fn len(&self) -> usize {
        self.slots.iter().filter(|slot| slot.is_some()).count()
    }

    /// Iterate over occupied slots without exposing arena internals.
    pub fn iter(&self) -> impl Iterator<Item = Option<&T>> {
        self.slots.iter().map(Option::as_ref)
    }

    /// Drop all occupants and make every slot available for a future
    /// generation. Generation values are intentionally retained.
    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.take();
        }
        self.free.clear();
        self.free
            .extend((0..self.slots.len()).map(|slot| slot as u16));
        self.free_pos.clear();
        self.free_pos
            .extend((0..self.slots.len()).map(|slot| slot as u32));
        self.note_scan(self.slots.len());
    }

    /// Test-only scan-cost accounting: every free-structure element examined
    /// by any arena operation is reported here. O(1) admission reports a
    /// constant per operation; any future traversal of `free` must report its
    /// element count through this helper so
    /// `insert_external_storm_admission_is_constant_cost` fails if admission
    /// ever becomes a linear scan again.
    #[cfg(test)]
    fn note_scan(&mut self, steps: usize) {
        self.scan_steps += steps;
    }

    #[cfg(not(test))]
    fn note_scan(&mut self, _steps: usize) {}

    #[cfg(test)]
    fn scanned_steps(&self) -> usize {
        self.scan_steps
    }

    /// Test-only integrity check of the free-structure invariants:
    /// no duplicate slots, `free_pos` agrees with `free`, and no occupied
    /// slot is present in the free structure.
    #[cfg(test)]
    fn free_structure_is_consistent(&self) -> bool {
        if self.free.len() > self.slots.len() {
            return false;
        }
        let mut seen = vec![false; self.slots.len()];
        for (pos, &slot) in self.free.iter().enumerate() {
            if self.free_pos[slot as usize] != pos as u32 {
                return false;
            }
            if seen[slot as usize] {
                return false;
            }
            seen[slot as usize] = true;
            if self.slots[slot as usize].is_some() {
                return false;
            }
        }
        true
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    fn matches(&self, key: TaskKey) -> bool {
        key.runtime_generation == self.runtime_generation
            && key.shard == self.shard
            && key.generation != 0
            && self.generations.get(key.slot as usize) == Some(&key.generation)
            && self.slots[key.slot as usize].is_some()
    }
}

/// A task ID that uniquely identifies a task in the executor.
///
/// Kept as a compact public wrapper for API compatibility; use [`TaskId::key`]
/// whenever addressing task storage. New IDs are always encoded from a full
/// [`TaskKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskId(pub u64);

impl TaskId {
    const FIELD_MASK: u64 = 0xffff;

    pub fn from_key(key: TaskKey) -> Self {
        Self(
            (key.runtime_generation as u64) << 48
                | (key.shard as u64) << 32
                | (key.slot as u64) << 16
                | key.generation as u64,
        )
    }

    pub fn key(self) -> TaskKey {
        TaskKey::new(
            (self.0 >> 48) as u16,
            (self.0 >> 32) as u16,
            ((self.0 >> 16) & Self::FIELD_MASK) as u16,
            (self.0 & Self::FIELD_MASK) as u16,
        )
    }

    pub fn cpu_id(&self) -> usize {
        self.key().shard as usize
    }

    pub fn sequence(&self) -> u32 {
        self.key().slot as u32
    }

    pub fn new(core_id: usize, sequence: u32) -> Self {
        Self::new_for_runtime(1, core_id, sequence)
    }

    pub fn new_for_runtime(runtime_generation: u16, core_id: usize, sequence: u32) -> Self {
        assert!(
            core_id <= u16::MAX as usize,
            "core id exceeds task key space"
        );
        // Keep the historical `(core, u32 sequence)` constructor while
        // splitting sequence into bounded slot + generation fields. This
        // prevents the old u32 truncation from silently aliasing a live slot.
        let slot = sequence as u16;
        let generation_raw = (sequence >> 16).saturating_add(1);
        assert!(
            generation_raw <= u16::MAX as u32,
            "task sequence exceeds the representable generation space"
        );
        let generation = generation_raw as u16;
        Self::from_key(TaskKey::new(
            runtime_generation,
            core_id as u16,
            slot,
            generation,
        ))
    }
}

/// Bounded, cross-thread-safe ready queue retained by each waker.
pub type ReadyQueue = Arc<ArrayQueue<TaskId>>;
pub(crate) type OverflowHint = Arc<AtomicBool>;

/// Atomic lifecycle protocol shared by every production waker state.
///
/// Keeping liveness and scheduling in one CAS state prevents a remote wake
/// from setting `scheduled` after the owner has deactivated the task. The
/// queued task id may still be stale when the race is already in flight, but
/// it can no longer leave the closed waker's state armed.
struct WakeControl {
    state: ControlAtomicU8,
    overflowed: AtomicBool,
}

const WAKE_ACTIVE: u8 = 1;
const WAKE_SCHEDULED: u8 = 2;
const WAKE_CLOSED: u8 = 4;

impl WakeControl {
    fn new() -> Self {
        Self {
            state: ControlAtomicU8::new(WAKE_ACTIVE),
            overflowed: AtomicBool::new(false),
        }
    }

    fn try_schedule(&self) -> bool {
        let previous = self.state.fetch_or(WAKE_SCHEDULED, ControlOrdering::AcqRel);
        previous & WAKE_ACTIVE != 0 && previous & WAKE_SCHEDULED == 0 && previous & WAKE_CLOSED == 0
    }

    fn clear_scheduled(&self) {
        self.state
            .fetch_and(!WAKE_SCHEDULED, ControlOrdering::AcqRel);
    }

    #[cfg(loom)]
    fn is_active(&self) -> bool {
        let state = self.state.load(ControlOrdering::Acquire);
        state & WAKE_ACTIVE != 0 && state & WAKE_CLOSED == 0
    }

    #[cfg(loom)]
    fn is_scheduled(&self) -> bool {
        let state = self.state.load(ControlOrdering::Acquire);
        state & WAKE_SCHEDULED != 0 && state & WAKE_CLOSED == 0
    }

    fn set_overflowed(&self, value: bool) {
        self.overflowed.store(value, Ordering::Release);
    }

    fn is_overflowed(&self) -> bool {
        self.overflowed.load(Ordering::Acquire)
    }

    fn begin_poll(&self) {
        self.clear_scheduled();
        self.set_overflowed(false);
    }

    fn deactivate(&self) {
        self.state.fetch_or(WAKE_CLOSED, ControlOrdering::AcqRel);
        self.state
            .fetch_and(!(WAKE_ACTIVE | WAKE_SCHEDULED), ControlOrdering::AcqRel);
        self.set_overflowed(false);
    }
}

#[doc(hidden)]
pub struct WakerState {
    task_id: TaskId,
    queue: ReadyQueue,
    owner_thread: std::thread::Thread,
    control: WakeControl,
    overflow_hint: Option<OverflowHint>,
}

impl WakerState {
    pub(crate) fn new_with_overflow_hint(
        task_id: TaskId,
        queue: ReadyQueue,
        overflow_hint: Option<OverflowHint>,
    ) -> Arc<Self> {
        Arc::new(Self {
            task_id,
            queue,
            owner_thread: std::thread::current(),
            control: WakeControl::new(),
            overflow_hint,
        })
    }
    #[inline]
    pub(crate) fn schedule(&self) {
        if !self.control.try_schedule() {
            return;
        }
        if self.queue.push(self.task_id).is_err() {
            // Clear scheduled flag FIRST so any racing owner thread retry can acquire the schedule bit.
            self.control.clear_scheduled();
            // Keep a sticky marker. There may be no later wake call after a
            // one-shot future observes a full queue; the owner-side retry
            // closes that lost-wake window without growing the queue.
            self.control.set_overflowed(true);
            if let Some(hint) = &self.overflow_hint {
                hint.store(true, Ordering::Release);
            }
            // Wake the owner even when the queue is full: the owner-side
            // retry path is what makes the sticky marker observable before
            // the worker parks.
            if std::thread::current().id() != self.owner_thread.id() {
                self.owner_thread.unpark();
            }
            return;
        }
        self.control.set_overflowed(false);
        // A wake originating on the owner thread cannot be racing that
        // thread's park: the thread is currently executing this call. Avoid
        // the unnecessary futex/unpark path while retaining the cross-thread
        // wake needed by escaped wakers.
        if std::thread::current().id() != self.owner_thread.id() {
            self.owner_thread.unpark();
        }
    }

    /// Retry a previously failed enqueue after the owner made queue capacity
    /// available. Returns whether the retry successfully queued the task.
    pub(crate) fn retry_overflowed(&self) -> bool {
        if !self.control.is_overflowed() {
            return false;
        }
        self.schedule();
        !self.control.is_overflowed()
    }
    pub(crate) fn begin_poll(&self) {
        self.control.begin_poll();
    }
    #[doc(hidden)]
    pub fn deactivate(&self) {
        self.control.deactivate();
    }
}

struct ArcWakeImpl(Arc<WakerState>);
impl futures::task::ArcWake for ArcWakeImpl {
    fn wake_by_ref(this: &Arc<Self>) {
        this.0.schedule();
    }
}

#[doc(hidden)]
pub fn create_waker(task_id: TaskId, queue: ReadyQueue) -> (Waker, Arc<WakerState>) {
    create_waker_with_overflow_hint(task_id, queue, None)
}

pub(crate) fn create_waker_with_overflow_hint(
    task_id: TaskId,
    queue: ReadyQueue,
    overflow_hint: Option<OverflowHint>,
) -> (Waker, Arc<WakerState>) {
    let state = WakerState::new_with_overflow_hint(task_id, queue, overflow_hint);
    (
        futures::task::waker(Arc::new(ArcWakeImpl(state.clone()))),
        state,
    )
}

pub struct MinissWaker;

// Arc-backed waker state is Send + Sync by construction.

impl MinissWaker {
    /// Create a new waker for the given task
    ///
    /// Takes an Arc-owned bounded ready queue.
    pub fn create_waker(task_id: TaskId, queue: ReadyQueue) -> Waker {
        create_waker(task_id, queue).0
    }
}

/// Create a dummy waker for simple polling scenarios
/// This is used when we don't need proper task scheduling
pub fn dummy_waker() -> Waker {
    futures::task::noop_waker()
}

#[cfg(test)]
mod tests {
    use super::*;

    static_assertions::assert_not_impl_any!(TaskArena<()>: Send, Sync);
    static_assertions::assert_impl_all!(WakerState: Send, Sync);
    static_assertions::assert_impl_all!(TaskId: Copy, Send, Sync);
    static_assertions::assert_impl_all!(ReadyQueue: Clone, Send, Sync);

    #[test]
    fn task_arena_rejects_stale_key_after_slot_reuse() {
        let mut arena = TaskArena::with_capacity(7, 2, 1);
        let old = arena.reserve().expect("first slot available");
        assert!(arena.insert(old, "old"));
        assert_eq!(arena.get(old), Some(&"old"));
        assert_eq!(arena.remove(old), Some("old"));

        let replacement = arena
            .reserve()
            .expect("slot returned after terminal cleanup");
        assert_eq!(replacement.slot, old.slot);
        assert_ne!(replacement.generation, old.generation);
        assert!(arena.insert(replacement, "replacement"));
        assert_eq!(arena.get(old), None);
        assert_eq!(arena.remove(old), None);
        assert_eq!(arena.get(replacement), Some(&"replacement"));
    }

    #[test]
    fn task_arena_is_bounded_and_rejects_wrong_shard() {
        let mut arena = TaskArena::<u8>::with_capacity(3, 1, 1);
        let key = arena.reserve().unwrap();
        assert!(arena.reserve().is_none());
        assert!(!arena.insert_external(TaskKey::new(3, 1, 1, 1), 9));
        assert!(!arena.insert(TaskKey::new(3, 2, key.slot, key.generation), 1));
        assert!(arena.insert(key, 1));
    }

    #[test]
    fn task_arena_external_admission_advances_generation() {
        let mut arena = TaskArena::<u8>::with_capacity(4, 3, 1);
        let first = TaskKey::new(4, 3, 0, 1);
        assert!(arena.insert_external(first, 7));
        assert!(!arena.insert_external(first, 8));
        assert_eq!(arena.remove(first), Some(7));
        let next = TaskKey::new(4, 3, 0, 2);
        assert!(arena.insert_external(next, 8));
        assert_eq!(arena.get(first), None);
        assert_eq!(arena.get(next), Some(&8));
    }

    #[test]
    fn task_arena_external_admission_can_skip_rejected_generation_without_reviving_it() {
        let mut arena = TaskArena::<u8>::with_capacity(4, 3, 1);
        let first = TaskKey::new(4, 3, 0, 1);
        let skipped = TaskKey::new(4, 3, 0, 2);
        let replacement = TaskKey::new(4, 3, 0, 3);

        assert!(arena.insert_external(first, 7));
        assert!(!arena.insert_external(skipped, 8));
        assert_eq!(arena.remove(first), Some(7));
        assert!(arena.insert_external(replacement, 9));
        assert!(!arena.insert_external(skipped, 8));
        assert_eq!(arena.get(replacement), Some(&9));
    }

    #[test]
    fn task_arena_retires_slots_after_generation_exhaustion_without_wrapping() {
        let mut arena = TaskArena::<u8>::with_capacity(4, 3, 2);
        let exhausted = TaskKey::new(4, 3, 0, u16::MAX);
        assert!(arena.insert_external(exhausted, 7));
        assert_eq!(arena.remove(exhausted), Some(7));

        let remaining = arena.reserve().expect("the other slot remains available");
        assert_eq!(remaining.slot, 1);
        assert_eq!(
            arena.reserve(),
            None,
            "the exhausted slot must stay retired"
        );

        let wrapped = TaskKey::new(4, 3, 0, 1);
        assert!(!arena.can_insert_external(wrapped));
        assert!(!arena.insert_external(wrapped, 8));
        assert_eq!(arena.get(exhausted), None);
    }

    /// Adversarial spawn-storm regression: 20,000 interleaved external
    /// admission/completion cycles against a production-sized (65,536-slot)
    /// arena. This is the shape the 5 s keep-alive smoke never produces and
    /// the T3 spawn storm does: the free structure stays near its capacity
    /// bound for every admission, so the pre-fix `retain` scan cost
    /// ~65,536 steps per task (~1.3e9 steps for this storm; measured
    /// 104.6 µs/task vs tokio's 0.6 µs). Admission must stay O(1): the
    /// test-only scan counter must remain a small constant multiple of the
    /// operation count.
    #[test]
    fn insert_external_storm_admission_is_constant_cost() {
        const RUNTIME_GENERATION: u16 = 9;
        const CAPACITY: usize = 65_536;
        const STORM: usize = 20_000;
        let mut arena = TaskArena::<()>::with_capacity(RUNTIME_GENERATION, 0, CAPACITY);
        for i in 0..STORM {
            let slot = (i % CAPACITY) as u16;
            // Same derivation as the production per-core counter: the slot
            // wraps through the whole key space, the generation strictly
            // increases per slot across wraps.
            let generation = (i / CAPACITY + 1) as u16;
            let key = TaskKey::new(RUNTIME_GENERATION, 0, slot, generation);
            assert!(arena.insert_external(key, ()), "admission {i} rejected");
            assert_eq!(arena.remove(key), Some(()));
            if i % 1_000 == 0 {
                // Keep the `reserve` path hot under the same counter: one
                // executor-style reserve/insert/remove cycle.
                let reserved = arena.reserve().expect("executor slot available");
                assert!(arena.insert(reserved, ()));
                assert_eq!(arena.remove(reserved), Some(()));
            }
        }
        assert!(
            arena.scanned_steps() <= 4 * STORM,
            "free-structure scan cost {} for {STORM} admissions: O(n) admission regression",
            arena.scanned_steps()
        );
        assert!(arena.is_empty());
        assert!(arena.free_structure_is_consistent());
    }

    /// Double-free and stale-replay adversarial: the no-duplicate-slot
    /// invariant the old `retain` enforced must hold when a completed key is
    /// replayed through every admission path, and `reserve` must hand each
    /// slot out exactly once.
    #[test]
    fn double_free_and_stale_replay_cannot_duplicate_free_slots() {
        let mut arena = TaskArena::<u8>::with_capacity(5, 1, 4);
        let key = TaskKey::new(5, 1, 2, 1);
        assert!(arena.insert_external(key, 7));
        assert_eq!(arena.remove(key), Some(7));
        // Double free: the second remove has nothing to take and must not
        // queue the slot twice.
        assert_eq!(arena.remove(key), None);
        // Stale replay through `insert`: the completed key's generation still
        // matches the vacant slot, but the slot is already queued for
        // `reserve`, so admission must reject the resurrection.
        assert!(!arena.insert(key, 8));
        // Stale replay through `insert_external`: the same-generation key is
        // not strictly newer.
        assert!(!arena.insert_external(key, 8));
        assert!(arena.free_structure_is_consistent());

        // Every slot is handed out exactly once, and the replayed slot comes
        // back with a fresh generation only through `reserve`.
        let reserved: Vec<u16> = (0..4)
            .map(|_| arena.reserve().expect("slot available").slot)
            .collect();
        let mut sorted = reserved.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
        assert!(arena.reserve().is_none());
        assert!(arena.free_structure_is_consistent());

        // Reuse, complete, then replay both the old and the new key: only the
        // first remove wins, and the slot is re-queued exactly once.
        let replacement = TaskKey::new(5, 1, 2, 2);
        assert!(arena.insert(replacement, 9));
        assert_eq!(arena.remove(replacement), Some(9));
        assert_eq!(arena.remove(replacement), None);
        assert_eq!(arena.remove(key), None);
        assert!(arena.free_structure_is_consistent());
        let mut handed_out = Vec::new();
        while let Some(reserved) = arena.reserve() {
            handed_out.push(reserved.slot);
        }
        // Slots 0, 1, 3 are still held by the first drain's keys; the only
        // slot returned to the free structure is slot 2, exactly once.
        assert_eq!(handed_out, vec![2]);
        assert!(arena.free_structure_is_consistent());
    }

    /// Storm + generation-exhaustion interaction: churning a slot through its
    /// whole generation space with interleaved admission/completion must
    /// still retire it at `u16::MAX` without wrap, while the other slot
    /// keeps serving the storm.
    #[test]
    fn admission_storm_retires_slots_at_generation_exhaustion_without_wrapping() {
        let mut arena = TaskArena::<u8>::with_capacity(4, 3, 2);
        for generation in 1..=u16::MAX {
            let key = TaskKey::new(4, 3, 0, generation);
            assert!(arena.insert_external(key, 1), "generation {generation}");
            assert_eq!(arena.remove(key), Some(1));
            if generation % 997 == 0 {
                // Interleave churn on the neighbouring slot so the free
                // structure exercises middle-element eviction and re-queue.
                let neighbour = TaskKey::new(4, 3, 1, generation / 997);
                assert!(arena.insert_external(neighbour, 2));
                assert_eq!(arena.remove(neighbour), Some(2));
            }
            if generation % 8_191 == 0 {
                assert!(arena.free_structure_is_consistent());
            }
        }
        // Slot 0 reached `u16::MAX` and is permanently retired: `reserve`
        // must only ever return slot 1, and no wrapped key may revive slot 0.
        let other = arena.reserve().expect("the other slot remains available");
        assert_eq!(other.slot, 1);
        assert!(
            arena.reserve().is_none(),
            "exhausted slot must stay retired"
        );
        let wrapped = TaskKey::new(4, 3, 0, 1);
        assert!(!arena.can_insert_external(wrapped));
        assert!(!arena.insert_external(wrapped, 8));
        assert!(arena.is_empty());
        assert!(arena.free_structure_is_consistent());
    }

    #[test]
    fn task_id_round_trip_preserves_full_identity() {
        let key = TaskKey::new(19, 7, 513, 42);
        let id = TaskId::from_key(key);
        assert_eq!(id.key(), key);
        assert_eq!(id.cpu_id(), 7);
        assert_eq!(id.sequence(), 513);
    }

    #[test]
    fn test_waker_creation() {
        let queue = Arc::new(ArrayQueue::new(16));
        let task_id = TaskId(42);
        let waker = MinissWaker::create_waker(task_id, queue.clone());

        // Wake the task
        waker.wake();

        // Check that task was added to queue
        assert_eq!(queue.pop(), Some(task_id));
    }

    #[test]
    fn test_waker_clone() {
        let queue = Arc::new(ArrayQueue::new(16));
        let task_id = TaskId(99);

        let waker1 = MinissWaker::create_waker(task_id, queue.clone());
        let waker2 = waker1.clone();

        // Both wakers should work
        waker1.wake();
        waker2.wake();

        // Should have two entries in queue
        assert_eq!(queue.pop(), Some(task_id));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn test_waker_wake_by_ref() {
        let queue = Arc::new(ArrayQueue::new(16));
        let task_id = TaskId(123);

        let waker = MinissWaker::create_waker(task_id, queue.clone());

        // Wake by reference
        waker.wake_by_ref();

        // Task should be in queue
        assert_eq!(queue.pop(), Some(task_id));

        // Waker should still be usable
        waker.wake();
        assert_eq!(queue.pop(), None); // deduplicated while still scheduled
    }

    /// Verify cloned Arc-backed wakers drop cleanly.
    #[test]
    fn test_waker_drop_after_clone() {
        let queue = Arc::new(ArrayQueue::new(16));
        let task_id = TaskId(77);

        let waker = MinissWaker::create_waker(task_id, queue.clone());
        let cloned = waker.clone();

        // Drop the original
        drop(waker);

        // The clone should still work (wake_by_ref doesn't consume)
        cloned.wake_by_ref();
        assert_eq!(queue.pop(), Some(task_id));

        // Drop the clone (both should drop cleanly)
        drop(cloned);
    }

    #[test]
    fn full_ready_queue_retries_sticky_wake_after_drain() {
        let queue = Arc::new(ArrayQueue::new(1));
        let overflow_hint = Arc::new(AtomicBool::new(false));
        let occupied = TaskId::new(0, 1);
        let pending = TaskId::new(0, 2);
        queue.push(occupied).unwrap();

        let (_waker, state) =
            create_waker_with_overflow_hint(pending, queue.clone(), Some(overflow_hint.clone()));
        state.schedule();
        assert!(overflow_hint.load(Ordering::Acquire));
        assert_eq!(queue.pop(), Some(occupied));

        // No second wake is issued: owner-side retry must deliver the
        // original one-shot wake once capacity is available.
        assert!(state.retry_overflowed());
        assert_eq!(queue.pop(), Some(pending));
    }

    #[cfg(loom)]
    #[test]
    fn loom_wake_racing_with_deactivate_cannot_rearm_closed_state() {
        loom::model(|| {
            let control = loom::sync::Arc::new(WakeControl::new());
            let remote = control.clone();
            let thread = loom::thread::spawn(move || {
                let _ = remote.try_schedule();
            });

            control.deactivate();
            thread.join().expect("wake thread panicked");

            assert!(!control.is_active());
            assert!(!control.is_scheduled());
        });
    }

    #[test]
    #[should_panic(expected = "task sequence exceeds the representable generation space")]
    fn task_id_rejects_generation_saturation_instead_of_aliasing() {
        let _ = TaskId::new_for_runtime(1, 0, u32::MAX);
    }

    #[test]
    fn runtime_generation_exhaustion_fails_closed_without_reuse() {
        let counter = AtomicU16::new(u16::MAX - 1);
        assert_eq!(allocate_runtime_generation(&counter), u16::MAX - 1);
        assert_eq!(allocate_runtime_generation(&counter), u16::MAX);
        assert_eq!(counter.load(Ordering::Acquire), 0);
        assert!(std::panic::catch_unwind(|| allocate_runtime_generation(&counter)).is_err());
    }

    #[test]
    fn admit_external_key_relocates_a_wrapped_slot_onto_a_vacant_one() {
        let mut arena = TaskArena::<u32>::with_capacity(5, 0, 4);
        let first = TaskKey::new(5, 0, 0, 1);
        assert_eq!(arena.admit_external_key(first), Some(first));
        assert!(arena.insert_admitted(first, 10));

        // Sequence 65,536 names slot 0 again with a newer generation while the
        // long-lived first task still occupies it.
        let wrapped = TaskKey::new(5, 0, 0, 2);
        let admitted = arena
            .admit_external_key(wrapped)
            .expect("a vacant slot exists");
        assert_ne!(admitted.slot, 0, "occupied slot must not be reused");
        assert!(arena.insert_admitted(admitted, 20));
        assert_eq!(arena.get(first), Some(&10));
        assert_eq!(arena.get(admitted), Some(&20));

        // A key older than the slot's generation is still refused.
        assert!(!arena.insert_admitted(TaskKey::new(5, 0, 1, 0), 30));
        assert!(arena.remove(first).is_some());
        assert!(arena.remove(admitted).is_some());
        assert!(arena.is_empty());
    }
}
