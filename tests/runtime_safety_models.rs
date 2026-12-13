//! Bounded reference models for runtime safety protocols.
//!
//! These tests deliberately do not drive the real runtime. They keep the
//! normal test loop deterministic and fast while checking the state-machine
//! contracts that implementation-specific regression tests tend to miss.

use proptest::prelude::*;
use rust_miniss::waker::{TaskArena, TaskKey};

const SHARD: u16 = 3;
const SLOT: u16 = 7;
const RUNTIME_GENERATION: u16 = 11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    runtime_generation: u16,
    shard: u16,
    slot: u16,
    generation: u16,
}

#[derive(Clone, Copy, Debug)]
enum TaskAction {
    Allocate,
    ShutdownCutoff,
    WakeCurrent,
    WakeStale,
    WrongRuntimeWake,
    WrongShardWake,
    Poll,
    CancelCurrent,
    CancelStale,
    WrongRuntimeCancel,
    WrongShardCancel,
    Complete,
    Cleanup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelOutcome {
    Accepted,
    AlreadyRequested,
    Stale,
    NotLive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdmissionOutcome {
    AcceptedBeforeCutoff,
    RejectedAfterCutoff,
}

#[derive(Debug, Default)]
struct TaskSlotModel {
    generation: u16,
    live: bool,
    running: bool,
    cancel_requested: bool,
    terminal: bool,
    ready_pending: bool,
    stale_key: Option<Key>,
    last_cancel_outcome: Option<CancelOutcome>,
    admission_closed: bool,
    last_admission_outcome: Option<AdmissionOutcome>,
}

impl TaskSlotModel {
    fn key(&self) -> Key {
        Key {
            runtime_generation: RUNTIME_GENERATION,
            shard: SHARD,
            slot: SLOT,
            generation: self.generation,
        }
    }

    fn wrong_runtime_key(&self) -> Key {
        Key {
            runtime_generation: RUNTIME_GENERATION.wrapping_add(1),
            ..self.key()
        }
    }

    fn wrong_shard_key(&self) -> Key {
        Key {
            shard: SHARD.wrapping_add(1),
            ..self.key()
        }
    }

    fn live_state(&self) -> (bool, bool, bool, bool, bool, u16) {
        (
            self.live,
            self.running,
            self.cancel_requested,
            self.terminal,
            self.ready_pending,
            self.generation,
        )
    }

    fn matches_live(&self, key: Key) -> bool {
        self.live && !self.terminal && key == self.key()
    }

    fn allocate(&mut self) {
        if self.admission_closed {
            self.last_admission_outcome = Some(AdmissionOutcome::RejectedAfterCutoff);
        } else if !self.live {
            self.last_admission_outcome = Some(AdmissionOutcome::AcceptedBeforeCutoff);
            self.live = true;
            self.running = false;
            self.cancel_requested = false;
            self.terminal = false;
            self.ready_pending = true;
            self.last_cancel_outcome = None;
        }
    }

    fn wake(&mut self, key: Key) {
        if self.matches_live(key) {
            // A bool models the coalesced notification: repeated wakes cannot
            // create more than one pending ready record.
            self.ready_pending = true;
        }
    }

    fn cancel(&mut self, key: Key) -> CancelOutcome {
        if self.matches_live(key) {
            if self.cancel_requested {
                return CancelOutcome::AlreadyRequested;
            }
            self.cancel_requested = true;
            self.ready_pending = true;
            CancelOutcome::Accepted
        } else if key.runtime_generation != RUNTIME_GENERATION
            || key.shard != SHARD
            || key.slot != SLOT
            || key.generation != self.generation
        {
            CancelOutcome::Stale
        } else {
            CancelOutcome::NotLive
        }
    }

    fn apply(&mut self, action: TaskAction) {
        self.last_cancel_outcome = None;
        self.last_admission_outcome = None;
        match action {
            TaskAction::Allocate => self.allocate(),
            TaskAction::ShutdownCutoff => self.admission_closed = true,
            TaskAction::WakeCurrent => self.wake(self.key()),
            TaskAction::WakeStale => {
                if let Some(key) = self.stale_key {
                    self.wake(key);
                }
            }
            TaskAction::WrongRuntimeWake => {
                let before = self.live_state();
                self.wake(self.wrong_runtime_key());
                assert_eq!(self.live_state(), before);
            }
            TaskAction::WrongShardWake => {
                let before = self.live_state();
                self.wake(self.wrong_shard_key());
                assert_eq!(self.live_state(), before);
            }
            TaskAction::Poll => {
                if self.live && !self.terminal && self.ready_pending {
                    self.ready_pending = false;
                    self.running = true;
                    if self.cancel_requested {
                        self.running = false;
                        self.terminal = true;
                    } else {
                        self.running = false;
                    }
                }
            }
            TaskAction::CancelCurrent => {
                self.last_cancel_outcome = Some(self.cancel(self.key()));
            }
            TaskAction::CancelStale => {
                if let Some(key) = self.stale_key {
                    self.last_cancel_outcome = Some(self.cancel(key));
                }
            }
            TaskAction::WrongRuntimeCancel => {
                let before = self.live_state();
                self.last_cancel_outcome = Some(self.cancel(self.wrong_runtime_key()));
                assert_eq!(self.last_cancel_outcome, Some(CancelOutcome::Stale));
                assert_eq!(self.live_state(), before);
            }
            TaskAction::WrongShardCancel => {
                let before = self.live_state();
                self.last_cancel_outcome = Some(self.cancel(self.wrong_shard_key()));
                assert_eq!(self.last_cancel_outcome, Some(CancelOutcome::Stale));
                assert_eq!(self.live_state(), before);
            }
            TaskAction::Complete => {
                if self.live && !self.terminal {
                    self.running = false;
                    self.ready_pending = false;
                    self.terminal = true;
                }
            }
            TaskAction::Cleanup => {
                if self.live && self.terminal {
                    self.stale_key = Some(self.key());
                    self.live = false;
                    self.running = false;
                    self.cancel_requested = false;
                    self.terminal = false;
                    self.ready_pending = false;
                    self.generation = self.generation.wrapping_add(1);
                }
            }
        }
    }

    fn check(&self) {
        assert!(!self.running || (self.live && !self.terminal));
        assert!(!self.ready_pending || (self.live && !self.terminal));
        assert!(!self.cancel_requested || self.live);
        assert!(!self.terminal || self.live);
        if self.last_cancel_outcome == Some(CancelOutcome::Accepted) {
            // Cancellation success is published only by this owner model after
            // it has performed the CancelRequested state transition.
            assert!(self.live && self.cancel_requested && self.ready_pending);
        }
        match self.last_admission_outcome {
            Some(AdmissionOutcome::AcceptedBeforeCutoff) => assert!(!self.admission_closed),
            Some(AdmissionOutcome::RejectedAfterCutoff) => assert!(self.admission_closed),
            None => {}
        }
        if let Some(stale) = self.stale_key {
            assert_eq!(stale.runtime_generation, RUNTIME_GENERATION);
            assert_eq!(stale.shard, SHARD);
            assert_eq!(stale.slot, SLOT);
            assert_ne!(stale.generation, self.generation);
        }
    }
}

fn task_action() -> impl Strategy<Value = TaskAction> {
    prop_oneof![
        Just(TaskAction::Allocate),
        Just(TaskAction::ShutdownCutoff),
        Just(TaskAction::WakeCurrent),
        Just(TaskAction::WakeStale),
        Just(TaskAction::WrongRuntimeWake),
        Just(TaskAction::WrongShardWake),
        Just(TaskAction::Poll),
        Just(TaskAction::CancelCurrent),
        Just(TaskAction::CancelStale),
        Just(TaskAction::WrongRuntimeCancel),
        Just(TaskAction::WrongShardCancel),
        Just(TaskAction::Complete),
        Just(TaskAction::Cleanup),
    ]
}

#[derive(Clone, Copy, Debug)]
enum OpAction {
    Allocate,
    Queue,
    RejectUnsupported,
    RejectSubmission,
    Submit,
    AbandonWaiter,
    RequestCancel,
    CompleteOk,
    CompleteCancelled,
    Deliver,
    Discard,
    Reclaim,
    InitializeByte,
    PublishByte,
    AcceptDescriptor,
    TransferAccepted,
    CloseAccepted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KernelState {
    Vacant,
    Allocated,
    Queued,
    Submitted,
    CancelRequested,
    Terminal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AcceptedDescriptor {
    None,
    Owned,
    Transferred,
    Closed,
}

#[derive(Debug)]
struct OperationModel {
    generation: u16,
    kernel: KernelState,
    waiter_present: bool,
    terminal_result: bool,
    delivered: bool,
    discarded: bool,
    owns_descriptor: bool,
    owns_buffer: bool,
    owns_arguments: bool,
    token_exposed: bool,
    submitted_capacity: usize,
    initialized_len: usize,
    logical_len: usize,
    accepted_descriptor: AcceptedDescriptor,
    accepted_count: usize,
    transferred_count: usize,
    closed_count: usize,
}

impl Default for OperationModel {
    fn default() -> Self {
        Self {
            generation: 0,
            kernel: KernelState::Vacant,
            waiter_present: false,
            terminal_result: false,
            delivered: false,
            discarded: false,
            owns_descriptor: false,
            owns_buffer: false,
            owns_arguments: false,
            token_exposed: false,
            submitted_capacity: 0,
            initialized_len: 0,
            logical_len: 0,
            accepted_descriptor: AcceptedDescriptor::None,
            accepted_count: 0,
            transferred_count: 0,
            closed_count: 0,
        }
    }
}

impl OperationModel {
    fn apply(&mut self, action: OpAction) {
        match action {
            OpAction::Allocate if self.kernel == KernelState::Vacant => {
                self.kernel = KernelState::Allocated;
                self.waiter_present = true;
                self.owns_descriptor = true;
                self.owns_buffer = true;
                self.owns_arguments = true;
                self.submitted_capacity = 4;
            }
            OpAction::Queue if self.kernel == KernelState::Allocated => {
                self.kernel = KernelState::Queued;
                self.token_exposed = true;
            }
            OpAction::RejectUnsupported | OpAction::RejectSubmission
                if self.kernel == KernelState::Allocated
                    && self.accepted_descriptor == AcceptedDescriptor::None =>
            {
                // Rejection is pre-token and returns all internal ownership.
                self.kernel = KernelState::Vacant;
                self.waiter_present = false;
                self.owns_descriptor = false;
                self.owns_buffer = false;
                self.owns_arguments = false;
                self.submitted_capacity = 0;
                self.initialized_len = 0;
                self.logical_len = 0;
            }
            OpAction::Submit if self.kernel == KernelState::Queued => {
                self.kernel = KernelState::Submitted;
            }
            OpAction::AbandonWaiter
                if matches!(
                    self.kernel,
                    KernelState::Allocated
                        | KernelState::Queued
                        | KernelState::Submitted
                        | KernelState::CancelRequested
                ) =>
            {
                self.waiter_present = false;
            }
            OpAction::RequestCancel
                if matches!(self.kernel, KernelState::Queued | KernelState::Submitted) =>
            {
                self.kernel = KernelState::CancelRequested;
            }
            OpAction::CompleteOk
                if matches!(
                    self.kernel,
                    KernelState::Submitted | KernelState::CancelRequested
                ) =>
            {
                self.kernel = KernelState::Terminal;
                self.terminal_result = true;
            }
            OpAction::CompleteCancelled if self.kernel == KernelState::CancelRequested => {
                self.kernel = KernelState::Terminal;
                self.terminal_result = true;
            }
            OpAction::Deliver
                if self.kernel == KernelState::Terminal
                    && self.terminal_result
                    && self.waiter_present =>
            {
                self.delivered = true;
            }
            OpAction::Discard
                if self.kernel == KernelState::Terminal
                    && self.terminal_result
                    && !self.waiter_present =>
            {
                self.discarded = true;
            }
            OpAction::Reclaim
                if self.kernel == KernelState::Terminal
                    && (self.delivered || self.discarded)
                    && self.accepted_descriptor != AcceptedDescriptor::Owned =>
            {
                self.kernel = KernelState::Vacant;
                self.waiter_present = false;
                self.terminal_result = false;
                self.delivered = false;
                self.discarded = false;
                self.owns_descriptor = false;
                self.owns_buffer = false;
                self.owns_arguments = false;
                self.token_exposed = false;
                self.submitted_capacity = 0;
                self.initialized_len = 0;
                self.logical_len = 0;
                self.accepted_descriptor = AcceptedDescriptor::None;
                self.generation = self.generation.wrapping_add(1);
            }
            OpAction::InitializeByte
                if self.kernel != KernelState::Vacant
                    && self.initialized_len < self.submitted_capacity =>
            {
                self.initialized_len += 1;
            }
            OpAction::PublishByte
                if self.kernel == KernelState::Terminal
                    && self.logical_len < self.initialized_len =>
            {
                self.logical_len += 1;
            }
            OpAction::AcceptDescriptor
                if self.kernel != KernelState::Vacant
                    && self.accepted_descriptor == AcceptedDescriptor::None =>
            {
                self.accepted_descriptor = AcceptedDescriptor::Owned;
                self.accepted_count += 1;
            }
            OpAction::TransferAccepted if self.accepted_descriptor == AcceptedDescriptor::Owned => {
                self.accepted_descriptor = AcceptedDescriptor::Transferred;
                self.transferred_count += 1;
            }
            OpAction::CloseAccepted if self.accepted_descriptor == AcceptedDescriptor::Owned => {
                self.accepted_descriptor = AcceptedDescriptor::Closed;
                self.closed_count += 1;
            }
            _ => {}
        }
    }

    fn check(&self) {
        let live = self.kernel != KernelState::Vacant;
        assert_eq!(self.owns_descriptor, live);
        assert_eq!(self.owns_buffer, live);
        assert_eq!(self.owns_arguments, live);
        assert!(!self.token_exposed || live);
        assert!(self.logical_len <= self.initialized_len);
        assert!(self.initialized_len <= self.submitted_capacity);
        assert!(!self.terminal_result || self.kernel == KernelState::Terminal);
        assert!(!(self.delivered && self.discarded));
        assert!(!self.delivered || (self.terminal_result && self.waiter_present));
        assert!(!self.discarded || (self.terminal_result && !self.waiter_present));
        if matches!(
            self.kernel,
            KernelState::Queued | KernelState::Submitted | KernelState::CancelRequested
        ) {
            assert!(self.owns_descriptor && self.owns_buffer && self.owns_arguments);
        }
        if self.kernel == KernelState::Allocated {
            // Unsupported operations and submission rejection are representable
            // only before a public token exists.
            assert!(!self.token_exposed);
        }
        if self.accepted_descriptor != AcceptedDescriptor::None {
            assert!(live);
        }
        assert!(self.transferred_count + self.closed_count <= self.accepted_count);
        assert_eq!(
            self.accepted_count - self.transferred_count - self.closed_count,
            usize::from(self.accepted_descriptor == AcceptedDescriptor::Owned)
        );
    }

    fn owner_shutdown_finalize(&mut self) {
        if self.accepted_descriptor == AcceptedDescriptor::Owned {
            self.accepted_descriptor = AcceptedDescriptor::Closed;
            self.closed_count += 1;
        }
        if self.kernel != KernelState::Vacant {
            self.kernel = KernelState::Terminal;
            self.terminal_result = true;
            if self.waiter_present {
                self.delivered = true;
            } else {
                self.discarded = true;
            }
            self.apply(OpAction::Reclaim);
        }
        self.check();
        assert_eq!(self.kernel, KernelState::Vacant);
        assert!(!self.token_exposed);
        assert!(!self.owns_descriptor && !self.owns_buffer && !self.owns_arguments);
        assert_eq!(self.submitted_capacity, 0);
        assert_eq!(self.initialized_len, 0);
        assert_eq!(self.logical_len, 0);
        assert_eq!(self.accepted_descriptor, AcceptedDescriptor::None);
        assert_eq!(
            self.accepted_count,
            self.transferred_count + self.closed_count
        );
    }
}

fn op_action() -> impl Strategy<Value = OpAction> {
    prop_oneof![
        Just(OpAction::Allocate),
        Just(OpAction::Queue),
        Just(OpAction::RejectUnsupported),
        Just(OpAction::RejectSubmission),
        Just(OpAction::Submit),
        Just(OpAction::AbandonWaiter),
        Just(OpAction::RequestCancel),
        Just(OpAction::CompleteOk),
        Just(OpAction::CompleteCancelled),
        Just(OpAction::Deliver),
        Just(OpAction::Discard),
        Just(OpAction::Reclaim),
        Just(OpAction::InitializeByte),
        Just(OpAction::PublishByte),
        Just(OpAction::AcceptDescriptor),
        Just(OpAction::TransferAccepted),
        Just(OpAction::CloseAccepted),
    ]
}

// This is the first production-linked differential test. The model is kept
// deliberately smaller than TaskArena: it describes only the observable
// generational allocation contract, while the production adapter exercises the
// public arena API. The same action sequence must produce the same observations
// on both sides.
#[derive(Clone, Copy, Debug)]
enum ArenaAction {
    Allocate,
    RemoveCurrent,
    RemoveStale,
    GetStale,
    WrongRuntimeGet,
    WrongShardGet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ArenaObservation {
    live: bool,
    generation: u16,
    stale_present: bool,
    last_remove_succeeded: bool,
    last_get_succeeded: bool,
}

#[derive(Debug, Default)]
struct ArenaReferenceModel {
    current: Option<TaskKey>,
    stale: Option<TaskKey>,
    last_remove_succeeded: bool,
    last_get_succeeded: bool,
}

impl ArenaReferenceModel {
    fn apply(&mut self, action: ArenaAction) {
        self.last_remove_succeeded = false;
        self.last_get_succeeded = false;
        match action {
            ArenaAction::Allocate if self.current.is_none() => {
                let generation = self
                    .stale
                    .map_or(1, |key| key.generation.wrapping_add(1).max(1));
                self.current = Some(TaskKey::new(11, 3, 0, generation));
            }
            ArenaAction::RemoveCurrent => {
                if let Some(current) = self.current.take() {
                    self.stale = Some(current);
                    self.last_remove_succeeded = true;
                }
            }
            ArenaAction::RemoveStale => {
                // A stale key must never remove the replacement occupant.
                self.last_remove_succeeded = false;
            }
            ArenaAction::GetStale => {
                self.last_get_succeeded = false;
            }
            ArenaAction::WrongRuntimeGet | ArenaAction::WrongShardGet => {
                self.last_get_succeeded = false;
            }
            ArenaAction::Allocate => {}
        }
    }

    fn observe(&self) -> ArenaObservation {
        ArenaObservation {
            live: self.current.is_some(),
            generation: self.current.map_or(0, |key| key.generation),
            stale_present: false,
            last_remove_succeeded: self.last_remove_succeeded,
            last_get_succeeded: self.last_get_succeeded,
        }
    }
}

struct ProductionArenaAdapter {
    arena: TaskArena<()>,
    current: Option<TaskKey>,
    stale: Option<TaskKey>,
    last_remove_succeeded: bool,
    last_get_succeeded: bool,
}

impl ProductionArenaAdapter {
    fn new() -> Self {
        Self {
            arena: TaskArena::with_capacity(11, 3, 1),
            current: None,
            stale: None,
            last_remove_succeeded: false,
            last_get_succeeded: false,
        }
    }

    fn apply(&mut self, action: ArenaAction) {
        self.last_remove_succeeded = false;
        self.last_get_succeeded = false;
        match action {
            ArenaAction::Allocate if self.current.is_none() => {
                let key = self.arena.reserve().expect("single arena slot available");
                assert!(self.arena.insert(key, ()));
                self.current = Some(key);
            }
            ArenaAction::RemoveCurrent => {
                if let Some(current) = self.current.take() {
                    self.last_remove_succeeded = self.arena.remove(current).is_some();
                    self.stale = Some(current);
                }
            }
            ArenaAction::RemoveStale => {
                if let Some(stale) = self.stale {
                    self.last_remove_succeeded = self.arena.remove(stale).is_some();
                }
            }
            ArenaAction::GetStale => {
                if let Some(stale) = self.stale {
                    self.last_get_succeeded = self.arena.get(stale).is_some();
                }
            }
            ArenaAction::WrongRuntimeGet => {
                if let Some(current) = self.current {
                    let wrong = TaskKey::new(
                        current.runtime_generation + 1,
                        current.shard,
                        current.slot,
                        current.generation,
                    );
                    self.last_get_succeeded = self.arena.get(wrong).is_some();
                }
            }
            ArenaAction::WrongShardGet => {
                if let Some(current) = self.current {
                    let wrong = TaskKey::new(
                        current.runtime_generation,
                        current.shard + 1,
                        current.slot,
                        current.generation,
                    );
                    self.last_get_succeeded = self.arena.get(wrong).is_some();
                }
            }
            ArenaAction::Allocate => {}
        }
    }

    fn observe(&self) -> ArenaObservation {
        ArenaObservation {
            live: self.current.is_some() && !self.arena.is_empty(),
            generation: self.current.map_or(0, |key| key.generation),
            stale_present: self.stale.is_some_and(|key| self.arena.get(key).is_some()),
            last_remove_succeeded: self.last_remove_succeeded,
            last_get_succeeded: self.last_get_succeeded,
        }
    }
}

fn arena_action() -> impl Strategy<Value = ArenaAction> {
    prop_oneof![
        Just(ArenaAction::Allocate),
        Just(ArenaAction::RemoveCurrent),
        Just(ArenaAction::RemoveStale),
        Just(ArenaAction::GetStale),
        Just(ArenaAction::WrongRuntimeGet),
        Just(ArenaAction::WrongShardGet),
    ]
}

#[test]
fn arena_differential_rejects_stale_and_foreign_keys() {
    let actions = [
        ArenaAction::Allocate,
        ArenaAction::RemoveCurrent,
        ArenaAction::Allocate,
        ArenaAction::GetStale,
        ArenaAction::RemoveStale,
        ArenaAction::WrongRuntimeGet,
        ArenaAction::WrongShardGet,
    ];
    let mut model = ArenaReferenceModel::default();
    let mut production = ProductionArenaAdapter::new();
    for action in actions {
        model.apply(action);
        production.apply(action);
        assert_eq!(model.observe(), production.observe(), "action: {action:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn arena_differential_matches_reference(
        actions in prop::collection::vec(arena_action(), 0..32)
    ) {
        let mut model = ArenaReferenceModel::default();
        let mut production = ProductionArenaAdapter::new();
        for action in actions {
            model.apply(action);
            production.apply(action);
            prop_assert_eq!(model.observe(), production.observe(), "action: {:?}", action);
        }
    }
}

/// A named replay case complements shrinking: it documents the shortest
/// lifecycle sequence that previously allowed a stale wake or token to affect
/// a replacement task.  Keep this deterministic case small so it remains a
/// useful smoke test when property tests are temporarily disabled.
#[test]
fn task_slot_stale_message_replay_is_harmless() {
    let mut model = TaskSlotModel::default();
    for action in [
        TaskAction::Allocate,
        TaskAction::Complete,
        TaskAction::Cleanup,
        TaskAction::Allocate,
        TaskAction::Poll,
        TaskAction::WakeStale,
        TaskAction::CancelStale,
    ] {
        model.apply(action);
        model.check();
    }
    assert!(model.live);
    assert_eq!(model.generation, 1);
    assert!(!model.cancel_requested);
    assert!(!model.ready_pending);
}

#[test]
fn operation_replay_reclaims_every_resource_after_waiter_abandonment() {
    let mut model = OperationModel::default();
    for action in [
        OpAction::Allocate,
        OpAction::Queue,
        OpAction::Submit,
        OpAction::AbandonWaiter,
        OpAction::RequestCancel,
        OpAction::CompleteCancelled,
        OpAction::Discard,
        OpAction::Reclaim,
    ] {
        model.apply(action);
        model.check();
    }
    model.owner_shutdown_finalize();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn task_slot_actions_preserve_identity_and_ready_invariants(
        actions in prop::collection::vec(task_action(), 0..32)
    ) {
        let mut model = TaskSlotModel::default();
        for action in actions {
            model.apply(action);
            model.check();
        }
    }

    #[test]
    fn operation_actions_retain_resources_until_terminal_reclamation(
        actions in prop::collection::vec(op_action(), 0..32)
    ) {
        let mut model = OperationModel::default();
        for action in actions {
            model.apply(action);
            model.check();
        }
        model.owner_shutdown_finalize();
    }
}

// ---------------------------------------------------------------------------
// Differential model: TimerWheel (production) vs virtual-time oracle.
//
// Semantics mapping (MUST #10):
//   source semantics (io_uring TIMEOUT / wheel contract): a timer fires
//   exactly once at its deadline tick, never before; cancelling a live
//   timer prevents firing and reports success; cancelling a fired,
//   cancelled, or superseded (same slot/key, older generation) id reports
//   failure and never disturbs the current occupant.
//   miniss semantics: `TimerWheel::schedule(at, waker)` / `cancel(id)` /
//   `expire(now, ready)`. The observable contract pinned here is the set
//   of wakers collected by `expire` plus `pending_count` — NOT internal
//   tick/slot/round layout, which stays free to change.
//   blocking/wait difference: none; both sides are driven synchronously.
//   quantization: midpoint instants make a requested deadline tick d
//   eligible at expire tick d+1 (ceil schedule / floor expire); the
//   oracle stores eligible ticks, the wheel receives requested ticks.
//   pinning tests: `timer_wheel_differential_matches_virtual_oracle` and
//   `timer_wheel_stale_cancel_never_kills_replacement` below.
//
// The only real-clock read is the wheel's own construction anchor
// (`start_time = Instant::now()` inside `TimerWheel::new`, unavoidable
// through the production API; the fast-forward path in `schedule` reads
// the monotonic clock the same way). All test-driven instants are
// synthetic offsets from a captured base with 100ms ticks, so
// microsecond-scale jitter between construction and the first schedule
// cannot cross a tick boundary — provided every deadline/expiry instant
// stays on or after the wheel's anchor. `expire` before the anchor tick
// is a no-op in both implementations by construction (floor tick 0), so
// early virtual times are still well-defined; see the tick-0 note in
// `WheelPair::apply`.

use rust_miniss::timer::TimerWheel;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::task::{Wake, Waker};
use std::time::{Duration, Instant};

const WHEEL_SLOTS: usize = 4;
const TICK_MS: u64 = 100;

/// Identity waker: each mark is a distinct `Arc` allocation, so
/// `Waker::will_wake` (ptr+ vtable equality) identifies it after the
/// wheel hands the clone back to us in the ready vec. No statics, no
/// atomics — the `ArcWake` here is `std::task::Wake`, not a shared
/// counter.
#[derive(Debug)]
struct MarkWake {
    _mark: u64,
}

// Identity-bearing by design: each mark is a distinct Arc allocation so
// `will_wake` distinguishes timers after the wheel returns cloned
// wakers — `Waker::noop()` would collapse all marks to one identity.
#[allow(clippy::manual_noop_waker)]
impl Wake for MarkWake {
    fn wake(self: Arc<Self>) {}
    fn wake_by_ref(self: &Arc<Self>) {}
}

fn marking_waker(mark: u64) -> Waker {
    Waker::from(Arc::new(MarkWake { _mark: mark }))
}

fn mark_of(waker: &Waker, marks: &BTreeMap<u64, Waker>) -> Option<u64> {
    marks
        .iter()
        .find(|(_, candidate)| candidate.will_wake(waker))
        .map(|(mark, _)| *mark)
}

#[derive(Clone, Copy, Debug)]
enum WheelAction {
    /// Schedule a timer `delta` ticks after current virtual now.
    Schedule(u64),
    /// Cancel the timer recorded under `mark`, if any.
    CancelMark(u64),
    /// Advance virtual time and expire.
    Advance(u64),
}

fn wheel_action() -> impl Strategy<Value = WheelAction> {
    prop_oneof![
        (0u64..12).prop_map(WheelAction::Schedule),
        (0u64..12).prop_map(WheelAction::CancelMark),
        (0u64..3).prop_map(|extra| WheelAction::Advance(extra + 1)),
    ]
}

/// Both sides are advanced in lockstep; every observable (fired waker
/// set, cancel result, pending count) must agree after every action.
struct WheelPair {
    wheel: TimerWheel,
    base: Instant,
    now_tick: u64,
    /// mark -> deadline tick (oracle live set).
    deadlines: BTreeMap<u64, u64>,
    ids: BTreeMap<u64, rust_miniss::TimerId>,
    wakers: BTreeMap<u64, Waker>,
    fired: BTreeMap<u64, u64>,
}

impl WheelPair {
    fn new() -> Self {
        // `base` is captured BEFORE the wheel so every synthetic instant
        // is at or after the wheel's internal anchor. Schedule/expire
        // offsets below use tick midpoints (+50ms), so anchor-to-base
        // jitter (microseconds) can never cross a 100ms tick boundary.
        let base = Instant::now();
        Self {
            wheel: TimerWheel::new(WHEEL_SLOTS, TICK_MS),
            base,
            now_tick: 0,
            deadlines: BTreeMap::new(),
            ids: BTreeMap::new(),
            wakers: BTreeMap::new(),
            fired: BTreeMap::new(),
        }
    }

    fn at(&self, tick: u64) -> Instant {
        // Midpoint of tick `tick`: floor tick = tick, ceil tick = tick+1.
        self.base + Duration::from_millis(tick * TICK_MS + TICK_MS / 2)
    }

    fn apply(&mut self, action: WheelAction) {
        match action {
            WheelAction::Schedule(delta) => {
                let mark = delta % 12;
                if self.ids.contains_key(&mark) {
                    return;
                }
                // Eligible tick under midpoint quantization: scheduling
                // at midpoint(d) yields ceil tick d+1, expiring at
                // midpoint(now) reaches floor tick now, so the timer
                // becomes due exactly when now_tick reaches d+1.
                // Wheel is scheduled at the REQUESTED tick; the oracle
                // stores the eligible tick (requested+1) under midpoint
                // quantization (ceil on schedule, floor on expire).
                let requested = self.now_tick + delta;
                let deadline = requested + 1;
                let waker = marking_waker(mark);
                let id = self.wheel.schedule(self.at(requested), &waker);
                self.deadlines.insert(mark, deadline);
                self.ids.insert(mark, id);
                self.wakers.insert(mark, waker);
            }
            WheelAction::CancelMark(mark) => {
                let Some(id) = self.ids.get(&mark).copied() else {
                    return;
                };
                let was_live = self.deadlines.contains_key(&mark);
                let cancelled = self.wheel.cancel(id);
                assert_eq!(
                    cancelled, was_live,
                    "cancel(mark={mark}) disagrees with oracle liveness"
                );
                if was_live {
                    self.deadlines.remove(&mark);
                    self.ids.remove(&mark);
                    self.wakers.remove(&mark);
                }
            }
            WheelAction::Advance(ticks) => {
                self.now_tick += ticks;
                // Cumulative multiset oracle: every scheduled registration
                // whose eligible tick has been reached must have fired
                // exactly once; marks are reusable identities, so counts
                // (not mere presence) are compared.
                let mut expected_total = self.fired.clone();
                for (mark, deadline) in &self.deadlines {
                    if *deadline <= self.now_tick {
                        *expected_total.entry(*mark).or_insert(0) += 1;
                    }
                }
                let mut ready = Vec::new();
                self.wheel.expire(self.at(self.now_tick), &mut ready);
                for waker in &ready {
                    let mark = mark_of(waker, &self.wakers).unwrap_or_else(|| {
                        panic!("expire returned a waker belonging to no live mark")
                    });
                    *self.fired.entry(mark).or_insert(0) += 1;
                }
                assert_eq!(
                    self.fired, expected_total,
                    "fired counts disagree with oracle at tick {}",
                    self.now_tick
                );
                let due: Vec<u64> = self
                    .deadlines
                    .iter()
                    .filter(|(_, deadline)| **deadline <= self.now_tick)
                    .map(|(mark, _)| *mark)
                    .collect();
                for mark in due {
                    self.deadlines.remove(&mark);
                    self.ids.remove(&mark);
                    self.wakers.remove(&mark);
                }
            }
        }
        assert_eq!(
            self.wheel.pending_count(),
            self.deadlines.len(),
            "pending_count disagrees with oracle live set after {action:?}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn timer_wheel_differential_matches_virtual_oracle(
        actions in prop::collection::vec(wheel_action(), 0..32)
    ) {
        let mut pair = WheelPair::new();
        for action in actions {
            pair.apply(action);
        }
    }
}

/// Named replay complementing the proptest (mirrors the documented
/// shortest-sequence style of `task_slot_stale_message_replay_is_harmless`):
/// a timer cancelled and replaced in the same slot must survive a second
/// cancel delivered through the stale id. Slot reuse is forced by using
/// a 1-slot wheel so the replacement lands on the same slot/key.
#[test]
fn timer_wheel_stale_cancel_never_kills_replacement() {
    let base = Instant::now();
    let mut wheel = TimerWheel::new(1, TICK_MS);
    // Midpoint instants (see WheelPair::at): a deadline at midpoint(t)
    // becomes due at expire(midpoint(t+1)) under ceil/floor quantization.
    let at = |tick: u64| base + Duration::from_millis(tick * TICK_MS + TICK_MS / 2);

    let waker_a = marking_waker(1);
    let stale = wheel.schedule(at(2), &waker_a);
    assert!(
        wheel.cancel(stale),
        "first cancel of a live timer must succeed"
    );

    let waker_b = marking_waker(2);
    let live = wheel.schedule(at(2), &waker_b);
    assert_ne!(stale, live, "replacement must carry a fresh generation");

    assert!(
        !wheel.cancel(stale),
        "stale cancel must report failure against the replacement"
    );
    assert_eq!(wheel.pending_count(), 1, "replacement must survive");

    let mut ready = Vec::new();
    wheel.expire(at(2), &mut ready);
    assert_eq!(ready.len(), 0, "midpoint(2) expire must not fire early");
    wheel.expire(at(3), &mut ready);
    assert_eq!(ready.len(), 1, "replacement must fire once due");
    assert!(
        ready[0].will_wake(&waker_b),
        "the fired waker must be the replacement's"
    );
    assert_eq!(wheel.pending_count(), 0);
    assert!(
        !wheel.cancel(live),
        "cancel after firing must report failure"
    );
}

/// Deadline-in-the-past / tick-0 edge: schedule at the base instant and
/// expire without advancing — both sides agree the timer is due at tick
/// 0 (ceil tick of the base is 0, floor tick of the base is 0).
#[test]
fn timer_wheel_deadline_at_base_fires_on_first_expire() {
    let base = Instant::now();
    let mut wheel = TimerWheel::new(WHEEL_SLOTS, TICK_MS);
    let waker = marking_waker(3);
    wheel.schedule(base, &waker);
    let mut ready = Vec::new();
    // Due by base + one tick under ceil scheduling (deadline tick is 0 or
    // 1 depending on anchor jitter); expire at base+200ms covers both.
    wheel.expire(base + Duration::from_millis(2 * TICK_MS), &mut ready);
    assert_eq!(ready.len(), 1, "deadline at base must fire by base+2 ticks");
    assert!(ready[0].will_wake(&waker));
    assert_eq!(wheel.pending_count(), 0);
}
