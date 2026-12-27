//! TigerBeetle-style deterministic simulator for the runtime.
//!
//! The simulator runs the **production** single-shard event loop
//! (`CpuCore::run_one_turn`: task arena, ready/owner queues, waker delivery,
//! `IoFuture`/`ReadinessArm` slot protocol, timer wheel, `ResourceLedger`)
//! against a simulated kernel ([`SimIoProvider`] + [`SimDriver`]) on a virtual
//! timeline. The simulated kernel models a persistent in-memory filesystem,
//! pipes, synthetic streams, timers and both cancellation protocols; no real
//! kernel I/O, sockets, filesystem writes, threads or wall-clock reads happen
//! in a run (an `OwnedFd`-returning completion carries an OS `/dev/null`
//! placeholder descriptor purely as a token because the production API hands
//! back `OwnedFd`; the simulated disk itself never touches the host):
//!
//! * **Virtual time.** The kernel owns a microsecond clock; the production
//!   timer path reads it through `crate::clock::now()`, installed per turn with
//!   `VirtualClockGuard`. Time advances only when the simulated backend parks
//!   (to the next completion/timeout or by the park timeout).
//! * **Seed + journal.** Every nondeterministic choice — op latency, injected
//!   error, short-transfer size, completion shuffle, and any workload draw —
//!   comes from one seeded decision stream (`rng::DecisionSource`) that is also
//!   recorded. Same seed + same scenario ⇒ identical trace digest; the recorded
//!   journal replays the run exactly, independent of the PRNG stream.
//! * **Faults.** [`SimFaults`] injects legal kernel behaviours: submit
//!   rejection, I/O error, short reads/writes, chunk caps, completion-latency
//!   spread, and reordering of completions due at the same instant. Both
//!   backend protocols ([`IoProtocol::Completion`] and
//!   [`IoProtocol::Readiness`]) are selectable so cancellation semantics are
//!   exercised on each side.
//! * **Oracles.** After every turn the simulator checks the production
//!   quiescence snapshot and per-boundary accounting:
//!   - **Stuck (liveness):** tasks remain but no ready work, timer, message or
//!     timed kernel event can wake them — a lost wakeup/deadlock, reported as
//!     [`SimFailure::Stuck`] instead of hanging.
//!   - **Residue:** all tasks finished while the runtime still owns tasks,
//!     timers, pending operations, messages or unbalanced ledger entries
//!     (`CoreTerminationSnapshot::is_zero`) — reported as
//!     [`SimFailure::Residue`].
//!   - **Invariant:** op accounting and pipe byte accounting disagree
//!     (`SimKernel::check_invariants`) — [`SimFailure::Invariant`].
//!   - **Oracle:** a workload called [`SimContext::fail`] after its own check
//!     failed — [`SimFailure::Oracle`].
//!   - **Task panic:** production `CpuCore` isolates task panics; a panic in
//!     a simulated task is reported as [`SimFailure::TaskPanic`] instead of
//!     looking like a clean completion.
//! * **Replay and shrink.** [`SimReport::decisions`] is the complete journal a
//!   run consumed. [`Simulator::replay`] feeds it back; [`Simulator::shrink`]
//!   deletes chunks of the journal while the same failure (same
//!   [`SimFailure`] value) still reproduces, yielding a shorter schedule.
//!
//! # Semantics mapping (AGENTS.md MUST #10)
//!
//! | promise | miniss simulator semantics | blocking/wait difference | pinning test |
//! |---|---|---|---|
//! | a seed replays the same run | one seeded decision stream drives kernel + workload; trace digest is a pure function of the journal and scenario | none: single-threaded, virtual time | `same_seed_replays_identically_and_the_digest_is_pinned` |
//! | a recorded journal replays the run | `Simulator::replay` serves recorded draws before the seed stream | none | `decision_journal_replay_reproduces_the_run` |
//! | pipes preserve bytes and quiesce under faults | bounded FIFO pipe model + production ledger/quiescence oracle | none | `faulty_pipe_workload_quiesces_with_exact_bytes_across_seeds` |
//! | cancellation retires ops on both protocols | `Completion` publishes `ECANCELED`; `Readiness` retires synchronously | none | `cancellation_retires_ops_on_both_protocols` |
//! | timers respect virtual deadlines | production `SleepFuture`/`TimerWheel` against the virtual clock; `KernelTimeout` expires with `ETIME` | none | `timers_and_kernel_timeouts_respect_virtual_deadlines` |
//! | a stranded task is reported, not hung | liveness oracle returns `SimFailure::Stuck` | bounded by `max_steps` | `stuck_workload_is_reported_not_hung` |
//! | a leaked resource after all tasks finish is reported | quiescence oracle returns `SimFailure::Residue` | none | `residue_is_reported_when_a_task_leaves_a_timer` |
//! | a failing journal shrinks | `Simulator::shrink` deletes chunks while `failure` is unchanged | bounded attempt budget | `shrink_reduces_a_failing_decision_journal` |
//! | production `AsyncFile` reads/writes/truncates/allocates/syncs/xattrs over the simulated disk | in-memory inode store, virtual timestamps, `EINVAL`/`EEXIST`/`ENODATA` errno mapping; data persists across close/reopen | none | `production_async_file_roundtrips_on_simulated_disk`, `simulated_file_extended_ops_round_trip` |
//! | namespace ops and symlink resolution behave like the name model | `UnlinkAt`/`MkdirAt`/`RenameAt`/`LinkAt`/`SymlinkAt` + `OpenAt2` `RESOLVE_NO_SYMLINKS` | none | `simulated_filesystem_namespace_ops_match_name_model` |
//! | file I/O under injected faults is byte-exact and lease-balanced | short reads/writes, `EIO`, `ENOMEM` rejections; descriptor lease retained per operation and released at terminal | none | `simulated_filesystem_under_faults_preserves_bytes_and_balances_leases` |
//! | `AsyncFile::pipe` works over a simulated pipe | `Op::Pipe` creates a bounded simulated pipe with placeholder fds | none | `simulated_async_file_pipe_round_trips` |
//! | a simulated task panic fails the run | `CpuCore` panic-isolation hook records [`SimFailure::TaskPanic`] | none | `task_panic_is_reported_as_failure` |
//! | filesystem runs replay deterministically | every fs op draw is journaled; canonical fd ids keep the digest host-independent | none | `simulated_filesystem_run_is_seed_deterministic_and_replayable` |
//!
//! # Example
//!
//! ```
//! use rust_miniss::sim::{SimConfig, SimFailure, Simulator};
//! use std::time::Duration;
//!
//! let report = Simulator::run_scenario(SimConfig::seeded(1), |sim| {
//!     sim.spawn(async {
//!         rust_miniss::timer::sleep(Duration::from_millis(2)).await;
//!     });
//! });
//! assert_eq!(report.failure, None);
//! assert!(report.virtual_time_us >= 2_000);
//! ```

mod fs;
mod kernel;
mod rng;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub use kernel::{IoProtocol, SimCounters, SimFaults};
use kernel::{SimDriver, SimIoProvider};

use crate::clock::VirtualClockGuard;
use crate::multicore::{CoreTerminationSnapshot, CpuCore};
use crate::waker::TaskId;

pub(crate) struct SimShared {
    pub(crate) kernel: RefCell<kernel::SimKernel>,
    pub(crate) failure: RefCell<Option<&'static str>>,
    /// Set when production `CpuCore` catches a panic from a polled task or
    /// recipe. Production task panic isolation swallows the panic, so without
    /// this signal a panicking simulated task would look like a clean
    /// completion.
    pub(crate) task_panic: Cell<bool>,
}

thread_local! {
    /// Simulator whose turns are executing on this thread, if any.
    static ACTIVE_SIM: RefCell<Option<Rc<SimShared>>> = const { RefCell::new(None) };
}

/// Called by the production shard loop's panic-isolation arms. No-op outside a
/// simulator run (the common production case): the thread-local slot is empty.
pub(crate) fn note_task_panic() {
    let active = ACTIVE_SIM.with(|slot| slot.borrow().clone());
    if let Some(shared) = active {
        shared.task_panic.set(true);
    }
}

struct ActiveSimGuard(Option<Rc<SimShared>>);

impl ActiveSimGuard {
    fn enter(shared: Rc<SimShared>) -> Self {
        let previous = ACTIVE_SIM.with(|slot| slot.borrow_mut().replace(shared));
        Self(previous)
    }
}

impl Drop for ActiveSimGuard {
    fn drop(&mut self) {
        ACTIVE_SIM.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

/// Configuration for one simulated run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimConfig {
    /// Seed for the decision stream.
    pub seed: u64,
    /// Maximum simulated turns before [`SimFailure::BudgetExhausted`].
    pub max_steps: u64,
    /// Backend protocol the simulated `IoProvider` speaks.
    pub protocol: IoProtocol,
    /// Fault-injection knobs.
    pub faults: SimFaults,
    /// Park timeout handed to the simulated shard. With the default 1 ms the
    /// idle virtual clock advances in 1 ms steps, matching the production
    /// timer wheel's 1 ms resolution.
    pub park_timeout: Duration,
}

impl SimConfig {
    /// Defaults with the given seed.
    pub fn seeded(seed: u64) -> Self {
        Self {
            seed,
            ..Self::default()
        }
    }

    /// Replaces the fault knobs.
    pub fn with_faults(mut self, faults: SimFaults) -> Self {
        self.faults = faults;
        self
    }

    /// Selects the backend protocol.
    pub fn with_protocol(mut self, protocol: IoProtocol) -> Self {
        self.protocol = protocol;
        self
    }

    /// Sets the step budget.
    pub fn with_max_steps(mut self, max_steps: u64) -> Self {
        self.max_steps = max_steps;
        self
    }
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            seed: 0,
            max_steps: 100_000,
            protocol: IoProtocol::Completion,
            faults: SimFaults::default(),
            park_timeout: Duration::from_millis(1),
        }
    }
}

/// Why a simulated run failed (or would fail) the oracles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimFailure {
    /// A workload reported its own oracle failure via [`SimContext::fail`].
    Oracle(&'static str),
    /// A simulator/kernel accounting invariant tripped.
    Invariant(&'static str),
    /// Tasks remain but no wake source exists (lost wakeup or deadlock).
    Stuck,
    /// All tasks finished while the runtime still owns resources.
    Residue,
    /// The step budget ran out before quiescence.
    BudgetExhausted,
    /// A simulated task (or its construction recipe) panicked; production
    /// `CpuCore` isolates task panics, so the simulator reports them here.
    TaskPanic,
}

/// Outcome of one simulated run.
#[derive(Debug, Clone)]
pub struct SimReport {
    /// Seed used for draws past the replayed journal.
    pub seed: u64,
    /// Backend protocol of the run.
    pub protocol: IoProtocol,
    /// Simulated event-loop turns executed.
    pub steps: u64,
    /// Virtual time at the end of the run (microseconds since origin).
    pub virtual_time_us: u64,
    /// Order-sensitive digest of every kernel event (determinism pin).
    pub trace_digest: u64,
    /// Number of kernel events folded into `trace_digest`.
    pub events: usize,
    /// Kernel outcome counters.
    pub counters: SimCounters,
    /// First oracle failure, if any.
    pub failure: Option<SimFailure>,
    /// Decision journal consumed by this run (replay/shrink input).
    ///
    /// For a run produced by [`Simulator::run`] this is the complete draw
    /// stream and replaying it reproduces the report exactly. A report returned
    /// by [`Simulator::shrink`] may carry a shortened journal whose tail is
    /// completed from the seeded stream: replaying it reproduces the same
    /// failure and trace digest, while the replay's own report records the full
    /// stream including those fallback draws.
    pub decisions: Vec<u64>,
    /// Final quiescence snapshot of the simulated shard.
    pub snapshot: CoreTerminationSnapshot,
}

impl SimReport {
    /// Whether the run reached quiescence with no oracle failure.
    pub fn is_ok(&self) -> bool {
        self.failure.is_none()
    }

    /// Human-readable explanation of the failure (or `"ok"`).
    pub fn failure_detail(&self) -> String {
        match self.failure {
            None => "ok".to_string(),
            Some(SimFailure::Oracle(tag)) => format!("oracle failure: {tag}"),
            Some(SimFailure::Invariant(tag)) => format!("kernel invariant: {tag}"),
            Some(SimFailure::Stuck) => format!(
                "stuck: tasks={} ready={} owner_ready={} timers={} pending_ops={} inbox={}",
                self.snapshot.task_arena_len,
                self.snapshot.ready_queue_len,
                self.snapshot.owner_ready_len,
                self.snapshot.timer_count,
                self.snapshot.pending_operations,
                self.snapshot.message_inbox_len,
            ),
            Some(SimFailure::Residue) => {
                format!("residue after all tasks finished: {:?}", self.snapshot)
            }
            Some(SimFailure::BudgetExhausted) => format!(
                "budget exhausted after {} steps (tasks={} pending_ops={} timers={})",
                self.steps,
                self.snapshot.task_arena_len,
                self.snapshot.pending_operations,
                self.snapshot.timer_count,
            ),
            Some(SimFailure::TaskPanic) => {
                "a simulated task panicked (production CpuCore isolates task panics)".to_string()
            }
        }
    }
}

/// Handle a workload (or the setup closure) uses to observe the simulation and
/// draw journaled decisions. Cheap to clone; all clones refer to the same run.
#[derive(Clone)]
pub struct SimContext {
    shared: Rc<SimShared>,
}

impl SimContext {
    /// Current virtual time in microseconds since the simulator's origin.
    pub fn now_us(&self) -> u64 {
        self.shared.kernel.borrow().now_us()
    }

    /// Current virtual instant (`origin + now_us`).
    pub fn now_instant(&self) -> Instant {
        self.shared.kernel.borrow().now_instant()
    }

    /// Draws the next raw journal decision.
    pub fn next_decision(&self) -> u64 {
        self.shared.kernel.borrow_mut().next_decision()
    }

    /// Draws an unbiased value in `0..upper` (journaled).
    pub fn random_below(&self, upper: u64) -> u64 {
        self.shared.kernel.borrow_mut().random_below(upper)
    }

    /// Draws an unbiased value in `lo..hi_exclusive` (journaled).
    pub fn random_range(&self, lo: u64, hi_exclusive: u64) -> u64 {
        if hi_exclusive <= lo {
            lo
        } else {
            lo.saturating_add(self.random_below(hi_exclusive - lo))
        }
    }

    /// Creates a bounded simulated pipe (`capacity` bytes) and returns
    /// `(read_fd, write_fd)` synthetic descriptors for the modelled ops.
    pub fn open_pipe(&self, capacity: usize) -> (i32, i32) {
        self.shared.kernel.borrow_mut().open_pipe(capacity)
    }

    /// Records the first workload oracle failure. The run stops at the next
    /// turn boundary with [`SimFailure::Oracle`] naming `tag`.
    pub fn fail(&self, tag: &'static str) {
        let mut slot = self.shared.failure.borrow_mut();
        if slot.is_none() {
            *slot = Some(tag);
        }
    }

    /// The recorded workload oracle failure, if any.
    pub fn failed(&self) -> Option<&'static str> {
        *self.shared.failure.borrow()
    }
}

/// One simulated shard: production event loop + simulated kernel + virtual
/// clock. Single-threaded and `!Send` by construction.
pub struct Simulator {
    config: SimConfig,
    shared: Rc<SimShared>,
    core: CpuCore,
    driver: SimDriver,
    next_task_sequence: u32,
}

impl Simulator {
    /// Creates a recording simulator from `config`.
    pub fn new(config: SimConfig) -> Self {
        let decisions = rng::DecisionSource::recording(config.seed);
        Self::with_decisions(config, decisions)
    }

    /// Creates a simulator that replays `decisions` before falling back to the
    /// seeded stream (for journals longer than the recorded run, see
    /// [`rng::DecisionSource`]).
    pub fn replay(config: SimConfig, decisions: &[u64]) -> Self {
        let source = rng::DecisionSource::replaying(config.seed, decisions);
        Self::with_decisions(config, source)
    }

    fn with_decisions(config: SimConfig, decisions: rng::DecisionSource) -> Self {
        let origin = Instant::now();
        let kernel = kernel::SimKernel::new(origin, config.protocol, config.faults, decisions);
        let shared = Rc::new(SimShared {
            kernel: RefCell::new(kernel),
            failure: RefCell::new(None),
            task_panic: Cell::new(false),
        });
        let provider = SimIoProvider::new(shared.clone());
        let driver = SimDriver::new(shared.clone());
        // Install the virtual clock around core construction so the production
        // timer wheel anchors its `start_time` to the simulator's origin.
        let core = {
            let _clock = VirtualClockGuard::enter(origin);
            CpuCore::new_for_sim(0, Box::new(provider), config.park_timeout)
        };
        Self {
            config,
            shared,
            core,
            driver,
            next_task_sequence: 0,
        }
    }

    /// One turn of the production single-shard event loop.
    pub fn run(&mut self) -> SimReport {
        let _active = ActiveSimGuard::enter(self.shared.clone());
        let mut steps = 0u64;
        loop {
            if self.shared.task_panic.get() {
                let snapshot = self.core.sim_termination_snapshot();
                return self.finish(steps, Some(SimFailure::TaskPanic), snapshot);
            }
            if let Some(tag) = *self.shared.failure.borrow() {
                let snapshot = self.core.sim_termination_snapshot();
                return self.finish(steps, Some(SimFailure::Oracle(tag)), snapshot);
            }
            if let Err(tag) = self.shared.kernel.borrow().check_invariants() {
                let snapshot = self.core.sim_termination_snapshot();
                return self.finish(steps, Some(SimFailure::Invariant(tag)), snapshot);
            }
            let snapshot = self.core.sim_termination_snapshot();
            if snapshot.task_arena_len == 0 {
                let failure = if snapshot.is_zero() {
                    None
                } else {
                    Some(SimFailure::Residue)
                };
                return self.finish(steps, failure, snapshot);
            }
            let stuck = {
                let kernel = self.shared.kernel.borrow();
                snapshot.ready_queue_len == 0
                    && snapshot.owner_ready_len == 0
                    && snapshot.owner_completion_len == 0
                    && snapshot.message_inbox_len == 0
                    && snapshot.timer_count == 0
                    && !kernel.has_timed_events()
            };
            if stuck {
                return self.finish(steps, Some(SimFailure::Stuck), snapshot);
            }
            if steps >= self.config.max_steps {
                return self.finish(steps, Some(SimFailure::BudgetExhausted), snapshot);
            }
            let now = self.shared.kernel.borrow().now_instant();
            let _clock = VirtualClockGuard::enter(now);
            let _ = self.core.run_one_turn(&mut self.driver);
            steps += 1;
        }
    }

    /// Handle for workloads: clock, journaled random draws, pipes, oracle.
    pub fn context(&self) -> SimContext {
        SimContext {
            shared: self.shared.clone(),
        }
    }

    /// Current virtual time in microseconds.
    pub fn now_us(&self) -> u64 {
        self.shared.kernel.borrow().now_us()
    }

    /// Creates a bounded simulated pipe; returns `(read_fd, write_fd)`.
    pub fn open_pipe(&mut self, capacity: usize) -> (i32, i32) {
        self.shared.kernel.borrow_mut().open_pipe(capacity)
    }

    /// Spawns a shard-local task (`!Send` allowed) on the simulated core.
    ///
    /// The task is inserted directly into the production task arena and ready
    /// queue; it is polled by `CpuCore::run_one_turn` on later turns. Task ids
    /// are minted sequentially against the arena's 65,536-slot capacity.
    pub fn spawn<F>(&mut self, future: F)
    where
        F: Future<Output = ()> + 'static,
    {
        let task_id = TaskId::new_for_runtime(1, 0, self.next_task_sequence);
        self.next_task_sequence = self.next_task_sequence.wrapping_add(1);
        self.core.sim_spawn_local(task_id, Box::pin(future));
    }

    /// Decision journal recorded so far.
    pub fn decisions(&self) -> Vec<u64> {
        self.shared.kernel.borrow().decisions().to_vec()
    }

    /// Builds the report for the current state.
    fn finish(
        &self,
        steps: u64,
        failure: Option<SimFailure>,
        snapshot: CoreTerminationSnapshot,
    ) -> SimReport {
        let kernel = self.shared.kernel.borrow();
        SimReport {
            seed: self.config.seed,
            protocol: self.config.protocol,
            steps,
            virtual_time_us: kernel.now_us(),
            trace_digest: kernel.trace_digest(),
            events: kernel.event_count(),
            counters: kernel.counters(),
            failure,
            decisions: kernel.decisions().to_vec(),
            snapshot,
        }
    }

    /// Creates a simulator with `config`, runs `build` once to install the
    /// scenario, then runs it to quiescence or a named failure.
    pub fn run_scenario<F>(config: SimConfig, build: F) -> SimReport
    where
        F: FnOnce(&mut Simulator),
    {
        let mut sim = Self::new(config);
        build(&mut sim);
        sim.run()
    }

    /// Runs a scenario with `decisions` replayed before the seeded stream.
    pub fn replay_scenario<F>(config: SimConfig, decisions: &[u64], build: F) -> SimReport
    where
        F: FnOnce(&mut Simulator),
    {
        let mut sim = Self::replay(config, decisions);
        build(&mut sim);
        sim.run()
    }

    /// Shrinks a failing run's decision journal by deleting chunks while the
    /// same [`SimFailure`] still reproduces.
    ///
    /// `build` is called afresh for every attempt and must reconstruct the
    /// scenario from `sim` only (no captured mutable state). Returns the
    /// shortest report found within a bounded attempt budget; a green report or
    /// a budget exhaustion is returned unchanged. The returned report's
    /// `decisions` is a shortened journal (see [`SimReport::decisions`]):
    /// replaying it reproduces the same failure and trace digest, and the
    /// result is idempotent under replay.
    pub fn shrink<F>(config: SimConfig, build: F, initial: &SimReport) -> SimReport
    where
        F: Fn(&mut Simulator),
    {
        let Some(target) = initial.failure else {
            return initial.clone();
        };
        if matches!(target, SimFailure::BudgetExhausted) {
            return initial.clone();
        }
        const MAX_ATTEMPTS: usize = 512;

        let mut best_report = initial.clone();
        let mut best = initial.decisions.clone();
        let mut chunk = (best.len() / 2).max(1);
        let mut attempts = 0usize;

        while chunk >= 1 && attempts < MAX_ATTEMPTS && !best.is_empty() {
            let mut progress = false;
            let mut index = 0usize;
            while index < best.len() && attempts < MAX_ATTEMPTS {
                let end = (index + chunk).min(best.len());
                let mut candidate = best.clone();
                candidate.drain(index..end);
                attempts += 1;
                let report = Self::replay_scenario(config, &candidate, |sim| build(sim));
                // Adopt whichever journal is shorter: the candidate itself (it
                // reproduces this run with the seeded fallback past its end) or
                // the run's recorded stream (which includes fallback draws).
                let next_journal = if report.decisions.len() < candidate.len() {
                    report.decisions.clone()
                } else {
                    candidate
                };
                if report.failure == Some(target) && next_journal.len() < best.len() {
                    best = next_journal.clone();
                    best_report = report;
                    best_report.decisions = next_journal;
                    progress = true;
                } else {
                    index += chunk;
                }
            }
            if !progress {
                chunk /= 2;
            }
        }
        best_report
    }
}
