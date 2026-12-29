//! TigerBeetle-style deterministic simulator for the runtime.
//!
//! The simulator runs the **production** shard event loop
//! (`CpuCore::run_one_turn`: task arena, ready/owner queues, waker delivery,
//! `IoFuture`/`ReadinessArm` slot protocol, timer wheel, `ResourceLedger`)
//! against a simulated kernel ([`SimIoProvider`] + [`SimDriver`]) on a virtual
//! timeline. The simulated kernel models a persistent in-memory filesystem, a
//! TCP/UDP network world, pipes, synthetic streams, timers and both
//! cancellation protocols; no real kernel I/O, sockets, filesystem writes,
//! threads or wall-clock reads happen in a run (an `OwnedFd`-returning
//! completion carries an OS `/dev/null` placeholder descriptor purely as a
//! token because the production API hands back `OwnedFd`; the simulated disk
//! and network never touch the host). With [`SimConfig::with_cores`] several
//! production shards share one simulated world on the simulator thread, with
//! per-shard task arenas, timers, provider drains and bounded owner mailboxes,
//! and a deterministic scheduler (seeded interleaving at shard-turn
//! boundaries):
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
//! | production TCP listener/stream APIs run on the simulated network | listener/connection endpoints over synthetic descriptors; `AsyncTcpListener`/`AsyncTcpStream` skip their host fast paths under simulation | none | `production_tcp_echo_round_trips_on_simulated_network`, `simulated_tcp_half_close_and_peer_eof` |
//! | UDP datagrams preserve boundaries and sender addresses | per-socket datagram queues with deterministic ephemeral ports; `AsyncUdpSocket` sends to bound receivers only | none | `production_udp_round_trips_on_simulated_network` |
//! | packet faults are legal, deterministic and replayable | latency/loss/dup/jitter via the decision journal; TCP data stays ordered, UDP may reorder; partitions hold TCP and drop UDP | virtual time | `simulated_network_faults_drop_duplicate_and_delay_packets`, `simulated_network_partition_holds_tcp_and_loses_udp` |
//! | network runs replay deterministically | every network fault draw is journaled; canonical fd ids keep the digest host-independent | none | `simulated_network_run_is_seed_deterministic_and_replayable` |
//! | socket bind/connect errors follow socket semantics | `EADDRINUSE` without shared `reuse_port`, `ECONNREFUSED` without a listener or with a full backlog, `ENETUNREACH` under partition, `EISCONN` on re-connect | none | `simulated_tcp_reports_refused_partition_and_bind_conflicts`, `simulated_tcp_bind_async_and_reuse_port_async_serve` |
//! | vectored and zero-copy ops move exact payloads | `ReadVectored`/`SendZc`/`SendMsgZc`/`UdpSendVectored`/`UdpRecvVectored` share the stream/datagram transfer paths | none | `simulated_network_vectored_and_zerocopy_ops_round_trip` |
//! | multi-shard runs share one kernel world | one `SimKernel` behind per-shard providers; filesystem, network endpoints and virtual clock are common, while tasks/timers/mailboxes and op completion drains are per-shard (`OpEntry.owner_core`) | none: shards interleave at turn boundaries on one thread | `simulated_multi_core_tcp_echo_crosses_shards`, `simulated_multi_core_filesystem_is_shared` |
//! | cross-core messages reach their owner shard | `spawn_recipe_on` posts production `CoreMessage::StartTask`; `core_handle(core).post(CoreMessage::OwnerRelease)` runs the release recipe on that shard's message turn | bounded mailbox; never blocks | `simulated_multi_core_mailbox_recipe_and_owner_release` |
//! | shard-affine timer/readiness cleanup routes to the owner shard | shard identity compares `current_core_id` in addition to thread id; a same-thread foreign-shard drop posts `CancelTimer`/`CancelIoToken` to the owner mailbox | bounded post; owner retires on its next message turn | `simulated_multi_core_timer_cancel_routes_to_owner_shard`, `simulated_multi_core_readiness_arm_foreign_drop_retires` |
//! | multi-shard scheduling is deterministic and replayable | runnable shards are selected from the journaled decision stream; idle time advances once per scheduler step; `cores == 1` keeps the original single-shard contract | bounded by `max_steps` | `simulated_multi_core_run_is_seed_deterministic_and_replayable` |
//! | multi-shard liveness/residue oracles cover every shard | `Stuck` when no shard has runnable work or a timed wake source; `Residue` only when every shard's task arena is empty but a snapshot is non-zero | none | `simulated_multi_core_stuck_and_residue_are_reported` |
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
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::os::unix::io::RawFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub use kernel::{IoProtocol, SimCounters, SimFaults, SimNetworkFaults};
use kernel::{SimDriver, SimIoProvider};

use crate::clock::VirtualClockGuard;
use crate::multicore::{CoreHandle, CoreMessage, CoreTerminationSnapshot, CpuCore};
use crate::system;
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

struct ActiveSimGuard {
    previous: Option<Rc<SimShared>>,
    _socket_system: system::net::SocketSystemGuard,
    _task_panic_hook: system::task_panic::TaskPanicHookGuard,
}

impl ActiveSimGuard {
    fn enter(shared: Rc<SimShared>) -> Self {
        let previous = ACTIVE_SIM.with(|slot| slot.borrow_mut().replace(shared.clone()));
        let socket_system: Rc<dyn system::net::SocketSystem> = Rc::new(SimSocketSystem {
            shared: shared.clone(),
        });
        let socket_guard = system::net::install(socket_system);
        let panic_shared = shared.clone();
        let panic_guard = system::task_panic::install(Rc::new(move || {
            panic_shared.task_panic.set(true);
        }));
        Self {
            previous,
            _socket_system: socket_guard,
            _task_panic_hook: panic_guard,
        }
    }
}

impl Drop for ActiveSimGuard {
    fn drop(&mut self) {
        ACTIVE_SIM.with(|slot| *slot.borrow_mut() = self.previous.take());
    }
}

/// Socket-system implementation over the shared simulated kernel: production
/// `src/net.rs` reaches this through `crate::system::net::SocketSystem` without
/// depending on `crate::sim`.
struct SimSocketSystem {
    shared: Rc<SimShared>,
}

impl SimSocketSystem {
    fn with_kernel<R>(
        &self,
        f: impl FnOnce(&mut kernel::SimKernel) -> Result<R, crate::io::IoError>,
    ) -> std::io::Result<R> {
        let mut kernel = self.shared.kernel.borrow_mut();
        f(&mut kernel).map_err(std::io::Error::from)
    }
}

impl system::net::SocketSystem for SimSocketSystem {
    fn bind_listener(
        &self,
        addr: SocketAddr,
        backlog: i32,
        reuse_port: bool,
    ) -> std::io::Result<OwnedFd> {
        self.with_kernel(|kernel| {
            kernel
                .net_bind_listener(addr, backlog, reuse_port)
                .map(|(fd, _)| fd)
        })
    }

    fn bind_udp(&self, addr: SocketAddr, reuse_port: bool) -> std::io::Result<OwnedFd> {
        self.with_kernel(|kernel| kernel.net_bind_udp(addr, reuse_port).map(|(fd, _)| fd))
    }

    fn connect_socket(&self) -> std::io::Result<OwnedFd> {
        self.with_kernel(|kernel| kernel.net_connect_socket())
    }

    fn local_addr(&self, fd: RawFd) -> std::io::Result<SocketAddr> {
        self.with_kernel(|kernel| kernel.net_local_addr(fd))
    }

    fn release_fd(&self, fd: RawFd) {
        let mut kernel = self.shared.kernel.borrow_mut();
        kernel.net_release_fd(fd);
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
    /// Number of simulated shards (production `CpuCore` event loops) sharing
    /// the simulated world. `1` (the default) keeps the original single-shard
    /// virtual-time contract; values above `1` run the deterministic
    /// multi-shard scheduler (shared filesystem/network, per-shard task arenas,
    /// timers and owner mailboxes, seeded shard selection).
    pub cores: usize,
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

    /// Sets the number of simulated shards (`1` minimum).
    pub fn with_cores(mut self, cores: usize) -> Self {
        self.cores = cores.max(1);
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
            cores: 1,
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

/// Durable disk contents observed from a simulated run: every file that was
/// `fsync`/`fdatasync`ed at least once, with the bytes that were stable at its
/// last sync. This is the state a power loss leaves behind — writes after the
/// last sync stay in the simulated page cache and are not part of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SimDiskImage {
    files: std::collections::BTreeMap<String, Vec<u8>>,
}

impl SimDiskImage {
    /// Durable bytes of one path, if that file was synced.
    pub fn get(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(Vec::as_slice)
    }

    /// Every durable path, in path order.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Whether nothing was ever synced.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Bounded number of settle turns granted after the last task finished while
/// the kernel still has a pending operation with a scheduled completion
/// (for example a cancelled op's terminal completion). Without this window the
/// residue oracle fires on the turn the last task ends, before the kernel has
/// had a chance to retire what was cancelled on the way out.
const RESIDUE_SETTLE_STEPS: u64 = 64;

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
    /// Final quiescence snapshot of the simulated shard (shard 0 for a
    /// multi-shard run; see [`SimReport::core_snapshots`] for all shards).
    pub snapshot: CoreTerminationSnapshot,
    /// Final quiescence snapshot of every simulated shard, ordered by shard
    /// id. A single-shard run carries one entry (equal to `snapshot`).
    pub core_snapshots: Vec<CoreTerminationSnapshot>,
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
            Some(SimFailure::Stuck) => {
                if self.core_snapshots.len() <= 1 {
                    format!(
                        "stuck: tasks={} ready={} owner_ready={} timers={} pending_ops={} inbox={}",
                        self.snapshot.task_arena_len,
                        self.snapshot.ready_queue_len,
                        self.snapshot.owner_ready_len,
                        self.snapshot.timer_count,
                        self.snapshot.pending_operations,
                        self.snapshot.message_inbox_len,
                    )
                } else {
                    let tasks: usize = self
                        .core_snapshots
                        .iter()
                        .map(|snap| snap.task_arena_len)
                        .sum();
                    let ready: usize = self
                        .core_snapshots
                        .iter()
                        .map(|snap| snap.ready_queue_len + snap.owner_ready_len)
                        .sum();
                    let timers: usize = self
                        .core_snapshots
                        .iter()
                        .map(|snap| snap.timer_count)
                        .sum();
                    let inbox: usize = self
                        .core_snapshots
                        .iter()
                        .map(|snap| snap.message_inbox_len)
                        .sum();
                    format!(
                        "stuck: shards={} tasks={} ready={} timers={} pending_ops={} inbox={}",
                        self.core_snapshots.len(),
                        tasks,
                        ready,
                        timers,
                        self.snapshot.pending_operations,
                        inbox,
                    )
                }
            }
            Some(SimFailure::Residue) => {
                if self.core_snapshots.len() <= 1 {
                    format!("residue after all tasks finished: {:?}", self.snapshot)
                } else {
                    format!(
                        "residue after all tasks finished: {:?}",
                        self.core_snapshots
                    )
                }
            }
            Some(SimFailure::BudgetExhausted) => {
                if self.core_snapshots.len() <= 1 {
                    format!(
                        "budget exhausted after {} steps (tasks={} pending_ops={} timers={})",
                        self.steps,
                        self.snapshot.task_arena_len,
                        self.snapshot.pending_operations,
                        self.snapshot.timer_count,
                    )
                } else {
                    let tasks: usize = self
                        .core_snapshots
                        .iter()
                        .map(|snap| snap.task_arena_len)
                        .sum();
                    let timers: usize = self
                        .core_snapshots
                        .iter()
                        .map(|snap| snap.timer_count)
                        .sum();
                    format!(
                        "budget exhausted after {} steps (shards={} tasks={} pending_ops={} timers={})",
                        self.steps,
                        self.core_snapshots.len(),
                        tasks,
                        self.snapshot.pending_operations,
                        timers,
                    )
                }
            }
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

    /// Cuts or heals the simulated network partition.
    ///
    /// While partitioned, TCP data accepted by a write is held and delivered
    /// in order once healed; UDP datagrams are dropped; new connects fail
    /// with `ENETUNREACH`.
    pub fn set_partitioned(&self, partitioned: bool) {
        self.shared.kernel.borrow_mut().set_partitioned(partitioned);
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
/// clock. All shards of a [`Simulator`] run on the simulator's single thread,
/// one turn at a time, sharing the simulated world (filesystem, network,
/// virtual clock, decision journal). `!Send` by construction.
struct SimCore {
    core: CpuCore,
    driver: SimDriver,
    /// Bounded owner-mailbox handle for this shard (cross-core posts and
    /// owner-affine releases/cancels).
    handle: CoreHandle,
    next_task_sequence: u32,
}

/// Simulated runtime world: one or more production `CpuCore` shards driven
/// deterministically on this thread against the shared simulated kernel.
pub struct Simulator {
    config: SimConfig,
    shared: Rc<SimShared>,
    cores: Vec<SimCore>,
    /// Keeps this simulator's world active on its thread for the whole
    /// lifetime (not only while [`Simulator::run`] turns execute) so scenario
    /// setup may call the synchronous production constructors.
    _active: ActiveSimGuard,
}

impl Simulator {
    /// Creates a recording simulator from `config`.
    pub fn new(config: SimConfig) -> Self {
        let decisions = rng::DecisionSource::recording(config.seed);
        Self::with_decisions(config, decisions)
    }

    /// Creates a simulator whose simulated disk starts from a durable image —
    /// the machine after a power-off and restart: only what was `fsync`ed
    /// before the crash exists, everything else is gone.
    pub fn with_disk(config: SimConfig, image: SimDiskImage) -> Self {
        let sim = Self::new(config);
        sim.shared
            .kernel
            .borrow_mut()
            .install_durable_image(&image.files);
        sim
    }

    /// Durable (fsynced) contents of the simulated disk right now, i.e. what a
    /// power loss at this instant would leave behind.
    pub fn disk_image(&self) -> SimDiskImage {
        SimDiskImage {
            files: self.shared.kernel.borrow().durable_image(),
        }
    }

    /// Cuts power without an orderly shutdown: every file rolls back to its
    /// last `fsync`ed bytes and the page cache is dropped.
    pub fn power_loss(&mut self) {
        self.shared.kernel.borrow_mut().power_cycle();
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
        let active = ActiveSimGuard::enter(shared.clone());
        let core_count = config.cores.max(1);
        let mut cores = Vec::with_capacity(core_count);
        for core_id in 0..core_count {
            let provider = SimIoProvider::new(shared.clone(), core_id);
            let driver = SimDriver::new(shared.clone(), core_id, core_count == 1);
            // Install the virtual clock around core construction so each
            // production timer wheel anchors its `start_time` to the
            // simulator's origin.
            let (core, handle) = {
                let _clock = VirtualClockGuard::enter(origin);
                CpuCore::new_for_sim_cluster(core_id, Box::new(provider), config.park_timeout)
            };
            cores.push(SimCore {
                core,
                driver,
                handle,
                next_task_sequence: 0,
            });
        }
        Self {
            config,
            shared,
            cores,
            _active: active,
        }
    }

    /// Runs the scenario to quiescence or a named failure.
    pub fn run(&mut self) -> SimReport {
        let _active = ActiveSimGuard::enter(self.shared.clone());
        if self.cores.len() == 1 {
            self.run_single()
        } else {
            self.run_multi()
        }
    }

    fn snapshots(&self) -> Vec<CoreTerminationSnapshot> {
        self.cores
            .iter()
            .map(|sim_core| sim_core.core.sim_termination_snapshot())
            .collect()
    }

    /// Single-shard loop: the original virtual-time/park contract (each turn
    /// calls the production loop and its driver owns time advancement).
    fn run_single(&mut self) -> SimReport {
        let mut steps = 0u64;
        let mut settle_steps = 0u64;
        loop {
            if self.shared.task_panic.get() {
                let snapshot = self.cores[0].core.sim_termination_snapshot();
                return self.finish(steps, Some(SimFailure::TaskPanic), vec![snapshot]);
            }
            if let Some(tag) = *self.shared.failure.borrow() {
                let snapshot = self.cores[0].core.sim_termination_snapshot();
                return self.finish(steps, Some(SimFailure::Oracle(tag)), vec![snapshot]);
            }
            if let Err(tag) = self.shared.kernel.borrow().check_invariants() {
                let snapshot = self.cores[0].core.sim_termination_snapshot();
                return self.finish(steps, Some(SimFailure::Invariant(tag)), vec![snapshot]);
            }
            let snapshot = self.cores[0].core.sim_termination_snapshot();
            if snapshot.task_arena_len == 0 {
                if snapshot.is_zero() {
                    return self.finish(steps, None, vec![snapshot]);
                }
                // Tasks are gone but resources remain. An operation that was
                // cancelled on the way out still owes its terminal completion
                // (the kernel retires it on a later drain), so give the world
                // a bounded number of settle turns before calling it residue.
                let kernel_can_settle = {
                    let kernel = self.shared.kernel.borrow();
                    snapshot.pending_operations > 0 && kernel.has_timed_events()
                };
                if kernel_can_settle && settle_steps < RESIDUE_SETTLE_STEPS {
                    settle_steps += 1;
                } else {
                    return self.finish(steps, Some(SimFailure::Residue), vec![snapshot]);
                }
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
                return self.finish(steps, Some(SimFailure::Stuck), vec![snapshot]);
            }
            if steps >= self.config.max_steps {
                return self.finish(steps, Some(SimFailure::BudgetExhausted), vec![snapshot]);
            }
            let now = self.shared.kernel.borrow().now_instant();
            let timer_hint = self.cores[0]
                .core
                .sim_next_timer_deadline()
                .map(|deadline| {
                    deadline
                        .saturating_duration_since(now)
                        .as_micros()
                        .min(u128::from(u64::MAX)) as u64
                })
                .map(|delta| self.shared.kernel.borrow().now_us().saturating_add(delta));
            self.shared
                .kernel
                .borrow_mut()
                .set_timer_deadline_hint(timer_hint);
            let _clock = VirtualClockGuard::enter(now);
            let sim_core = &mut self.cores[0];
            let _handle = crate::multicore::sim_enter_core_handle(sim_core.handle.clone());
            let _ = sim_core.core.run_one_turn(&mut sim_core.driver);
            steps += 1;
        }
    }

    /// Multi-shard loop: deterministic scheduler over all simulated shards.
    ///
    /// The kernel world (filesystem, network, virtual clock, decision journal)
    /// is shared; each shard keeps its own production task arena, timer wheel,
    /// owner mailbox and provider drain. A shard is runnable when it has ready
    /// or queued work, a due completion for its owner id, or a due timer. When
    /// several shards are runnable the next one is chosen from the journaled
    /// decision stream (so seeds explore shard interleavings and replay is
    /// exact); when none is runnable the scheduler advances virtual time once
    /// (by the park timeout or to the next kernel event) and retries.
    fn run_multi(&mut self) -> SimReport {
        let mut steps = 0u64;
        let mut settle_steps = 0u64;
        loop {
            if self.shared.task_panic.get() {
                return self.finish(steps, Some(SimFailure::TaskPanic), self.snapshots());
            }
            if let Some(tag) = *self.shared.failure.borrow() {
                return self.finish(steps, Some(SimFailure::Oracle(tag)), self.snapshots());
            }
            self.shared.kernel.borrow_mut().process_due();
            // The timer hint is per-park; clear it so the stuck oracle only
            // sees a timer that a shard's wheel actually holds.
            self.shared
                .kernel
                .borrow_mut()
                .set_timer_deadline_hint(None);
            if let Err(tag) = self.shared.kernel.borrow().check_invariants() {
                return self.finish(steps, Some(SimFailure::Invariant(tag)), self.snapshots());
            }
            let snapshots = self.snapshots();
            let now = self.shared.kernel.borrow().now_instant();
            let mut runnable: Vec<usize> = Vec::new();
            for (core_id, snap) in snapshots.iter().enumerate() {
                let core_ready = snap.ready_queue_len > 0
                    || snap.owner_ready_len > 0
                    || snap.owner_completion_len > 0
                    || snap.message_inbox_len > 0
                    || self.shared.kernel.borrow().ready_count_for(core_id) > 0;
                let timer_due = self.cores[core_id]
                    .core
                    .sim_next_timer_deadline()
                    .is_some_and(|deadline| deadline <= now);
                if core_ready || timer_due {
                    runnable.push(core_id);
                }
            }
            if runnable.is_empty() {
                let all_tasks_done = snapshots.iter().all(|snap| snap.task_arena_len == 0);
                if all_tasks_done {
                    if snapshots.iter().all(|snap| snap.is_zero()) {
                        return self.finish(steps, None, snapshots);
                    }
                    // Same settle window as the single-shard loop: a cancelled
                    // op's terminal completion may still be scheduled.
                    let pending_ops: usize =
                        snapshots.iter().map(|snap| snap.pending_operations).sum();
                    if pending_ops > 0
                        && self.shared.kernel.borrow().has_timed_events()
                        && settle_steps < RESIDUE_SETTLE_STEPS
                    {
                        settle_steps += 1;
                        let park_timeout = self.config.park_timeout;
                        let _ = self.shared.kernel.borrow_mut().park(park_timeout);
                        steps += 1;
                        continue;
                    }
                    return self.finish(steps, Some(SimFailure::Residue), snapshots);
                }
                let stuck = snapshots.iter().all(|snap| snap.timer_count == 0)
                    && !self.shared.kernel.borrow().has_timed_events();
                if stuck {
                    return self.finish(steps, Some(SimFailure::Stuck), snapshots);
                }
                if steps >= self.config.max_steps {
                    return self.finish(steps, Some(SimFailure::BudgetExhausted), snapshots);
                }
                let park_timeout = self.config.park_timeout;
                // Idle world: jump to the earliest wheel deadline across the
                // shards instead of spinning one park timeout per step.
                let timer_hint = self
                    .cores
                    .iter()
                    .filter_map(|sim_core| sim_core.core.sim_next_timer_deadline())
                    .min()
                    .map(|deadline| {
                        let delta = deadline.saturating_duration_since(now).as_micros();
                        self.shared
                            .kernel
                            .borrow()
                            .now_us()
                            .saturating_add(delta.min(u128::from(u64::MAX)) as u64)
                    });
                {
                    let mut kernel = self.shared.kernel.borrow_mut();
                    kernel.set_timer_deadline_hint(timer_hint);
                    let _ = kernel.park(park_timeout);
                }
                let now = self.shared.kernel.borrow().now_instant();
                crate::clock::VirtualClockGuard::set_virtual_now(now);
                steps += 1;
                continue;
            }
            if steps >= self.config.max_steps {
                return self.finish(steps, Some(SimFailure::BudgetExhausted), snapshots);
            }
            let chosen = if runnable.len() == 1 {
                runnable[0]
            } else {
                let mut kernel = self.shared.kernel.borrow_mut();
                let index = kernel.random_below(runnable.len() as u64) as usize;
                runnable[index]
            };
            let now = self.shared.kernel.borrow().now_instant();
            let _clock = VirtualClockGuard::enter(now);
            let sim_core = &mut self.cores[chosen];
            let _handle = crate::multicore::sim_enter_core_handle(sim_core.handle.clone());
            let _ = sim_core.core.run_one_turn(&mut sim_core.driver);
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

    /// Spawns a shard-local task (`!Send` allowed) on simulated shard 0.
    ///
    /// The task is inserted directly into the production task arena and ready
    /// queue; it is polled by `CpuCore::run_one_turn` on later turns. Task ids
    /// are minted sequentially against the arena's 65,536-slot capacity.
    pub fn spawn<F>(&mut self, future: F)
    where
        F: Future<Output = ()> + 'static,
    {
        self.spawn_on(0, future);
    }

    /// Spawns a shard-local task (`!Send` allowed) on simulated shard
    /// `core_id`.
    pub fn spawn_on<F>(&mut self, core_id: usize, future: F)
    where
        F: Future<Output = ()> + 'static,
    {
        let core_count = self.cores.len();
        let sim_core = self.cores.get_mut(core_id).unwrap_or_else(|| {
            panic!("sim core {core_id} out of range (simulated cores={core_count})")
        });
        let task_id = TaskId::new_for_runtime(1, core_id, sim_core.next_task_sequence);
        sim_core.next_task_sequence = sim_core.next_task_sequence.wrapping_add(1);
        sim_core.core.sim_spawn_local(task_id, Box::pin(future));
    }

    /// Spawns a task onto simulated shard `core_id` through the shard's
    /// production bounded owner mailbox (`CoreMessage::StartTask` construction
    /// recipe delivered on the shard's next message turn).
    ///
    /// Returns `false` when the mailbox rejected the message (full or
    /// disconnected). The factory crosses threads in production, so it must be
    /// `Send`; the future it builds is polled only on the target shard.
    pub fn spawn_recipe_on<F, Fut>(&mut self, core_id: usize, factory: F) -> bool
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let core_count = self.cores.len();
        let sim_core = self.cores.get_mut(core_id).unwrap_or_else(|| {
            panic!("sim core {core_id} out of range (simulated cores={core_count})")
        });
        let task_id = TaskId::new_for_runtime(1, core_id, sim_core.next_task_sequence);
        sim_core.next_task_sequence = sim_core.next_task_sequence.wrapping_add(1);
        let handle = sim_core.handle.clone();
        handle.post(CoreMessage::StartTask {
            id: task_id,
            factory: Box::new(move || Box::pin(factory())),
        })
    }

    /// Ownership-preserving handle to simulated shard `core_id`'s bounded
    /// owner mailbox, for setup or tasks that post `CoreMessage`s (task
    /// recipes, owner releases, timer/IO cancellations, shutdown).
    pub fn core_handle(&self, core_id: usize) -> CoreHandle {
        let core_count = self.cores.len();
        self.cores
            .get(core_id)
            .unwrap_or_else(|| {
                panic!("sim core {core_id} out of range (simulated cores={core_count})")
            })
            .handle
            .clone()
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
        snapshots: Vec<CoreTerminationSnapshot>,
    ) -> SimReport {
        let kernel = self.shared.kernel.borrow();
        let snapshot = snapshots.first().copied().unwrap_or_default();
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
            core_snapshots: snapshots,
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
