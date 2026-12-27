# Deterministic simulator

`rust_miniss::sim` is a TigerBeetle/VOPR-inspired deterministic simulator for
the single-shard runtime. It runs the **production** event loop
(`CpuCore::run_one_turn` — task arena, ready/owner queues, wakers, `IoFuture`
and `ReadinessArm` slot protocols, the timer wheel, `ResourceLedger`) against a
simulated kernel on a virtual timeline. No real kernel I/O, sockets, filesystem
writes, threads or wall-clock reads happen in a run (a `/dev/null` placeholder
descriptor is used only as an `OwnedFd` token for completions that must return
one), so the same input always produces the same trace.

The design borrows four ideas from TigerBeetle's VOPR, not its code:

1. **Simulation, not mocking**: the production loop and futures run unmodified;
   only the kernel boundary (`IoProvider`/`EventLoopDriver`) and the clock are
   simulated.
2. **One seeded decision stream** drives every nondeterministic choice (latency,
   faults, shuffles, workload draws). Same seed + same scenario = same run.
3. **Fault injection** models legal kernel behaviours (rejections, errors, short
   transfers, reordering, latency) so the runtime is exercised where unit tests
   cannot reach.
4. **Oracles and replay**: liveness (no stuck task), quiescence (no leaked
   resource), accounting invariants and workload oracles run on every boundary.
   A failure is a journal that can be replayed and shrunk.

Scope note: this is a runtime simulator, not a database state-machine
simulator. The QUIC protocol layer keeps its own deterministic world in
`tests/common/quic_sim`; the two are complementary (the simulator models the
kernel below the runtime, the QUIC harness models IP/UDP below quinn-proto).

## Files

| file | role |
|---|---|
| `src/clock.rs` | Timer-path clock seam: `clock::now()` is `Instant::now()` in production and the current virtual instant while a `VirtualClockGuard` is installed. Used by `SleepFuture`, `Interval` and `TimerWheel`. |
| `src/sim/rng.rs` | Self-contained xoshiro256** PRNG seeded by splitmix64 plus `DecisionSource` (record / replay / shrink journal). No dependency on `rand`'s stream stability. |
| `src/sim/kernel.rs` | Simulated kernel: pipes, synthetic fd table (pipes, files, placeholder descriptors), op machine, file/path op dispatch, both backend protocols, fault injection, trace digest, `SimIoProvider`, `SimDriver`, counters, invariants. |
| `src/sim/fs.rs` | Simulated persistent filesystem ("disk"): inode tree, directories/symlinks/hard links, file data, metadata, xattrs, namespace ops, path resolution and `RESOLVE_*` handling. |
| `src/sim/mod.rs` | Public API: `Simulator`, `SimContext`, `SimConfig`, `SimFaults`, `IoProtocol`, `SimFailure`, `SimReport`, `SimCounters`; run loop, oracles, replay, shrink; semantics mapping table. |
| `src/multicore.rs` | Simulator-only `pub(crate)` seams: `CpuCore::new_for_sim`, `sim_spawn_local`, `sim_termination_snapshot`; the task-panic isolation arms call `sim::note_task_panic()` (a no-op outside a simulated run). Production startup, spawn and snapshot paths are unchanged. |
| `tests/deterministic_sim.rs` | Tier-2 integration pins (see below). |

## Determinism contract

* **Virtual time.** The kernel owns a microsecond clock anchored at simulator
  construction. Before each turn the simulator installs the current virtual
  instant through `clock::VirtualClockGuard`, so production timer deadlines and
  the timer wheel's idle fast-forward read the same timeline that
  `SimDriver::now()` returns. Time advances only inside `SimKernel::park` (to
  the next timed event or by the park timeout, default 1 ms = the timer wheel's
  resolution). Wall-clock reads that feed metrics (`Instant::now()` around a
  park/flush) do not affect behaviour and stay real.
* **Decision journal.** Every draw goes through `DecisionSource`: op latency
  ranges, fault probabilities, short-transfer sizes, completion shuffles, and
  workload draws via `SimContext::random_*` / `next_decision`. Recording mode
  appends each `u64`; replay mode serves the saved journal before falling back
  to the seeded stream. There is no other randomness source.
* **Stable iteration.** Kernel state lives in `BTreeMap`/`Vec`; op dispatch is
  ordered by submission sequence; nothing depends on hash iteration order.
* **Trace digest.** Every kernel event (pipe opened, submit/reject/complete/
  cancel/close/park) is folded into a 64-bit FNV-style digest in order.
  `SimReport::trace_digest` is a pure function of the seed, scenario and
  simulator code, and `same_seed_replays_identically_and_the_digest_is_pinned`
  pins a golden value (`0x49526f7afecf06cd` for seed 7 + the randomised pipe
  workload). Changing simulator behaviour requires a deliberate golden update.
* **No kernel I/O in the loop.** No threads, sockets, filesystem I/O, sleeps,
  or wall-clock comparisons. Synthetic pipes use integer fds the kernel owns;
  completed `Op::OpenAt`/`OpenAt2`/`Pipe`/`FixedFdInstall` results carry an OS
  `/dev/null` placeholder descriptor purely as a token because the production
  API returns `OwnedFd` — the simulated disk never touches the host. Trace
  events use a canonical fd id assigned in creation order, so the digest never
  depends on the host process's fd numbering. A `Simulator` is single-threaded
  and `!Send` by construction.

## Kernel model

### Operations

| `Op` | model | completion |
|---|---|---|
| `Nop` | always satisfiable | `Ok(CompletionKind::Nop)` |
| `Close { fd }` | marks the fd closed and propagates EOF/`EPIPE` to waiters (double close → `EBADF`) | `Ok(CompletionKind::Close)` |
| `KernelTimeout { duration }` | exact virtual deadline; cancel before expiry retires per protocol | `Err(ETIME)` |
| `ReadRent { fd, buffer }` | bounded pipe read up to `buffer.read_window()`; waits for data or writer EOF | `Ok(CompletionKind::ReadRent { buffer })` (empty = EOF) |
| `WriteRent { fd, data }` | bounded pipe write up to free capacity; waits for space; `EPIPE` when the reader closed | `Ok(CompletionKind::WriteRent { bytes_written, data })` (buffer returned unmodified) |
| `WriteStatic { fd, data }` | same as `WriteRent` without a returned buffer | `Ok(CompletionKind::Write { bytes_written })` |
| `PollAdd { fd, events, .. }` | one-shot readiness: reader → `POLLIN` on data/writer closed; writer → `POLLOUT` on space/reader closed | `Ok(CompletionKind::PollAdd { events })` |
| `OpenAt` / `OpenAt2` | simulated filesystem open (create/truncate/append/directory access modes, `RESOLVE_*` subset) | `Ok(CompletionKind::OpenAt/OpenAt2 { fd })` |
| `ReadFile { fd, offset, buffer }` | positioned read from a file inode, or waiting pipe read when the fd is a pipe | `Ok(CompletionKind::ReadFile { bytes_read, data })` (0 = EOF) |
| `WriteFile { fd, offset, data }` | positioned write to a file inode (append aware), or waiting pipe write | `Ok(CompletionKind::WriteFile { bytes_written, data })` |
| `WriteVectored { fd, offset, shards }` | writes the shard prefix at `offset` | `Ok(CompletionKind::WriteVectored { bytes_written, shards })` |
| `Read { fd, offset, len }` | legacy positioned read returning an owned buffer | `Ok(CompletionKind::Read { bytes_read, data })` |
| `Fsync` / `Fdatasync` | validate file descriptor; data is already durable in memory | `Ok(CompletionKind::Fsync/Fdatasync)` |
| `Fallocate` | mode 0 grows/zero-fills; `PUNCH_HOLE\|KEEP_SIZE` zeroes the range and keeps size; `len == 0` → `EINVAL`; unknown mode → `EOPNOTSUPP` | `Ok(CompletionKind::Fallocate)` |
| `Ftruncate` | cut or zero-extend the inode | `Ok(CompletionKind::Ftruncate)` |
| `Statx` | `FileMetadata` from the inode (mode, size, inode, nlink, blocks, virtual timestamps; `mask` reports basic stats + btime) | `Ok(CompletionKind::Statx(meta))` |
| `Fadvise` | validates `POSIX_FADV_*` advice (`EINVAL` otherwise) | `Ok(CompletionKind::Fadvise)` |
| `SyncFileRange` | validates flag bits | `Ok(CompletionKind::SyncFileRange)` |
| `Madvise` | validates the documented `MADV_*` advice set (`EINVAL` otherwise); memory is not touched | `Ok(CompletionKind::Madvise)` |
| `UnlinkAt` / `MkdirAt` / `RenameAt` / `LinkAt` / `SymlinkAt` | namespace tree operations with POSIX-style errno mapping (`ENOENT`/`EEXIST`/`EISDIR`/`ENOTDIR`/`ENOTEMPTY`/`EPERM`) | corresponding completion |
| `Pipe` | creates a bounded simulated pipe (64 KiB) and two placeholder fds | `Ok(CompletionKind::Pipe { read, write })` |
| `Close` | closes a pipe/file/synthetic descriptor and wakes waiters with EOF/`EPIPE` | `Ok(CompletionKind::Close)` |
| `SetXattr`/`GetXattr`/`RemoveXattr`/`ListXattr` (+ path `*At` forms) | inode extended attributes; Linux-style flags `1` create / `2` replace; `buf_len == 0` returns a zero-filled size probe, small buffer → `ERANGE`, absent → `ENODATA` | corresponding completion |
| `FixedFdInstall` | duplicates the open file description behind a fresh placeholder fd | `Ok(CompletionKind::FixedFdInstall { fd })` |

Any other `Op` (currently TCP `Accept`/`Connect`/`SocketBindListener`/`Shutdown`,
UDP ops, `Splice`/`Tee`, multishot ops, `SendZc`/`SendMsgZc`, `WaitId`,
futex ops, `ReadVectored`) is refused at submit with `EOPNOTSUPP` before a
token is allocated. `PollAdd` is modelled as one-shot even if `multishot` is
set.

### Backend protocols

| `IoProtocol` | `uses_completion_io()` | `cancel(token)` while waiting | completion after cancel | counter |
|---|---|---|---|---|
| `Completion` (io_uring-like) | `true` | accepted; publishes a terminal `ECANCELED` completion after a drawn latency | `Err(ECANCELED)` | `cancel_completions` |
| `Readiness` (epoll/kqueue-like) | `false` | accepted; retires synchronously, no completion | none | `readiness_retirements` |

In both protocols a cancel arriving after the terminal completion was already
queued returns `false`; production `CpuIoState::cancel_and_discard` then waits
for that terminal completion through its discarded-slot path. The simulator
drives the production `IoFuture`/`ReadinessArm` drop paths and checks the
production ledger equations for both protocols.

### Simulated filesystem (disk)

The persistent world is a POSIX-shaped in-memory tree (`src/sim/fs.rs`): inodes
for regular files, directories and symlinks addressed by normalized absolute
paths from the virtual working directory `/`. File bytes survive close and
reopen for the whole simulator run (the disk is the world's persistent state).
The production `AsyncFile` API (`open_at`, `open_at2`, `read_at`,
`read_rent_at`, `write_at`, `write_rent_at`, `write_vectored_at`, `set_len`,
`allocate`, `punch_hole`, `sync_all`, `sync_data`, `advise`,
`sync_file_range`, `metadata`, `xattr` methods, `install_fd`, `pipe`) and the
`fs::*_at` namespace free functions (`create_dir_at`, `remove_file_at`,
`remove_dir_at`, `rename_at`, `hard_link_at`, `sym_link_at`,
`set_xattr_at`/`get_xattr_at`) run unmodified against it.

Semantics and limits:

* **Persistence:** inode data, directories, links and xattrs persist across
  descriptor close/reopen; an unlinked inode stays readable through an already
  open descriptor (`nlink` becomes 0).
* **Access modes:** `O_RDONLY`/`O_WRONLY`/`O_RDWR` are enforced per descriptor
  (`EBADF` on a read from `O_WRONLY` or a write to `O_RDONLY`);
  `O_CREAT`/`O_EXCL`/`O_TRUNC`/`O_APPEND`/`O_DIRECTORY` follow their POSIX
  meanings. Opening a directory for writing is `EISDIR`.
* **Symlinks and resolution:** `open`/`stat`/xattr follow symlinks;
  `unlink`/`rename`/`link` final components do not; loop limit 40 → `ELOOP`.
  `OpenAt2` honours `RESOLVE_NO_SYMLINKS` (`ELOOP`) and `RESOLVE_BENEATH`
  (`EXDEV` for absolute paths or `..` escaping the anchor unless
  `RESOLVE_IN_ROOT`); the other `RESOLVE_*` bits are accepted as no-ops (no
  mounts, magic links or page cache exist).
* **Permissions/timestamps:** permission bits are stored in `st_mode` but not
  enforced (the simulated process is privileged); timestamps are the virtual
  clock in microseconds.
* **Hard links:** share one inode, so writes through one name are visible
  through the other; `nlink` counts names. Directories cannot be hard-linked
  (`EPERM`).
* **xattrs:** stored per inode; flags use the Linux values (`1` create, `2`
  replace); probes (`buf_len == 0`) return a zero-filled vector of the required
  size, a short buffer is `ERANGE`, a missing name is `ENODATA`.
* **Placeholder descriptors:** `OpenAt`/`OpenAt2`/`Pipe`/`FixedFdInstall`
  completions wrap a `/dev/null` OS descriptor as the `OwnedFd` token the
  production API requires. In-flight operations retain the production
  `DescriptorLease`, so the token cannot be recycled while an operation names
  it, and the production descriptor-lease ledger is exercised. `AsyncFile` drop
  closes the token; the kernel moves on when a later open reuses the fd number.
* **Sync constructors:** `AsyncFile::open`/`create` (and the sync `fs::*`
  helpers) still touch the host filesystem; use `AsyncFile::open_at`/`pipe` and
  the `fs::*_at` async free functions inside a simulation.
* **Unsupported ops:** `Splice`/`Tee` (and the pipe-splice workflow of
  `AsyncFile::pipe` on real backends) are not modelled; `OpenAt`/`ReadFile`/
  `WriteFile` on pipe fds do work (`AsyncFile::pipe` round-trips with
  `write_rent_at`/`read_rent_at`).

### Faults (`SimFaults`)

| knob | effect | counter |
|---|---|---|
| `latency_us` | inclusive per-op completion latency range (drawn when the result is scheduled); `KernelTimeout` fires at its exact deadline | — |
| `max_io_chunk` | cap on bytes per read/write completion (`0` = unlimited) for pipes and file data ops; forces partial I/O and backpressure | `short_transfers` |
| `reject_submit_pct` | submit returns `ENOMEM` before admission (no token, no ledger entry) | `rejected_submits` |
| `io_error_pct` | a satisfiable pipe or file read/write completes with `EIO` instead of moving bytes | `injected_io_errors` |
| `short_io_pct` | a transfer that could move more than one byte moves a drawn shorter prefix | `short_transfers` |
| `shuffle_ready` | completions due at the same instant are delivered in a drawn permutation | — |

Faults are only injected at legal points: an error is drawn when a transfer
executes, never as a lost completion or a duplicated CQE. A rejected submit
leaves no token and no ledger entry.

### Not modelled (yet)

Single shard only (no cross-core messages/retire mailbox or multi-shard
scheduler), no TCP/UDP network simulation (no `Accept`/`Connect`/
`SocketBindListener`/`Shutdown`/UDP ops, no `AsyncTcpListener`/`AsyncTcpStream`/
`AsyncUdpSocket` on simulated descriptors), no `Splice`/`Tee`, multishot ops,
fixed buffers or futex/waitid ops, no TLS/HTTP/gRPC/QUIC facades on top (those
need the runtime/network layers), no crash/restart, no task-poll-order
randomisation beyond completion ordering. Only the core timer path
(`SleepFuture`/`Interval`/`TimerWheel`) is virtualised; wall-clock reads in
metrics, gRPC/HTTP readiness helpers, signal timers and QUIC's `MinissSleep`
stay real (they run only inside those layers, which the simulator does not
model yet).

## Oracles

Checked at every turn boundary before the next turn runs:

| oracle | detection | failure |
|---|---|---|
| workload | `SimContext::fail(tag)` (first tag wins); failure is delivered as a value, not a panic — production `CpuCore` isolates task panics, and a `'static` tag is what shrink compares | `SimFailure::Oracle(tag)` |
| kernel invariant | `SimKernel::check_invariants`: `submitted == terminal_delivered + live_ops`, `terminal_delivered == ok + err + readiness_retirements`, pending-op and descriptor-lease ledger live/acquire/release match, pipe `written - read == buffered`, `buf.len() <= capacity`, simulated filesystem structural invariants (root/name/inode consistency) | `SimFailure::Invariant(tag)` |
| residue | no tasks remain (`task_arena_len == 0`) but the production `CoreTerminationSnapshot` is not zero (tasks/timers/ops/messages/resources) | `SimFailure::Residue` |
| stuck (liveness) | tasks remain, yet no ready/owner work, no timer, no inbox message and no timed kernel event (ready op or timeout) exists — a lost wakeup or deadlock instead of a hang | `SimFailure::Stuck` |
| budget | `max_steps` turns elapsed without reaching one of the above | `SimFailure::BudgetExhausted` |
| task panic | production `CpuCore` isolates task/recipe panics; its isolation arms call `sim::note_task_panic()`, which sets the active run's flag | `SimFailure::TaskPanic` |

The production quiescence snapshot also covers the `ResourceLedger` equation
(`resources.is_balanced_and_empty()`), so a leaked slot or unbalanced
acquire/release pair shows up as residue.

## Replay and shrinking

`SimReport::decisions` is the journal a run consumed. A report from `run`
carries the complete stream and `Simulator::replay_scenario(config,
&report.decisions, build)` reproduces the same trace digest, counters and
steps.

`Simulator::shrink(config, build, &report)` deletes chunks from the journal
(halving chunk sizes, bounded to 512 replay attempts) and keeps a deletion
whenever the same `SimFailure` value still reproduces. `build` must rebuild the
scenario from `&mut Simulator` alone. A shortened journal is allowed to draw
its tail from the seeded stream; the returned report's `decisions` is that
shortened journal, replaying it reproduces the same failure and digest, and the
result is idempotent under replay.

## Running

```bash
just sim                                  # cargo test --test deterministic_sim -- --test-threads=1
cargo test --test deterministic_sim       # same pins, default harness
cargo test --lib sim::rng                 # pure PRNG/journal unit tests (Tier 1)
```

The integration target is Tier 2 (`test-regular` runs it): it is deterministic
and takes ~1 s, but AGENTS.md's Tier-1 rule excludes protocol-sim style tests
from `just fast`. The only Tier-1 part is the pure RNG/journal unit test in
`src/sim/rng.rs`.

## Adding a workload

1. Build fresh state inside the `build(&mut Simulator)` closure (or a setup
   function) from `sim.context()`, `sim.open_pipe`, and `sim.spawn`. Nothing may
   rely on captured mutable state so `shrink` can rebuild the scenario.
2. Draw every random choice through `SimContext` (`random_below`,
   `random_range`, `next_decision`) so it is journaled and shrinkable.
3. Report oracle failures with `ctx.fail("tag")`. A task panic is reported as
   `SimFailure::TaskPanic` (production `CpuCore` isolates task panics, and the
   simulator observes them through the panic hook), not as a named oracle
   failure — so failed assertions inside a task lose the tag; call
   `ctx.fail(tag)` explicitly when the tag matters for shrink.
4. Close simulated fds you create (retry a submit rejection — `ENOMEM` is a
   legal injected fault) and let dropped futures retire before the task ends; a
   stray timer or pending op after all tasks finish is reported as residue.
5. Keep all waits bounded by the simulator's step budget / virtual time; never
   use wall-clock sleeps or threads in the scenario.

## Pinning tests (`tests/deterministic_sim.rs`)

| test | promise |
|---|---|
| `same_seed_replays_identically_and_the_digest_is_pinned` | same seed reproduces digest/journal/counters/steps; golden digest; different seed diverges |
| `decision_journal_replay_reproduces_the_run` | journal replay is exact; truncated journals fall back and stay reproducible |
| `faulty_pipe_workload_quiesces_with_exact_bytes_across_seeds` | 16 seeds × both protocols with all faults enabled quiesce, bytes are prefix-safe and exact when lossless; rejection/error/short faults all fire |
| `cancellation_retires_ops_on_both_protocols` | dropping a pending `IoFuture` retires cleanly under both cancel protocols |
| `dropping_an_unpolled_completed_future_still_retires_cleanly` | an unpolled completed future is reclaimed on drop |
| `readiness_arm_completes_when_peer_writes_and_drop_retires` | production `ReadinessArm` receives `POLLIN` and a dangling arm retires on drop |
| `timers_and_kernel_timeouts_respect_virtual_deadlines` | `sleep` and `Op::KernelTimeout` respect virtual deadlines; cancelling a timeout delivers no `ETIME` |
| `stuck_workload_is_reported_not_hung` | a stranded task returns `SimFailure::Stuck` in one turn instead of hanging |
| `residue_is_reported_when_a_task_leaves_a_timer` | a forgotten timer after task completion returns `SimFailure::Residue` |
| `shrink_reduces_a_failing_decision_journal` | shrink produces a shorter journal with the same failure, idempotent under replay |
| `injected_faults_appear_in_counters` | 100% submit-rejection and I/O-error faults produce their exact errors and counters |
| `production_async_file_roundtrips_on_simulated_disk` | production `AsyncFile::open_at` creates/writes/reads/metadata and the bytes persist across close/reopen |
| `simulated_file_extended_ops_round_trip` | allocate/punch-hole/set_len/vectored write/sync/advise/sync_file_range/metadata/xattr/install_fd behave over the simulated disk |
| `simulated_filesystem_namespace_ops_match_name_model` | mkdir/hard link/symlink/rename/unlink semantics, symlink following and `RESOLVE_NO_SYMLINKS`; error codes by errno |
| `simulated_async_file_pipe_round_trips` | `AsyncFile::pipe` round-trips a payload with short transfers through the simulated pipe |
| `simulated_filesystem_under_faults_preserves_bytes_and_balances_leases` | 6 seeds × both protocols under rejection/error/short faults: byte-exact data and balanced descriptor-lease accounting |
| `simulated_filesystem_run_is_seed_deterministic_and_replayable` | filesystem workload seed reproducibility, journal replay and seed divergence |
| `task_panic_is_reported_as_failure` | a panicking simulated task fails the run with `SimFailure::TaskPanic` |
