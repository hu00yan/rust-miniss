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
   only the kernel boundary (`IoProvider`/`EventLoopDriver`), the clock and the
   host-syscall fast paths of the socket wrappers are simulation-aware.
2. **One seeded decision stream** drives every nondeterministic choice (latency,
   faults, shuffles, workload draws). Same seed + same scenario = same run.
3. **Fault injection** models legal kernel and network behaviours (rejections,
   errors, short transfers, reordering, latency, packet loss/duplication,
   partitions) so the runtime is exercised where unit tests cannot reach.
4. **Oracles and replay**: liveness (no stuck task), quiescence (no leaked
   resource), accounting invariants and workload oracles run on every boundary.
   A failure is a journal that can be replayed and shrunk.

Scope note: this is a runtime simulator, not a database state-machine
simulator. The QUIC protocol layer keeps its own deterministic world in
`tests/common/quic_sim`; the two are complementary (the simulator models the
kernel and network below the runtime, the QUIC harness models IP/UDP below
quinn-proto).

## Files

| file | role |
|---|---|
| `src/clock.rs` | Timer-path clock seam: `clock::now()` is `Instant::now()` in production and the current virtual instant while a `VirtualClockGuard` is installed. Used by `SleepFuture`, `Interval` and `TimerWheel`. |
| `src/sim/rng.rs` | Self-contained xoshiro256** PRNG seeded by splitmix64 plus `DecisionSource` (record / replay / shrink journal). No dependency on `rand`'s stream stability. |
| `src/sim/kernel.rs` | Simulated kernel: pipes, synthetic fd table (pipes, files, network endpoints, placeholder descriptors), simulated TCP/UDP network (listeners, connections, UDP sockets, timed packets, partitions), op machine, file/path/network op dispatch, both backend protocols, fault injection, trace digest, `SimIoProvider`, `SimDriver`, counters, invariants. |
| `src/sim/fs.rs` | Simulated persistent filesystem ("disk"): inode tree, directories/symlinks/hard links, file data, metadata, xattrs, namespace ops, path resolution and `RESOLVE_*` handling. |
| `src/sim/mod.rs` | Public API: `Simulator`, `SimContext`, `SimConfig`, `SimFaults`, `SimNetworkFaults`, `IoProtocol`, `SimFailure`, `SimReport`, `SimCounters`; single-shard and deterministic multi-shard run loops, oracles, replay, shrink; `spawn_on`/`spawn_recipe_on`/`core_handle`; the synchronous bridge the socket wrappers use for simulated endpoints; semantics mapping table. |
| `src/system.rs` | Internal production↔simulation interfaces: `system::net::SocketSystem` (socket construction/query/release plus the simulated fast-path predicate; thread-local installed by the simulator) and `system::task_panic` (panic-isolation observer hook). Production modules depend on these interfaces, not on `crate::sim`. |
| `src/net.rs` | Production `AsyncTcpListener`/`AsyncTcpStream`/`AsyncUdpSocket`. When `system::net` reports an installed simulated socket system, host fast paths (direct socket syscalls, `set_nonblocking`/`set_nodelay`, `local_addr`, sync `accept`) are skipped and constructor/query/release calls delegate to the installed `SocketSystem`. Outside simulation `system::net::active()` is `None` and the code path is unchanged. |
| `src/multicore.rs` | Production shard harness seams: `CpuCore::new_for_sim_cluster` (shard construction with a live bounded owner mailbox and `CoreHandle` for cross-shard messages/owner-affine cancels), `sim_enter_core_handle` (scoped `CORE_HANDLE` installation for a shard turn), `sim_next_timer_deadline` (scheduler wake check), `sim_spawn_local`, `sim_termination_snapshot`; the task-panic isolation arms call `system::task_panic::note_task_panic()` (no-op unless a hook is installed). Production startup, spawn and snapshot paths are unchanged. |
| `src/timer/entry.rs`, `src/timer/mod.rs`, `src/timer/sleep.rs`, `src/io/readiness.rs` | Shard-identity seams for same-thread simulated shards: `SleepFuture` and `ArmOwner` capture the owning shard's `current_core_id` (when the runtime names one) so a drop on another simulated shard routes `CancelTimer`/`CancelIoToken` through the owner mailbox instead of cancelling against the wrong shard's wheel/backend; `TimerWheel::next_deadline` exposes the next due wheel instant to the simulator scheduler. Production workers keep one shard per thread, so their route is unchanged. |
| `tests/deterministic_sim.rs` | Tier-2 integration pins (see below). |

## Boundary: interfaces, not implementations

Production code never imports `crate::sim`. The simulator attaches through four
small interfaces, each with a host production path and a simulated
implementation:

| interface | production side | simulated side |
|---|---|---|
| `IoProvider` + `EventLoopDriver` (`src/io/mod.rs`) | io_uring / epoll / kqueue backends | `SimIoProvider` + `SimDriver`; the kernel handles `Op`/`CompletionKind` and reports completions/readiness/cancellation |
| `system::net::SocketSystem` (`src/system.rs`) | host socket creation/query/release stays inside `src/net.rs`; `system::net::active()` is `None` | `SimSocketSystem` installed per simulator lifetime; `net.rs` delegates bind/connect/local_addr/release and skips host fast paths |
| `system::task_panic` (`src/system.rs`) | `CpuCore` panic-isolation arms call a no-op hook when none is installed | simulator installs a hook that sets `SimFailure::TaskPanic` |
| `clock::now` (`src/clock.rs`) | `Instant::now()` | `VirtualClockGuard` installs the kernel's virtual instant per shard turn |

Shard identity (`current_core_id`) is a production runtime concept used by
`SleepFuture`/`ReadinessArm` so owner-routed cleanup works when several
simulated shards share a thread; `CpuCore`'s simulator harness methods
(`new_for_sim_cluster`, `sim_spawn_local`, `sim_termination_snapshot`,
`sim_enter_core_handle`, `sim_next_timer_deadline`) are the narrow construction
and stepping seam. The simulator still implements the runtime's `Op` backend
interface (miniss's ABI for I/O backends), which is the intended coupling point
for testing the runtime itself; unsupported ops fail with `EOPNOTSUPP` rather
than widening the simulator beyond the production facades that need them.

## Determinism contract

* **Virtual time.** The kernel owns a microsecond clock anchored at simulator
  construction. Before each turn the simulator installs the current virtual
  instant through `clock::VirtualClockGuard`, so production timer deadlines and
  the timer wheel's idle fast-forward read the same timeline that
  `SimDriver::now()` returns. Time advances only inside `SimKernel::park` (to
  the next timed event — op completion/timeout or packet delivery — or by the
  park timeout, default 1 ms = the timer wheel's resolution). Wall-clock reads
  that feed metrics (`Instant::now()` around a park/flush) do not affect
  behaviour and stay real.
* **Decision journal.** Every draw goes through `DecisionSource`: op latency
  ranges, fault probabilities, short-transfer sizes, completion shuffles,
  network packet latency/loss/duplication, and workload draws via
  `SimContext::random_*` / `next_decision`. Recording mode appends each `u64`;
  replay mode serves the saved journal before falling back to the seeded
  stream. There is no other randomness source.
* **Stable iteration.** Kernel state lives in `BTreeMap`/`Vec`; op dispatch is
  ordered by submission sequence; packets are ordered by `(at_us, seq)`;
  nothing depends on hash iteration order.
* **Trace digest.** Every kernel event (pipe opened, submit/reject/complete/
  cancel/close/park, packet delivery/drop) is folded into a 64-bit FNV-style
  digest in order. `SimReport::trace_digest` is a pure function of the seed,
  scenario and simulator code, and `same_seed_replays_identically_and_the_digest_is_pinned`
  pins a golden value (`0x49526f7afecf06cd` for seed 7 + the randomised pipe
  workload). Changing simulator behaviour requires a deliberate golden update.
* **No kernel I/O in the loop.** No threads, sockets, filesystem I/O, sleeps,
  or wall-clock comparisons. Synthetic pipes use integer fds the kernel owns;
  completions that return an `OwnedFd` (`OpenAt`, `OpenAt2`, `Pipe`,
  `SocketBindListener`, `Accept`, `FixedFdInstall`) carry an OS `/dev/null`
  placeholder descriptor purely as a token because the production API returns
  `OwnedFd` — the simulated disk and network never touch the host. Trace
  events use a canonical fd id assigned in creation order, so the digest never
  depends on the host process's fd numbering. A `Simulator` is single-threaded
  and `!Send` by construction; it keeps its simulated world active on its
  thread for its whole lifetime (not only during `run`), which is what lets
  scenario setup call the synchronous production constructors.
* **Multi-shard scheduling.** `SimConfig::with_cores(n)` builds `n` production
  `CpuCore` shards sharing one simulated kernel world. The scheduler runs one
  shard turn at a time (no OS threads): a shard is runnable when it has ready
  or queued work, a due completion for its owner id, a due timer, or a mailbox
  message; when several are runnable the next shard is drawn from the journaled
  decision stream (same seed ⇒ same interleaving; replay is exact). When no
  shard is runnable the scheduler advances virtual time once by the park
  timeout or the next kernel event. `cores == 1` keeps the original single-shard
  turn/park contract (and golden digest) unchanged.
* **Simulation-aware socket wrappers.** `AsyncTcpListener::bind`/`bind_reuse_port`,
  `AsyncUdpSocket::bind`/`bind_reuse_port` and `AsyncTcpStream::connect` call
  the installed `system::net::SocketSystem` to obtain a kernel-registered
  placeholder descriptor; their read/write paths check
  `system::net::is_simulated()` and skip direct `read`/`write`/`readv`/`writev`
  syscalls, submitting the corresponding ops instead. Dropping a wrapper calls
  `system::net::release_fd`: a dropped stream or listener closes its
  connection/listener and wakes the peer with EOF/`EPIPE`, a dropped UDP socket
  discards queued datagrams.

## Kernel model

### Operations

| `Op` | model | completion |
|---|---|---|
| `Nop` | always satisfiable | `Ok(CompletionKind::Nop)` |
| `Close { fd }` | closes the pipe/file/socket descriptor and propagates EOF/`EPIPE`/reset to waiters and peers (double close → `EBADF`) | `Ok(CompletionKind::Close)` |
| `KernelTimeout { duration }` | exact virtual deadline; cancel before expiry retires per protocol | `Err(ETIME)` |
| `ReadRent { fd, buffer }` | bounded pipe read, or waiting stream read up to `buffer.read_window()`; waits for data/EOF | `Ok(CompletionKind::ReadRent { buffer })` (empty = EOF) |
| `WriteRent { fd, data }` | bounded pipe write, or stream write accepted into the peer's receive window; waits for space; `EPIPE` after the peer closed its read side | `Ok(CompletionKind::WriteRent { bytes_written, data })` (buffer returned unmodified) |
| `WriteStatic { fd, data }` | same as `WriteRent` without a returned buffer | `Ok(CompletionKind::Write { bytes_written })` |
| `PollAdd { fd, events, .. }` | one-shot readiness on pipes, streams and UDP sockets (`POLLIN`/`POLLOUT`) | `Ok(CompletionKind::PollAdd { events })` |
| `OpenAt` / `OpenAt2` | simulated filesystem open (create/truncate/append/directory access modes, `RESOLVE_*` subset) | `Ok(CompletionKind::OpenAt/OpenAt2 { fd })` |
| `ReadFile { fd, offset, buffer }` | positioned read from a file inode, or waiting pipe/stream read | `Ok(CompletionKind::ReadFile { bytes_read, data })` (0 = EOF) |
| `WriteFile { fd, offset, data }` | positioned write to a file inode (append aware), or waiting pipe/stream write | `Ok(CompletionKind::WriteFile { bytes_written, data })` |
| `WriteVectored { fd, offset, shards }` | writes the shard prefix at `offset` for files, or the prefix into the socket send window for streams | `Ok(CompletionKind::WriteVectored { bytes_written, shards })` |
| `ReadVectored { fd, buffers }` | stream read distributed across the buffers' read windows | `Ok(CompletionKind::ReadVectored { bytes_read, buffers })` |
| `Read { fd, offset, len }` | legacy positioned file read, or stream read returning an owned buffer | `Ok(CompletionKind::Read { bytes_read, data })` |
| `SendZc { fd, data }` / `SendMsgZc { fd, data, addr }` | stream write (zero-copy send shape); on a UDP socket `SendMsgZc` with `addr: Some(..)` sends one datagram (`addr: None` → `EDESTADDRREQ`) | `Ok(CompletionKind::SendZc/SendMsgZc { bytes_written, data })` |
| `SocketBindListener { addr, backlog, reuse_port }` | binds a simulated TCP listener (port 0 gets a deterministic ephemeral port; conflicts → `EADDRINUSE` unless both listeners set `reuse_port`; backlog overflow on connect → `ECONNREFUSED`) | `Ok(CompletionKind::SocketBindListener { fd })` |
| `Connect { fd, addr }` | links a stream endpoint to a listening endpoint (wildcard binds match; no listener → `ECONNREFUSED`; partition → `ENETUNREACH`; already connected → `EISCONN`) | `Ok(CompletionKind::Connect)` |
| `Accept { fd }` | waits for an established connection on a listener; cancellation detaches the waiter | `Ok(CompletionKind::Accept { fd, addr })` |
| `Shutdown { fd, how }` | half-closes a stream (`SHUT_RD`/`SHUT_WR`/`SHUT_RDWR`); write half-close lets the peer drain buffered data then see EOF; read half-close makes peer writes `EPIPE`; non-socket → `ENOTSOCK`, bad `how` → `EINVAL` | `Ok(CompletionKind::Shutdown)` |
| `UdpRecv { fd, buffer }` / `UdpRecvVectored { fd, iovecs }` | waits for one datagram on a UDP socket; payload is truncated to the buffer window(s) and excess discarded; sender address returned | `Ok(CompletionKind::UdpRecv/UdpRecvVectored { .. })` |
| `UdpSend { fd, data, addr }` / `UdpSendVectored { fd, iovecs, addr }` | sends one datagram from a bound UDP socket to a bound receiver (or drops it when no receiver is bound / partitioned); completes with bytes accepted even when the network later drops it | `Ok(CompletionKind::UdpSend/UdpSendVectored { .. })` |
| `Fsync` / `Fdatasync` | validate file descriptor; data is already durable in memory | `Ok(CompletionKind::Fsync/Fdatasync)` |
| `Fallocate` | mode 0 grows/zero-fills; `PUNCH_HOLE\|KEEP_SIZE` zeroes the range and keeps size; `len == 0` → `EINVAL`; unknown mode → `EOPNOTSUPP` | `Ok(CompletionKind::Fallocate)` |
| `Ftruncate` | cut or zero-extend the inode | `Ok(CompletionKind::Ftruncate)` |
| `Statx` | `FileMetadata` from the inode (mode, size, inode, nlink, blocks, virtual timestamps; `mask` reports basic stats + btime) | `Ok(CompletionKind::Statx(meta))` |
| `Fadvise` | validates `POSIX_FADV_*` advice (`EINVAL` otherwise) | `Ok(CompletionKind::Fadvise)` |
| `SyncFileRange` | validates flag bits | `Ok(CompletionKind::SyncFileRange)` |
| `Madvise` | validates the documented `MADV_*` advice set (`EINVAL` otherwise); memory is not touched | `Ok(CompletionKind::Madvise)` |
| `UnlinkAt` / `MkdirAt` / `RenameAt` / `LinkAt` / `SymlinkAt` | namespace tree operations with POSIX-style errno mapping (`ENOENT`/`EEXIST`/`EISDIR`/`ENOTDIR`/`ENOTEMPTY`/`EPERM`) | corresponding completion |
| `Pipe` | creates a bounded simulated pipe (64 KiB) and two placeholder fds | `Ok(CompletionKind::Pipe { read, write })` |
| `SetXattr`/`GetXattr`/`RemoveXattr`/`ListXattr` (+ path `*At` forms) | inode extended attributes; Linux-style flags `1` create / `2` replace; `buf_len == 0` returns a zero-filled size probe, small buffer → `ERANGE`, absent → `ENODATA` | corresponding completion |
| `FixedFdInstall` | duplicates the open file description behind a fresh placeholder fd | `Ok(CompletionKind::FixedFdInstall { fd })` |

Any other `Op` (currently `Splice`/`Tee`, multishot ops (`RecvMultishot`,
`ReadMultishot`), `WaitId`, futex ops) is refused at submit with
`EOPNOTSUPP` before a token is allocated. `PollAdd` is modelled as one-shot
even if `multishot` is set. `ReadVectored` is not modelled on files.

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

### Simulated network (TCP/UDP)

The external network is a simulated world inside the kernel (`SimNetwork`):
listeners, connected TCP byte-stream endpoint pairs, UDP sockets and timed
packets. Production `AsyncTcpListener`, `AsyncTcpStream` and `AsyncUdpSocket`
run unmodified on top: their descriptors are kernel-registered placeholder
`OwnedFd` tokens, and each wrapper skips its host-only fast paths while
`system::net::is_simulated()` is true (a `SocketSystem` is installed).

Semantics and limits:

* **Addresses:** IPv4 and IPv6 addresses are stored as given. Port `0` on a
  bind allocates a deterministic ephemeral port from `40000..=60000` (never
  reused by a live endpoint of the same protocol). A listener/socket bound to
  an unspecified address (`0.0.0.0`/`::`) accepts traffic for any address of
  the same family on that port. Binding a live port without shared
  `reuse_port` on both endpoints is `EADDRINUSE`; multiple listeners/sockets
  with `reuse_port` may share the port, and lookups choose the lowest-id live
  endpoint deterministically.
* **TCP connections:** `SocketBindListener` creates a listener (backlog
  defaults to 128 when non-positive). `Connect` links a fresh client stream to
  a new server stream queued on the matching listener (`ECONNREFUSED` when no
  listener exists or the accept queue is at backlog; `ENETUNREACH` while
  partitioned). `Accept` dequeues one connection and returns a fresh
  placeholder descriptor for the server endpoint plus the client's loopback
  ephemeral address. `connections_established` counts successful connects.
* **TCP byte stream:** each direction has a 256 KiB receive window (matching
  `TCP_BUFFER_SIZE`). Writes accept bytes up to the peer's free window and
  schedule a timed data packet; reads drain buffered bytes up to the caller's
  buffer window. Byte order is preserved even under latency jitter and loss
  (delivery times are ordered per stream). Closing a stream or `SHUT_WR`
  delivers EOF only after all buffered/in-flight bytes drain; writes after the
  peer's read side closed return `EPIPE`. There is no TCP RST modelling:
  dropping an endpoint is a graceful FIN-style close (`EPIPE` on the peer's
  next write).
* **UDP datagrams:** each bound socket has a datagram queue; `UdpSend` accepts
  one datagram and completes with its length, then the packet is scheduled for
  delivery to the matching bound receiver. A datagram sent to an unbound
  address (or while partitioned, or drawn as lost) is silently dropped; a
  duplicated datagram is delivered twice. Receives are truncated to the buffer
  window(s); sender addresses are preserved. Datagram boundaries are preserved
  (one recv per datagram), and independent per-packet latency draws can reorder
  datagrams.
* **Faults and partitions:** every packet draws a one-way latency from
  `SimNetworkFaults::latency_us`. TCP loss (`loss_pct`) delays the packet by
  `retransmit_us` (head-of-line, order preserved) and counts
  `tcp_retransmits`; UDP loss drops (`udp_datagrams_dropped`) and `dup_pct`
  duplicates (`udp_datagrams_duplicated`). `SimContext::set_partitioned(true)`
  holds TCP data in order and drops UDP datagrams; healing schedules the held
  TCP data and drops the UDP; new connects during a partition fail with
  `ENETUNREACH`.
* **Descriptors and teardown:** placeholder descriptors for network endpoints
  use the same canonical-id/digest rules as file placeholder descriptors, and
  in-flight ops retain the production `DescriptorLease`. Dropping a listener
  closes queued unaccepted connections and fails pending accepts with `EBADF`;
  dropping a stream closes its endpoint (peer sees EOF/`EPIPE`); dropping a UDP
  socket discards its queued datagrams.
* **Host-only constructors:** `AsyncTcpListener::from_std`, `AsyncTcpStream::new`
  with a caller-built `std::net::TcpStream`, and `into_raw_fd` transfer of a
  simulated endpoint to the host are not part of the simulated network (the
  wrapper skips its syscalls, so a host-owned descriptor is not registered in
  the kernel). Use `bind`/`bind_async`/`bind_reuse_port*`, `connect` and
  `AsyncUdpSocket::bind*` inside the simulation.

### Faults (`SimFaults`)

| knob | effect | counter |
|---|---|---|
| `latency_us` | inclusive per-op completion latency range (drawn when the result is scheduled); `KernelTimeout` fires at its exact deadline | — |
| `max_io_chunk` | cap on bytes per read/write completion (`0` = unlimited) for pipes, files and stream reads/writes; forces partial I/O and backpressure | `short_transfers` |
| `reject_submit_pct` | submit returns `ENOMEM` before admission (no token, no ledger entry) | `rejected_submits` |
| `io_error_pct` | a satisfiable pipe/file/stream/datagram transfer completes with `EIO` instead of moving bytes | `injected_io_errors` |
| `short_io_pct` | a transfer that could move more than one byte moves a drawn shorter prefix | `short_transfers` |
| `shuffle_ready` | completions due at the same instant are delivered in a drawn permutation | — |
| `network.latency_us` | inclusive one-way packet latency range in microseconds (`(0,0)` is instant and draws nothing) | — |
| `network.loss_pct` | packet loss chance: UDP drops; TCP delays delivery by `retransmit_us` | `udp_datagrams_dropped`, `tcp_retransmits` |
| `network.dup_pct` | UDP datagram duplication chance | `udp_datagrams_duplicated` |
| `network.retransmit_us` | retransmission/order delay for lost TCP data | — |

Faults are only injected at legal points: an error is drawn when a transfer
executes, never as a lost completion or a duplicated CQE. A rejected submit
leaves no token and no ledger entry. Network faults act on packets after the
sending operation has been accepted; the sender observes success and the
receiver observes the legal consequence (loss, duplication, delay).

### Multi-shard simulation

`SimConfig::with_cores(n)` runs `n` production `CpuCore` event loops on the
simulator's one thread against one shared simulated world:

* **Shared world, per-shard runtime state.** Every shard gets its own
  `CpuIoState`/provider, task arena, timer wheel, bounded owner mailbox
  (`CoreHandle`), and task-id sequence; all providers point at one shared
  `SimKernel` (disk, network, virtual clock, decision journal, ledger,
  counters, trace digest). Operations are tagged with their submitting shard
  (`OpEntry.owner_core`) and a shard's provider drains only its own
  completions; waiters woken by another shard's writes receive their
  completion on their own next turn.
* **Virtual time.** Shards do not advance the clock inside their own park
  (`SimDriver` advances only for single-shard runs). The scheduler runs one
  runnable shard turn at a time; when no shard is runnable it advances the
  shared clock once (park timeout or next kernel completion/timeout/packet
  event). Timers are due per shard (`TimerWheel::next_deadline`).
* **Spawn and mailbox seams.** `Simulator::spawn`/`spawn_on` insert a
  `!Send` future directly into that shard's task arena (setup/test shape).
  `Simulator::spawn_recipe_on(core, factory)` posts production
  `CoreMessage::StartTask` through that shard's bounded mailbox (factory `Send`,
  future built and polled on the target shard). `Simulator::core_handle(core)`
  returns the shard's production `CoreHandle` so setup or tasks can post
  `CoreMessage::OwnerRelease`/`CancelTimer`/`CancelIoToken`/`Shutdown`; the
  shard's `process_messages` turn executes owner-affine recipes and can route
  cleanup back to the owning shard.
* **Shard identity for same-thread shards.** Production `SleepFuture` and
  `ReadinessArm` decide "same shard" from thread id; that is exact when every
  worker owns a thread, but several simulated shards share the simulator
  thread. Both capture the shard's `current_core_id` at registration/arm time
  and treat a same-thread drop as foreign when the current shard differs, so
  the cleanup posts `CancelTimer`/`CancelIoToken` to the owner mailbox (the
  owner's wheel/backend then does the work). Production workers see the same
  route as before.
* **Shared external effects.** A listener bound on one shard accepts a
  connection from a client on another shard; file writes on one shard are
  visible to the next open on another; UDP datagrams cross shards through the
  shared network world; packets and timeout events are processed by the
  scheduler/owning shard deterministically.
* **Oracles.** `Stuck` is reported when no shard has runnable work or a timed
  wake source (kernel event or wheel deadline); `Residue` is reported only once
  every shard's task arena is empty while any shard snapshot is non-zero.
  `SimReport::core_snapshots` lists every shard's final snapshot in shard-id
  order (`snapshot` mirrors shard 0).
* **Limits.** Shards interleave only at event-loop turn boundaries (one thread,
  no true parallel execution mid-poll), so instruction-level races are not
  exercised. The production `MultiCoreRuntime` control plane (OS worker
  threads, startup handshake, join/shutdown, `spawn_local` runtime API, facade
  startup) is not driven by the simulator yet; `HttpServer`/`MinissGrpcServer`
  and QUIC still require the threaded runtime or their own simulator harness.

### Not modelled (yet)

The simulator now models one or several shards on one thread, but not true
parallel execution inside a shard turn and not the production multi-thread
`MultiCoreRuntime` control plane; no TLS/HTTP/gRPC/QUIC facades on top (they
need that runtime/network wiring), no `Splice`/`Tee`, multishot ops, fixed
buffers or futex/waitid ops, no crash/restart, no TCP reset/partial-close timing
beyond graceful FIN/`EPIPE`, no packet fragmentation/MSS or congestion control,
no DNS resolution, no task-poll-order randomisation beyond completion ordering.
Only the core timer path (`SleepFuture`/`Interval`/`TimerWheel`) is virtualised;
wall-clock reads in metrics, gRPC/HTTP readiness helpers, signal timers and
QUIC's `MinissSleep` stay real (they run only inside those layers, which the
simulator does not model yet).

## Oracles

Checked at every turn boundary before the next turn runs:

| oracle | detection | failure |
|---|---|---|
| workload | `SimContext::fail(tag)` (first tag wins); failure is delivered as a value, not a panic — production `CpuCore` isolates task panics, and a `'static` tag is what shrink compares | `SimFailure::Oracle(tag)` |
| kernel invariant | `SimKernel::check_invariants`: `submitted == terminal_delivered + live_ops`, `terminal_delivered == ok + err + readiness_retirements`, pending-op and descriptor-lease ledger live/acquire/release match, pipe `written - read == buffered`, `buf.len() <= capacity`, simulated filesystem structural invariants (root/name/inode consistency), stream peer symmetry, `scheduled + partition-held == in_flight` per stream, listener queues/packets/fds reference live objects | `SimFailure::Invariant(tag)` |
| residue | no tasks remain (`task_arena_len == 0`) but the production `CoreTerminationSnapshot` is not zero (tasks/timers/ops/messages/resources) | `SimFailure::Residue` |
| stuck (liveness) | tasks remain, yet no ready/owner work, no timer, no inbox message and no timed kernel event (ready op, timeout or scheduled packet) exists — a lost wakeup or deadlock instead of a hang | `SimFailure::Stuck` |
| budget | `max_steps` turns elapsed without reaching one of the above | `SimFailure::BudgetExhausted` |
| task panic | production `CpuCore` isolates task/recipe panics; its isolation arms call `system::task_panic::note_task_panic()`, invoking the hook the simulator installed (no-op outside simulation) | `SimFailure::TaskPanic` |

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
and takes a few seconds, but AGENTS.md's Tier-1 rule excludes protocol-sim
style tests from `just fast`. The only Tier-1 part is the pure RNG/journal unit
test in `src/sim/rng.rs`.

## Adding a workload

1. Build fresh state inside the `build(&mut Simulator)` closure (or a setup
   function) from `sim.context()`, `sim.open_pipe`, the production
   `AsyncFile`/`fs::*_at`/`AsyncTcpListener`/`AsyncUdpSocket` constructors, and
   `sim.spawn`. Nothing may rely on captured mutable state so `shrink` can
   rebuild the scenario.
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
   Dropping production `AsyncTcpStream`/listeners/UDP sockets releases their
   simulated endpoints.
5. Keep all waits bounded by the simulator's step budget / virtual time; never
   use wall-clock sleeps or threads in the scenario. Bound a receive loop that
   may legitimately see lost packets with `timer::timeout`.
6. Multi-shard scenarios: build with `SimConfig::with_cores(n)`, start work
   with `sim.spawn_on(core, future)` (direct owner-shard insertion) or
   `sim.spawn_recipe_on(core, factory)` (production `StartTask` recipe through
   the bounded mailbox), and use `sim.core_handle(core)` to post `CoreMessage`s
   from setup or running tasks. Shared listeners, files and sockets live in the
   shared kernel world; shard turns interleave deterministically from the seed.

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
| `production_tcp_echo_round_trips_on_simulated_network` | production `AsyncTcpListener::bind`/`accept` + `AsyncTcpStream::connect`/rent write/borrowed read/`shutdown_write` echo bytes across 2 seeds × both protocols under short/chunk faults, with zero residue |
| `simulated_tcp_half_close_and_peer_eof` | `shutdown_write` sends EOF while reads stay open; peer drop produces EOF then `EPIPE` on the next write |
| `simulated_tcp_reports_refused_partition_and_bind_conflicts` | unbound connect → `ECONNREFUSED`, duplicate bind → `EADDRINUSE`, shared `reuse_port` binds, partition → `ENETUNREACH`, post-heal connect/accept |
| `simulated_tcp_bind_async_and_reuse_port_async_serve` | async `SocketBindListener` constructors bind, report `local_addr`, and serve a connection |
| `production_udp_round_trips_on_simulated_network` | production `AsyncUdpSocket` send/recv (borrowed and rent), sender addresses, both protocols |
| `simulated_network_faults_drop_duplicate_and_delay_packets` | 6 seeds × both protocols with latency/loss/duplication: bounded receive loop via `timer::timeout`, intact datagram bytes, at most one duplicate per datagram, counters and replay/seed divergence |
| `simulated_network_partition_holds_tcp_and_drops_udp` | TCP data accepted during a partition is held and delivered in order on heal; UDP datagrams sent while partitioned are dropped |
| `simulated_network_run_is_seed_deterministic_and_replayable` | TCP echo with network faults: same-seed digest/decisions/counters, exact replay, different-seed divergence, both protocols |
| `simulated_network_vectored_and_zerocopy_ops_round_trip` | `ReadVectored`, `SendZc`/`SendMsgZc`, `UdpSendVectored`, `UdpRecvVectored`, `PollAdd` on UDP, plus `AsyncTcpStream::send_zerocopy` |
| `simulated_multi_core_tcp_echo_crosses_shards` | 2 shards sharing the simulated network: listener/accept on shard 0, connect/echo on shard 1, both protocols × 2 seeds, zero residue on every shard |
| `simulated_multi_core_run_is_seed_deterministic_and_replayable` | 3-shard echo across shards 2 and 0: same-seed digest/decisions/counters, exact journal replay, different-seed divergence, both protocols |
| `simulated_multi_core_filesystem_is_shared` | file written on shard 0 is read and appended on shard 1 and re-read on shard 0 |
| `simulated_multi_core_mailbox_recipe_and_owner_release` | `spawn_recipe_on` delivers `CoreMessage::StartTask`; a running shard posts `OwnerRelease` to another shard's mailbox and the recipe runs there |
| `simulated_multi_core_timer_cancel_routes_to_owner_shard` | a `SleepFuture` registered on shard 0 and dropped on shard 1 routes `CancelTimer` to shard 0, so the 10 s deadline is cancelled and the run quiesces quickly |
| `simulated_multi_core_readiness_arm_foreign_drop_retires` | a readiness arm created on shard 0 and dropped on shard 1 retires cleanly with zero residue |
| `simulated_multi_core_stuck_and_residue_are_reported` | a never-woken task on shard 1 reports `Stuck`; a timer leaked on shard 1 after tasks finish reports `Residue` with the shard snapshot |
