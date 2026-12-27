# io_uring completion backlog (2026-12-13, branch `feat/io-uring-completion-explore`)

Exploration branch. Goal: close the gap with monoio/compio-class runtimes on
Linux io_uring, except capabilities that need NIC/driver offload this machine
cannot exercise. VM evidence host: OrbStack Ubuntu (plucky, aarch64),
kernel `7.2.12-orbstack`, `io_uring_disabled=0`, 64 `IORING_OP_*` in
`/usr/include/linux/io_uring.h`. Host is macOS; Linux backends are exercised
natively in the VM (separate `CARGO_TARGET_DIR`, see `docs/DEVLOOP.md`).

Every new public promise below carries a named pin test (AGENTS.md MUST #10)
and an architecture audit (MUST #8): shard-local pending ops + descriptor
lease only; no shared state, locks, atomics, runtime creation, unbounded
channels, or cross-core traffic. Any new type/op registered here first
(MUST NOT #10).

## Implemented before this branch

Opcodes (via `FileTarget` in `src/io/uring.rs`): `READ`, `WRITE`, `SEND`,
`RECV`, `FSYNC` (+`DATASYNC` spelling of fdatasync), `CLOSE`, `READV`,
`CONNECT`, `POLL_ADD`, `RECV_MULTISHOT` (flag on `RECV`, provided-buffer
ring), `RECVMSG`, `SENDMSG`, `ACCEPT_MULTISHOT` (flag on `ACCEPT`), `ACCEPT`,
`SEND_ZC`, `READ_FIXED`, `WRITE_FIXED`, `NOP`, `ASYNC_CANCEL` (internal).

Setup/resources (three-state knobs in `src/io/uring_features.rs`):
`DEFER_TASKRUN` + `SINGLE_ISSUER` are the `auto` defaults since 2026-12-25
(promoted from the same-host VM interleaved A/B: +12.7% rps, p50 0.080 vs
0.097 ms, every paired round ahead — `DECISION_LOG.md` 2026-12-25 row);
`COOP_TASKRUN` (their exclusive alternative), `SQPOLL`, provided buffer
ring, fixed files, fixed buffers stay `auto`-off and opt-in.
`MULTISHOT_RECV` measured neutral (+0.3% rps) and stays opt-in. Probe-gated:
multishot accept (5.19+), multishot recv (6.0+), send-zc (6.0+). Build floor:
kernel 6.12 selects io_uring, below falls back to epoll (`build.rs`). An
explicit `MINISS_URING_SINGLE_ISSUER=off` drops the auto `DEFER_TASKRUN`
default (auto yields to explicit); an explicit on+off conflict still errors
loudly. Under `DEFER_TASKRUN` the batch flush enters with GETEVENTS
(`min_complete = 0`): deferred work (poll-cancel completions, multishot
retries) runs at the flush boundary even when a busy shard never parks
(finding 2026-12-25, fixed; pinned by
`defer_taskrun_flush_runs_deferred_local_work_without_park`).

Deliberately not revived: TCP queued `WriteVectored` (deleted 2026-10-17,
zero callers; see `docs/DECISION_LOG.md`). The kernel `Timeout` opcode
shipped narrowly (plain relative timeout only, as `fs::kernel_timeout`);
the linked/remove forms stay unadded per the P2 evaluation below —
`src/timer/`'s wheel plus the unified `cancel(token)` already carry
that promise on both backends.

## Implemented by this branch (VM-testable, no NIC needed)

| Opcode | Public API | Backends | Pin test |
|---|---|---|---|
| `IORING_OP_FALLOCATE` | `AsyncFile::allocate`, `AsyncFile::punch_hole` (mode words `FALLOC_FL_*` in `src/fs.rs`) | io_uring `IORING_OP_FALLOCATE`; epoll thread pool `fallocate(2)`; macOS `Unsupported` | `test_async_file_fallocate_allocate_and_punch_hole` |
| `IORING_OP_SYNC_FILE_RANGE` | `AsyncFile::sync_file_range` (raw flags, `SYNC_FILE_RANGE_*` consts; `nbytes: u32` matches SQE width on both backends) | io_uring `IORING_OP_SYNC_FILE_RANGE`; epoll thread pool `sync_file_range(2)`; macOS `Unsupported` | `test_async_file_sync_file_range_completes` |
| `IORING_OP_WRITEV` (files) | `AsyncFile::write_vectored_at` (`IOV_MAX` bound in `src/fs.rs`) | io_uring `IORING_OP_WRITEV` positioned; epoll thread pool `pwritev(2)`; macOS `pwritev` thread pool | `test_async_file_write_vectored_at_writes_shards_in_order`, `test_async_file_positioned_writes_match_reference_model` |
| `IORING_OP_STATX` | `AsyncFile::metadata` returning owned `fs::FileMetadata` (`STATX_*` masks in `src/fs.rs`) | io_uring `IORING_OP_STATX` (empty path + `AT_EMPTY_PATH`; builder takes `Fd` only, so fixed-file submissions use the leased raw fd); epoll thread pool `statx(2)`; macOS `Unsupported` | `test_async_file_metadata_reports_snapshot`, `test_async_file_metadata_matches_write_model` |
| `IORING_OP_FTRUNCATE` | `AsyncFile::set_len` | io_uring `IORING_OP_FTRUNCATE`; epoll thread pool `ftruncate(2)`; macOS `Unsupported` | `test_async_file_set_len_and_advise`, `test_async_file_truncate_matches_reference_model` |
| `IORING_OP_FADVISE` | `AsyncFile::advise` (`POSIX_FADV_*` constants in `src/fs.rs`) | io_uring `IORING_OP_FADVISE` (`advice` is a constructor argument, not a builder method); epoll thread pool `posix_fadvise(2)` returning errno directly; macOS `Unsupported` | `test_async_file_set_len_and_advise` |
| `IORING_OP_MADVISE` | `fs::advise_memory` free function (`MADV_*` constants in `src/fs.rs`); no fd and no descriptor lease — range validity is the caller's proof | io_uring `IORING_OP_MADVISE` (SQE built directly, `descriptor_fd` is `None`); epoll thread pool `madvise(2)` with the same no-lease gate as `Nop`; macOS `Unsupported` | `test_async_file_madvise_completes_and_validates` |
| `IORING_OP_UNLINKAT` | `fs::remove_file_at` / `fs::remove_dir_at` (`AT_REMOVEDIR` in `src/fs.rs`); owned `CString` path bytes ride the pending op — no lease (`AT_FDCWD` anchor) | io_uring `IORING_OP_UNLINKAT` (`flags` builder; path allocation kept alive by the slab pending op); epoll thread pool `unlinkat(2)` with the same no-lease gate as `Madvise`; macOS `Unsupported` | `test_async_file_unlink_and_mkdir_at`, `test_async_file_path_ops_match_name_model` |
| `IORING_OP_MKDIRAT` | `fs::create_dir_at` (raw mode word, umask applies); same owned-path shape | io_uring `IORING_OP_MKDIRAT` (`MkDirAt` opcode, `mode` builder); epoll thread pool `mkdirat(2)`; macOS `Unsupported` | `test_async_file_unlink_and_mkdir_at` |
| `IORING_OP_RENAMEAT` | `fs::rename_at` (two owned path allocations; `renameat2` flags 0) | io_uring `IORING_OP_RENAMEAT` (both paths kept alive by the slab pending op); epoll thread pool `renameat(2)`; macOS `Unsupported` | `test_async_file_rename_link_symlink_at`, `test_async_file_two_path_ops_match_name_model` |
| `IORING_OP_LINKAT` | `fs::hard_link_at` (flags 0, never `AT_SYMLINK_FOLLOW`) | io_uring `IORING_OP_LINKAT`; epoll thread pool `linkat(2)`; macOS `Unsupported` | `test_async_file_rename_link_symlink_at`, `test_async_file_two_path_ops_match_name_model` |
| `IORING_OP_SYMLINKAT` | `fs::sym_link_at` (target bytes stored verbatim) | io_uring `IORING_OP_SYMLINKAT` (builder order is fd-first, unlike `symlinkat(2)`); epoll thread pool `symlinkat(2)`; macOS `Unsupported` | `test_async_file_rename_link_symlink_at` |
| `IORING_OP_OPENAT` | `AsyncFile::open_at(path, flags)` with `OPEN_*` words; `O_NONBLOCK` force-added; create mode `OPEN_MODE_DEFAULT` (0o666, umask applies); new descriptor born in the completion and wrapped directly | io_uring `IORING_OP_OPENAT` (path owned by the slab pending op); epoll thread pool `openat(2)`; macOS `Unsupported` | `test_async_file_open_at_round_trips`, `test_async_file_open_at_matches_reference_model` |
| `IORING_OP_SHUTDOWN` | `TcpStream::shutdown_read`/`shutdown_write`/`shutdown_both` (private `run_shutdown` + `Op::Shutdown{fd, how}`); `poll_close` parks on the same op instead of an inline `libc::shutdown`, falling back to inline only when submit is refused admission. No inherent `shutdown(how)` — it would shadow `AsyncWriteExt::shutdown`. | io_uring `IORING_OP_SHUTDOWN` (`how` in `sqe.len`, `Fd`/`Fixed` both constructible); epoll thread pool `shutdown(2)`; macOS via mio too (shutdown exists on all Unix) | `native_tcp_stream_shutdown_write_sends_eof_but_stays_readable`, `native_tcp_stream_shutdown_read_reports_eof`, `native_tcp_stream_shutdown_both_closes_both_directions` |
| `IORING_OP_SOCKET` + `IORING_OP_BIND` + `IORING_OP_LISTEN` (staged) | `AsyncTcpListener::bind_async` / `bind_reuse_port_async` (one fd-less `Op::SocketBindListener`; descriptor born in the completion). `SOCK_NONBLOCK` forced at socket creation; sockopt configuration between the Socket and Bind stages mirrors `bind_tcp_listener` (same order, same buffer sizes). The three kernel stages share one slab slot: non-terminal CQEs push the next SQE under the same packed identity, the terminal CQE delivers exactly one completion; any mid-stage failure closes the half-built descriptor (no leak path). | io_uring three staged SQEs (`how`-style fields verified in io-uring 0.7.15: `Socket` takes domain/type/protocol with result = new fd; `Bind`/`Listen` are `UseFixed`); epoll thread pool `socket2` build mirroring `bind_tcp_listener`; macOS via mio too (socket/bind/listen are universal Unix) | `native_tcp_listener_bind_async_serves_echo` |
| `IORING_OP_SPLICE` | `AsyncFile::splice_to(off_in, target, off_out, len, flags)` with `i64` offsets (`-1` = stream position / NULL offset). Dual-lease: primary lease for `fd_in`; backend dup's `fd_out` into a parallel extra-lease table under the same slot, both released together at the terminal CQE (ledger-counted both ways). | io_uring `IORING_OP_SPLICE` (fd_in fixed-file aware; fd_out names the dup'ed descriptor as plain `Fd`); epoll thread pool `splice(2)`; macOS `Unsupported`. Pin targets file->pipe: this kernel rejects file->file splice `EINVAL` and pipe ends require the NULL-offset form (measured VM probe). | `test_async_file_splice_to_copies_range` |
| `IORING_OP_TEE` | `AsyncFile::tee_to(target, len, flags)` — same dual-lease shape as SPLICE (primary for `fd_in`, backend-dup'ed second for `fd_out`), no offsets (both ends are pipes), source NOT consumed. | io_uring `IORING_OP_TEE` (fd_in fixed-file aware); epoll thread pool `tee(2)`; macOS `Unsupported`. Pin is pipe->pipe: VM probe measured file->pipe `tee` as `EINVAL`, pipe->pipe tee leaves the source readable. | `test_async_file_tee_to_copies_without_consuming` |
| `IORING_OP_WAITID` | `fs::wait_pidfd(pidfd, options)` returning owned `WaitIdInfo{signo, code, status, pid}` (pidfd wrapped as `AsyncFile`). | io_uring `IORING_OP_WAITID` with backend-owned boxed `siginfo_t` in the pending op; SQE `id` names the lease dup'ed pidfd number (never a fixed-file index — WAITID's id is not a file slot). epoll parking pool `waitid(P_PIDFD,...)`; macOS `Unsupported`. Pin first polls the pidfd readable because `AsyncFile::from_std` sets `O_NONBLOCK`, which `waitid` honours with `EAGAIN` before the child exits. | `test_async_file_wait_pidfd_reports_exit_status` |
| `IORING_OP_FUTEX_WAIT` / `IORING_OP_FUTEX_WAKE` | `fs::futex_wait(addr, val, mask, futex_flags)` / `fs::futex_wake(...) -> io::Result<usize>` (caller-owned shared word, no fd, no lease; futex2 flags `FUTEX_SIZE_*`/`FUTEX_PRIVATE` exported). | io_uring futex2 ops (fd-less; `sqe.fd` carries futex_flags, mask in `addr3`). epoll bridges to v1 `FUTEX_WAIT_BITSET`/`WAKE_BITSET` on the parking pool (U32 only; other sizes `Unsupported`). Value mismatch errors immediately on both legs (epoll `EAGAIN`; io_uring precheck `EINVAL` — pin asserts error, not kind). | `test_async_file_futex_wait_wake_roundtrip` |
| `IORING_OP_FUTEX_WAITV` | `fs::futex_waitv(&[FutexWaitVEntry]) -> io::Result<usize>` (caller-owned shared words; entries copied into backend-owned storage at submit). | io_uring vectored op with a boxed pending-op array named by the SQE `addr`; epoll transcodes to `libc::futex_waitv` and issues `SYS_futex_waitv` on the parking pool (no timeout operand). | `test_async_file_futex_waitv_reports_woken_index` |
| `IORING_OP_FSETXATTR` / `IORING_OP_FGETXATTR` | `AsyncFile::set_xattr(name, value, flags)` / `get_xattr(name, buf_len) -> Vec<u8>` / `remove_xattr(name)` (fd rides the primary lease; `buf_len == 0` is the size probe returning a required-length vector). | io_uring fd-form ops with backend-owned name/value copies in the pending op (Get buffer boxed before SQE construction). No removexattr opcode exists on this kernel generation, so the ring backend refuses `RemoveXattr` at submit with `Unsupported`; epoll performs `fremovexattr` on the thread pool. macOS `Unsupported` for all three. | `test_async_file_xattr_roundtrip` |
| `IORING_OP_SETXATTR` / `IORING_OP_GETXATTR` | `fs::set_xattr_at(path, name, value, flags)` / `fs::get_xattr_at(path, name, buf_len)` (path twins of the fd forms; follow symlinks like the syscalls; `buf_len == 0` size probe). | fd-less pending-op-owned path/name/value (boxed buffer for get before the SQE); same terminals `SetXattr`/`GetXattr` as the fd forms. epoll thread pool `setxattr`/`getxattr`; macOS `Unsupported`. | `test_async_file_path_xattr_round_trip` |
| `IORING_OP_OPENAT2` | `AsyncFile::open_at2(path, OpenHow{flags, mode, resolve})` (public `RESOLVE_*` constants mirror the kernel bit names). | `OpenAt` twin with a backend-owned `how` copy in the pending op (boxed before the SQE on the ring; `libc::open_how` zeroed transcode on the epoll job). `O_NONBLOCK` force-added to `how.flags` like `open_at`. macOS `Unsupported`. | `test_async_file_open_at2_resolve_guards` |
| `IORING_OP_PIPE` | `AsyncFile::pipe() -> (reader, writer)` (both ends nonblocking from birth). | `OpenAt` twin with a pending-op-owned two-fd array (boxed before the SQE on the ring; `pipe2` on the epoll thread-pool job). `O_NONBLOCK|O_CLOEXEC` forced. macOS `Unsupported`. | `test_async_file_pipe_round_trip` |
| (none) | `AsyncFile::list_xattr(buf_len)` — raw NUL-separated name list; `0` is the size probe. | Same terminal shape as `GetXattr`; the ring refuses at submit (`Unsupported`, no listxattr opcode on this kernel generation), the epoll bridge runs real `flistxattr` on the thread pool. | `test_async_file_list_xattr_enumerates_names` |
| `IORING_OP_TIMEOUT` | `fs::kernel_timeout(duration)` — kernel relative timeout resolving with the `ETIME` error (fd-less; boxed `Timespec` rides the pending op). | io_uring `IORING_OP_TIMEOUT` (no count; expiry is the error arm so callers match `raw_os_error() == ETIME`); epoll bridge records one shard-local deadline (no thread sleeps for the timeout; the shard's poll wait is shortened to the nearest deadline) and reports the identical `ETIME` shape; macOS `Unsupported`. `LINK_TIMEOUT`/`TIMEOUT_REMOVE` get no public op: the timed-cancel promise is already the existing `cancel(token)` + `timer::timeout` contract on both backends (measured probe + pin), and the packed user_data `TIMEOUT_REMOVE` names is slab-internal (PollRemove precedent). | `test_async_file_kernel_timeout_fires_and_linked_read_cancels` |
| `IORING_OP_FIXED_FD_INSTALL` | `AsyncFile::install_fd(no_cloexec) -> OwnedFd` (fresh process descriptor from the registered slot; requires the opt-in fixed-file table **and** Linux 6.8+) | io_uring `IORING_OP_FIXED_FD_INSTALL`; epoll/macOS `Unsupported` (a plain `dup` off the shard thread is the documented substitute) | `test_async_file_install_fd_refuses_without_registered_table`, `fixed_fd_install_delivers_a_readable_fresh_descriptor` |

`SHUT_RD` semantics differ by platform (measured in the VM): Linux keeps already-buffered bytes readable after `shutdown(SHUT_RD)` and EOF follows drain; macOS discards the buffer and the next read is EOF. The `shutdown_read` pin asserts only the portable contract (EOF after drain/discard, no hang past the bound); the buffered-bytes assertion is Linux-gated.

Both are fd-based unit completions mirroring `Fsync` exactly:
`Op`/`CompletionKind` (`src/io/mod.rs`), `PendingOp` + `FileTarget`
constructors + submit/decode arms (`src/io/uring.rs`), thread-pool job with
cloned descriptor lease (`src/io/mio_poll.rs`). No version gate: both
opcodes long predate the 6.12 build floor.

`WRITEV` is a one-shot positioned write of a shard sequence. It is not a
revival of the deleted TCP queue mechanism: there is no queue state, no
cursor advance, and a kernel prefix answer stays a caller-visible short
write. The deterministic model generates 64 positioned writes against an
in-memory byte image and compares the file after every step, so shard
reordering or shared cursor drift fails as data mismatch rather than a
flaky timing symptom.

## Missing, VM-testable — sequenced

- **P2 syscalls:** `EPOLL_CTL` (evaluated 2026-12-13: no public op — the
  readiness promise it would expose already exists as `Op::PollAdd` +
  `arm_readiness`/`ReadinessArm` on both backends; an epfd-owning public
  surface would duplicate that contract and force an ownership model
  (who holds the epoll fd, shard-affine registration, cross-shard CTL)
  that no caller needs today. Revisit if a caller must target an epoll
  instance it owns from outside the backend).
  Listener construction: sync `bind`/`bind_reuse_port` remain; the async
  form is `bind_async`/`bind_reuse_port_async` (staged `SOCKET`+`BIND`+
  `LISTEN` above).
- **P2 kernel timeouts:** `TIMEOUT` shipped (row above). `TIMEOUT_REMOVE`
  and `LINK_TIMEOUT` evaluated 2026-12-13 and deliberately not added as
  public ops: VM probes measured the kernel semantics (plain timeout
  `-ETIME`; remove reports 0 and the removed op `-ECANCELED`; linked
  read+timeout first-wins with the loser `-ECANCELED`), and the
  user-visible promise — *race this op against a deadline and cancel
  the loser* — already exists as `timer::timeout` over the wheel plus
  the unified `cancel(token)` on both backends, pinned by
  `test_async_file_kernel_timeout_fires_and_linked_read_cancels`.
  Revisit `LINK_TIMEOUT` only if a chained-submit need appears (the
  submit path is one-SQE-per-op today); revisit `TIMEOUT_REMOVE` if a
  public multishot-style timeout arm ever exists to remove.
- **P2 lifecycle/registration:** `POLL_REMOVE` (evaluated 2026-12-13: the unified `cancel(token)`
  already retires PollAdd on both backends — mio deregisters
  synchronously, io_uring via AsyncCancel with terminal reclaim — and
  the packed user_data PollRemove needs is backend-internal; a public
  op would duplicate the existing promise, so no new surface),
  `FILES_UPDATE` (fixed-file install is already dynamic, so no separate
  op is needed), `PROVIDE_BUFFERS`/`REMOVE_BUFFERS` (legacy ring spelling;
  superseded by the buf-ring registration path), `URING_CMD` (device
  commands; needs a real device to be meaningful). `FIXED_FD_INSTALL`
  moved out of this list: the op and its public `AsyncFile::install_fd`
  surface are in the implemented table above.
- **P2 network perf:** `SENDMSG_ZC` and `READ_MULTISHOT` are already
  covered, not missing (audited 2026-12-13): `Op::SendZc` is plumbed
  end-to-end (probe-gated 6.0+, `kernel_supports_send_zc`) and the
  TCP write path already branches for large responses;
  `READ_MULTISHOT` rides as the `IORING_RECV_MULTISHOT` flag on
  `IORING_OP_RECV` (`Op::RecvMultishot` + provided-buffer ring).
  What remains open is only performance promotion: the wins are
  offload-shaped and stay design-only until same-host metal A/B
  (see below).

## Deferred: needs NIC/driver support this machine cannot validate

`SENDMSG_ZC` benefit, zero-copy receive notifications, and any
`URING_CMD`/device-offload path depend on NIC/driver behavior (OrbStack's
virtual NIC cannot evidence them). Status: **design-only**. No throughput
or latency claim may be made for these from this VM; revisit on metal with
a same-host baseline. `SQPOLL` is already knobbed and testable.

## Setup flags (wired, opt-in geometry)

`IORING_SETUP_CQSIZE` (`UringOptions::cq_entries` + the
`MINISS_URING_CQ_ENTRIES` knob) and `IORING_SETUP_SQE128`
(`UringOptions::sqe128` + `MINISS_URING_SQE128`) are wired and pinned by
`cqsize_request_is_reported_by_ring_params_and_default_is_kernel_derived`,
`cq_entries_env_parser_defaults_unset_and_refuses_garbage`, and
`sqe128_ring_reports_wide_geometry_and_serves_operations`. Both stay
opt-in geometry: no default changes without same-host A/B (`just
bench-smoke` is a ±40%-class instrument and cannot support a ±5% claim
alone — 10 s interleaved runs are the bar).

## Performance plan (to surpass, with evidence discipline)

1. Same-host, same-boot interleaved A/B only; no cross-machine claims.
2. Promote opt-in defaults only where A/B shows no regression. Done
   2026-12-25: `DEFER_TASKRUN` + `SINGLE_ISSUER` promoted (+12.7% rps,
   p50 0.080 vs 0.097 ms). Remaining opt-in knobs measured 2026-12-26 on
   the same VM harness (`bench/results/fixed-knobs-2026-12-26/summary.csv`):
   `MULTISHOT_RECV` neutral (+0.3% rps, earlier run); `FIXED_FILES` mean
   258.9k rps vs default 311.8k (**−17.0%**, one 265 ms p99 spike);
   `FIXED_BUFFERS` 277.1k (**−11.1%**); multishot accept is
   capability-gated (no knob). All stay opt-in. The large-response
   `SEND_ZC` branch is already plumbed in the TCP write path.
3. File-path wins first `WRITEV`/`STATX` (fewer syscalls per op) once P1
   lands; measure with the existing bench harness plus a file-op microbench
   in the VM before claiming anything.

## Deterministic and formal suites (2026-12-14)

The Linux ring stays exercised by its VM-only unit pins; the new suites
cover the portable, state-machine half so they run on every target:

- **Tier 1 differential** (`src/io/fixed_file.rs`,
  `fixed_file_table_matches_slot_oracle`): 64 random
  install/acquire/release/rollback/evict sequences drive the production
  `FixedFileTable` and an independent slot oracle in lockstep; after every
  action occupancy, in-flight count, idle count, high-water mark, and each
  slot's `(fd, refs)` must agree. This is production-linked (no parallel
  implementation of the backend) and stays inside the Tier-1 budget
  (0.04 s filtered).
- **Tier 3 exhaustive** (`tests/stateright_models.rs`,
  `ResourceTableModel`): the same contract explored exhaustively with
  mutations for stale-generation release (R2), eviction of a referenced
  slot (R1), and install over an occupied slot (R3); each mutation is
  caught by name. Run with `just model-check` (feature
  `stateright-models`), never in `just fast`.
- **Not added:** a portable reimplementation of the io_uring ring or
  provided-buffer ring. That would be an independent model masquerading as
  production evidence (the `just loom` rule); the ring's own multishot /
  staged-listener / dual-lease pins stay the authoritative Linux evidence.
