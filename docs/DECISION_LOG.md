# Decision Log

每次架构决策记录四件事：

| 日期 | 决策 | 选择 | 拒绝 | 证据 | 推翻条件 |
|------|------|------|------|------|---------|
| 2026-06-27 | Bounded data-plane queues | Core messages use bounded channels; epoll thread-pool completions use bounded channel plus shard-local completion Vec. | Unbounded `SegQueue`; `Arc<std::sync::Mutex<Vec<_>>` completion queue. | `scripts/audit_architecture.sh` has no hard-fail findings; `cargo test --all-features` passes on macOS and Orb Ubuntu. | Re-evaluate if benchmark shows bounded-channel backpressure dominates task dispatch latency. |
| 2026-06-27 | Scoped arena allocation API | `arena::with_bytes` scopes arena slices to a callback. | Returning pseudo-`'static mut` slices from resettable thread-local arena. | Eliminates `static mut` audit hard-fail pattern and prevents slice escape across arena reset. | Re-evaluate if arena users require owned buffers or stable lifetimes. |
| 2026-06-27 | Control-plane runtime helper exception | Keep crate-level and compatibility `block_on` helpers with explicit audit exceptions. | Treating tests/examples/control-plane helpers as hot-path runtime creation. | Exceptions registered in `ARCHITECTURE_EXCEPTIONS.md`; audit hard-fail list is clean. | Remove once `MultiCoreRuntime::block_on_cpu` dispatches through bounded worker messages. |
| 2026-07-11 | Fallible submission is the public boundary | `IoProvider::submit` returns `Result<IoToken, IoError>`; no token is exposed until descriptor admission and backend operation installation succeed. | Sentinel tokens or synthetic completion tokens for pre-admission failures. | API-wide call-site migration compiles; invalid-fd, unsupported-op, SQ-full, and registration failures are explicit errors; Orb Linux io_uring regressions pass. | Revisit only if a backend needs a richer typed `SubmitError` without weakening the no-orphan invariant. |
| 2026-07-11 | Complete fallible-submit call-site migration | Include fs/net/quic/multicore and the NOP example; all callers handle the fallible submit contract. | Partial migration that leaves operation owners assuming a token always exists. | Compile-driven migration plus invalid-fd, unsupported-op, SQ-full, and registration regressions. | Revisit only if a backend needs a richer typed `SubmitError` without weakening the no-orphan invariant. |
| 2026-07-11 | Global runtime join ownership | Keep worker join handles in a control-plane-only `parking_lot::Mutex` and expose bounded `join_global`/`shutdown_global_with_timeout`; workers never touch this lock. | A `OnceLock<Arc<Runtime>>` that can signal but permanently strands its owner handles. | Global join integration test passes; architecture audit has no hot-path lock finding. | Replace with an explicit non-cloneable process owner if global runtime lifecycle becomes more complex. |
| 2026-07-11 | Layered safety and performance gates | Make static locality contracts, ordinary unit tests, and two 64-case pure lifecycle models the default fast gate; keep named Miri/Linux tests separate; require matching host/workload metadata for HTTP baseline comparison. | Full-runtime or independent-bitset Loom presented as production evidence, default Miri/io_uring stress, and treating HEAD~1 as benchmark data. | `just test-fast` passes the current unit/model suite; comparator checks throughput, p99, and metadata. `just loom` remains explicit until production seams exist. | Add Loom only when the actual wake, cancellation, or sleep protocol can share the modeled state machine. |
| 2026-07-11 | Connection-scoped descriptor registration tracer | Import one duplicate descriptor when an AsyncTcpStream is created and give each io_uring WriteStatic operation a non-cloneable Arc lease retained to terminal CQE. Keep fallback backends on the old correctness-first path. | Removing descriptor leases; a full registry/fixed-file table in the same batch; making AsyncTcpStream non-Send with Rc. | Orb syscall trace reduced dup/close from roughly one pair per request to connection-scale counts. Alternating 3-pair A/B median improved RPS 3.2% and p99 6.3%; Linux lifetime tests and strict clippy pass. | Replace Arc leases with a shard-local generational registry only if profiling shows atomic refcounts material, or add fixed files after runtime capability probes and slot-lifetime tests exist. |
| 2026-07-12 | One HTTP server implementation for every worker count | Delete the separate onecore example and run `http_echo --cores N` for both diagnostic and production-shaped benchmarks. Local `!Send` tasks use the same shard-local generational arena and ready queue as other owner tasks. | Multiple onecore processes presented as multicore; a separate single-core implementation; retaining the no-op-waker local-future vector or adding only a fairness cursor. | A 256-task regression passes above the former 64-poll starvation boundary. Orb 4-worker/800-connection smoke improved from 9.6 to 417,179 RPS; three corrected comparison runs completed without socket errors. | Split the server again only if both entry points share one handler/runtime path and automated equivalence checks prevent drift. |
| 2026-07-12 | Default io_uring cooperative task running | Request `COOP_TASKRUN` at ring construction and retry with a plain builder when unsupported. Keep an explicit opt-out for diagnostics. | `DEFER_TASKRUN`, `SINGLE_ISSUER`, and stacking single-issuer with cooperative task running. | Three-run 4-worker median improved from 428,153 RPS / 6.70 ms p99 to 479,504 / 5.24 ms. Single issuer and the combination were slower; defer taskrun collapsed to 26–28k RPS and produced timeouts. | Disable or retune if another supported kernel regresses throughput/p99, or when the event loop gains a DEFER_TASKRUN-compatible GETEVENTS protocol with separate evidence. |
| 2026-07-12 | One owned descriptor per TCP stream | Transfer the accepted/connected socket directly into the Arc-backed operation lease; duplicate only when `into_raw_fd` races an in-flight lease. | Keeping an original plus registration duplicate; introducing a fixed-file registry before the simpler ownership transfer was proven. | The former 1024-fd-limit/800-connection `EMFILE` scenario passes without socket errors. Three paired A/B runs show +1.57% median throughput change and improved median p99; Linux lifetime tests pass. | Add fixed-file registration only with generation-safe slots and separate evidence; revert if raw-fd identity compatibility requires the exact original during a shared transfer. |
| 2026-07-13 | Complete HTTP/2 and QUIC/HTTP-3 integration on both supported targets | Hyper/h2 and Quinn/h3 use the shard-local runtime; kqueue PollAdd completions are routed exactly like io_uring owner completions. | Treating Linux-only success or an unverified QUIC test as cross-platform evidence. | Manual macOS/kqueue and Orb Linux/io_uring protocol checks pass; see `docs/review/protocol-integration-2026-07-13.md`. | Revisit if a backend changes its readiness completion contract or either platform regresses. |
| 2026-07-14 | Local admission ends at local-queue enqueue | `spawn_local()` drops its admission guard after inserting into the worker-local queue; force-shutdown remains owner-local and can drop long-lived `!Send` tasks. | Holding an admission ticket for the whole local task lifetime, which deadlocks shutdown before its timeout/force phase. | A forced-shutdown test retaining 2 rounds of 1/2/4-worker × 8/32 accepted TCP connections passes on macOS/kqueue and Orb Linux/io_uring; `just test-fast` and Clippy pass. | Revisit if local queue admission becomes cross-thread or if shutdown ownership moves off the worker. |
| 2026-07-14 | One explicit correctness-suite entrypoint | `just test-full` serializes portable checks, feature matrix, differential models, Loom, and bounded stress; Linux/Miri are host-gated and print `SKIP` when unavailable. | Treating one default `cargo test` invocation as complete evidence, or silently omitting environment-specific gates. | macOS run passed the portable suite with zero ignored tests; Linux safety and Miri remain separate CI evidence. | Add a gate only when it has a deterministic cleanup contract and does not start benchmark workloads. |
| 2026-07-14 | Direct shutdown flag is the lifecycle signal | Normal shutdown publishes the per-core flag and uses the existing notifier; it does not enqueue a duplicate `CoreMessage::Shutdown`. | Publishing both signals and allowing a worker to exit before the queued control message is consumed. | The 1/2/4-worker × 16/64-task loaded shutdown matrix exposed a residual inbox message; after the change it passed five consecutive rounds. | Revisit only if a signal-driven shutdown needs a separate wake transport on a supported backend. |
| 2026-10-15 | Aggregator owned by the runtime, not by a process-global registry | Each `MultiCoreRuntime` starts exactly one plain control-plane sampler thread inside `MultiCoreRuntime::new`, which owns the merged view as a plain local and answers scrape requests over a bounded `std::sync::mpsc` channel. Prometheus text rendering is hand-written in `src/metrics.rs`. | A process-global recorder behind `static mut`/`lazy_static`/`once_cell::sync::`/`std::sync::LazyLock` as the `metrics` + `metrics-exporter-prometheus` crates do; `Arc<Mutex<AggregatedMetrics>>` polled from the data plane; per-request atomic counters; a per-worker HTTP exporter thread. | AGENTS.md MUST NOT #4 forbids all four global spellings and the audit hard-fails them, so the global design is unimplementable here and also wrong: two runtimes in one process would merge into one series set. `./scripts/audit_architecture.sh` reports `RESULT: CLEAN`; `tests/metrics_aggregation.rs` asserts the merged total equals the fold of per-shard series for all 33 exported metrics. | Revisit if two runtimes in one process must be scraped as one series set, or if a lock-free versioned-snapshot publication is needed for scrape latency. — Fired 2026-10-31 (see the 2026-10-31 row): that branch is an *optional improvement*, and this row's pull design is deliberately retained as the fallback if the owner discards it. |
| 2026-10-31 | Metrics control plane becomes loop-boundary single-writer push slots (extends the 2026-10-15 aggregator row; its revisit condition "lock-free versioned-snapshot publication" fired — as an optional improvement branch, not a rejection of the pull design) | Each worker publishes its already-maintained shard-local `CoreMetrics` fields into its own `CachePadded` single-writer slot at the existing event-loop boundary (the same place as `publish_ready_hint`, same cache-padding precedent), as a seqlock-style versioned snapshot: writer stores seq odd (`Relaxed`) then the 33 fields (`Relaxed`) then seq even (`Release`); reader Acquire-loads seq, Relaxed-loads fields, issues an Acquire fence, re-loads seq, retries up to 8 times, then falls back to individually-true values (every field is an aligned atomic, so even fallback values are real observations). Scrapes (`metrics_view`/`metrics_refresh`/`metrics_snapshot`) read the slots directly on the calling thread and the merged total is the fold of the per-shard slot values. Deleted entirely: the `miniss-metrics` aggregator thread, the periodic 1 Hz pass, the `CollectMetrics` message and its per-pass mpsc replies, and the sampler's admission-ticket sharing with spawn; the example's env-gated logger thread remains (embedder-side cadence) and now reads the same slots. | **Nothing** — recorded explicitly: the 2026-10-15 PULL + dedicated-thread design is *not* rejected; the probe already showed default-cadence interference below measurement resolution, so it stays the fallback if the owner discards this branch. Also skipped: the scrape-only intermediate form (probe option 1, which merely halves the periodic traffic) in favour of the full push form, and CPU pinning (probe option 3, rejected as theft-localization, not a fix). | Mechanism: `docs/review/metrics-interference-2026-10-31.md` (default-cadence sampler CPU 0 ticks on both threads, three-config rps median spread 0.6%, B-gear back-derivation of 0.37-0.45 ms control-plane CPU per pass) plus the owner's structural standard: every control-thread-initiated wakeup costs a context switch plus branch-predictor/cache pollution per worker per pass, while the push form rides wakeups that were already happening, so under load it adds zero extra switches. This branch's own measurements (orb 7 vCPU, 7 workers, ka32 `-t2 -c32 -d10s`, `MINISS_METRICS_INTERVAL_MS=1000`, io_uring, order-interleaved): steady-state thread inventory 10 → 9 with the env logger set (7 workers + example logger + main; without the env var exactly 8), verified per-thread from `/proc/<pid>/task/*/comm`; 6-round rps medians before 328,044 vs after 319,980 (−2.4%, per-round paired diffs −10.4%…+8.5% with unfixed sign, far inside this host's noise band; several rounds on both sides had multi-ms p99 outliers — no dose response); worker nonvoluntary context switches statistically unresolvable today (round medians ≈21k/10s on both sides, spread 4k–90k; one clean warm pair measured 53,874 → 34,551, direction down, one pair is not a verdict); sampler-thread CPU 0.00% on both sides. `cargo test --lib` under io_uring: before 180 passed / 3 failed vs after 182 passed / 3 failed — identical failure set (the pre-existing `io::uring::multishot_recv_tests` defects at base 4f3caef, not this branch's domain). New tests: concurrent scrape-under-load consistency (fold == total, per-shard counter monotonicity, spawned ≥ completed at a turn boundary), steady-state thread inventory (runtime thread registry exact, Linux `/proc` name cross-check cfg-gated), and seqlock coherence / torn-fallback / concurrent-writer unit tests; `tests/metrics_aggregation.rs` keeps the 33-metric fold invariant green. Architecture audit: no new locks, no SeqCst, no unsafe, no runtime creation after startup; publication is a plain copy of counters between loop turns — outside the request path (AGENTS.md MUST #6), aggregation entirely on the scraping thread. Follow-up amendment (same branch, owner directive "把限额加上……可以拉到10s或者更长"): loop-boundary publication is rate-limited by `MINISS_METRICS_PUBLISH_MIN_MS` (default 10000 ms, 0 = every turn, invalid → default) — safe because every published snapshot carries cumulative monotonic counters since process start, so staleness costs freshness, never truth, and the worker's final publication at shutdown always runs regardless of the interval. | Overturn: the owner discards this branch → revert to the 2026-10-15 pull + dedicated-thread form, which the probe shows already meets the owner's bar. Also revisit if a shard's publication stalls: a frozen slot reports the last published values without any error, so liveness detection must never be derived from slot freshness. |
| 2026-10-15 | Shard-local group commit for file flushes | `Op::Fsync`/`Op::Fdatasync` join a per-shard `FlushGroup` keyed by `(st_dev, st_ino)`; groups close at the owner-thread event-loop boundary (`drain`/`park`) and cost one pool syscall. Each waiter receives its own completion kind after that syscall returns. | Grouping by descriptor number (fd reuse would hand a caller durability for a foreign file); a global flush table or a cross-core coordinator; inline `fsync` on the runtime thread; issuing the syscall in `submit` (nothing could ever join). | Six backend-level tests count the issued syscalls (`same_file_flushes_in_one_shard_cost_one_syscall`: 16 requests, 1 syscall) with no timing dependency; mixed-strength, late-join, different-file and same-inode-two-fd cases covered; `cargo test --tests --examples` (46 binaries), strict clippy, arch audit and unsafe-safety audit pass on macOS/kqueue. No shared state, lock, atomic or cross-core traffic added: `flush_groups` is an `UnsafeCell<Vec<_>>` owned by the shard's `MioBackend`, counters are `Cell<u64>`. | Revisit if a file's write path can bypass the thread pool (then the "flush happens after the write" argument needs its own proof), or if shutdown must wait for in-flight pool flushes, which it does not today. |
| 2026-10-15 | Owner-published ready depth as the spawn-selection signal | Each worker stores its ready-queue depth once per event-loop turn into a single-writer `AtomicUsize`; `select_spawn_core` sums that with the live inbox depth and keeps the round-robin cursor as the tie-break. It is advisory only — admission, shutdown, and ownership never read it. | A shared load table behind a lock, `Arc<Mutex<Vec<usize>>>`, `Arc-swap` broadcast, sampling the ready queue from the submitting thread, or routing new work through a global queue. | Exact-count regression: pinning 32 self-re-arming tasks to shard 0 then bursting 8 spawns gives `[0, 8]`; the same test gives `[4, 4]` once the published depth is removed from the score. Single-shard and `spawn_on` pinning unchanged. `cargo test --tests --examples`: 246 passed, 0 failed; audit, clippy, and unsafe-safety gates CLEAN. No throughput or latency claim: no same-host baseline exists in `bench/results`. | Revisit if spawn bursts still pile onto one shard, if the per-turn publication shows up in a profile, or if shards exceed the ~16 the O(num_cores) scan is tuned for. — Evidence note 2026-11-08: the exact-count regression (`spawn_routes_around_the_shard_that_already_holds_runnable_work`) went with the cross-core task-shipping retirement; `select_spawn_core` now serves only `spawn_detached` and its live hint-routing surface is covered by pure-function tests only (`least_loaded_core_*`). |
| 2026-10-16 | Borrowed write path is readiness-driven (arm POLLOUT), not copy-and-queue | `poll_write` / `poll_write_vectored` arm POLLOUT on EAGAIN and retry the synchronous `write(2)` / `writev(2)` on wakeup, mirroring `poll_read` / `poll_read_vectored`; delete `Op::Write` and `AsyncTcpStream::write_token`, which each lose their only constructor/user, and collapse `PendingOp::Write{op,data}` to `PendingOp::WriteRent{data}`. Keep `write_buffers` / `Op::WriteVectored` for symmetry with `Op::ReadVectored`, which is likewise production-dead and retained as a tested backend primitive. | Copying the caller's slice into an owned `Buffer` and queueing `Op::Write` / `Op::WriteVectored` (`Buffer::from_slice` on every blocked write); a size-dependent branch that copies below a crossover; and deleting `write_buffers` + `Op::WriteVectored` + the write-side iovec machinery in this same change. | `poll_read` (`src/net.rs:557-560`) and `poll_read_vectored` were **already** arm and give the same reason — a queued op can outlive the caller's buffer — so only the write side was the straggler; `src/http.rs:382` sends **every** HTTP response through `write_all_slices`, so both entry points matter; measured crossover 8–9 KB (`Buffer::from_slice` reaches ~130 ns, one syscall, at N≈8–9 KB; unbounded loss above); new deterministic test `linux_uring_poll_write_blocks_on_readiness_until_the_peer_drains` (4 KiB `SO_SNDBUF`/`SO_RCVBUF`, 64 KiB payload) asserts Pending, then still-Pending before the drain (no spin), then full delivery, and `linux_uring_delayed_submit_writev_survives_relocation_pressure` still passes; Linux `just check` 264 passed / 0 failed plus strict clippy (`--all-targets --all-features`), arch-audit and unsafe-safety CLEAN, macOS the same. **Recorded cost:** io_uring's `Op::WriteVectored` (queued writev SQE + boxed-iovec relocation) now has no test coverage, because the writev regression no longer constructs it and `UringBackend` is not exported for a direct-submit test; its only constructor `write_buffers` has 0 callers repo-wide and is slated for deletion. | Revert to a size-dependent shape if a real workload is dominated by blocking borrowed writes of >8 KB per connection and the retried `write(2)` costs more than `Buffer::from_slice`. |
| 2026-10-16 | UDP gets a symmetric rent send, and mio stops deep-copying the datagram | Add `AsyncUdpSocket::send_to_rent<T: RentBuffer>(data, target) -> io::Result<(usize, T)>` as the send-side mirror of `recv_from_rent`; `send_to` becomes its thin wrapper (one path, one place to be correct). In the mio backend, `Op::UdpSend` completion moves the buffer into `CompletionKind::UdpSend` instead of `data.clone()`. | Leaving `send_to` as the only UDP send (UDP recv had both `recv_from` and `recv_from_rent`, so the two directions disagreed); tolerating a full payload deep copy on every mio UDP send; folding an inline `sendto(2)` fast path, or a rent variant of the blocking file write, into this change. | UDP recv already had `recv_from` + `recv_from_rent` while send had only `send_to`. `Buffer::clone` deep-copies the payload (`src/buffer.rs:229-235`), and mio cloned on completion (`src/io/mio_poll.rs:1222`) although the buffer is **owned** on that execute path — only the submit path borrows it, via `*fd` — while io_uring already moved it (`PendingOp::UdpSend { data, .. }`). The same protocol therefore behaved differently per backend. Evidence: new `tests/udp_async_tests.rs::test_udp_send_to_rent_returns_the_same_allocation` asserts pointer identity, **fails on the un-fixed mio backend** (two allocations 16 bytes apart) and passes after; `udp_async_tests` 7/7 on macOS/kqueue and on Linux/io_uring; clippy `-D warnings` and arch/unsafe audits clean on both. Bench-smoke did **not** pass against the recorded same-host `main` c4f46a4 baseline: 1 pass in 7 attempts. That gate is a single 5-second sample and this host is bimodal — the *unchanged* baseline binary measures 275k–397k rps across runs, and one candidate sample reported `p99_ratio` 16.9. Matched 30-second interleaved A/B (2 rounds, same host and boot) shows no regression: baseline 378.2k vs candidate 405.1k rps, p99 108/99 µs vs 99/93 µs. Independently, the diff is unreachable from the bench binary on this host: `src/io/mio_poll.rs` is not compiled under `io_uring` (the kernel selects it), and `send_to_rent`'s only callers are `send_to` (UDP) and its test, while `examples/http_echo.rs` has no UDP at all. Known semantics, unchanged from the other rent ops: a queued op that completes with an error drops the buffer with the op. | Overturn if UDP send hits EAGAIN often enough under load that dropping the buffer on error becomes a real cost; then the error path must carry the buffer back, which needs a new completion shape. |
| 2026-10-16 | Off-shard I/O ownership is repaired by handing the cancellation back to the owning shard, and drain selection follows the backend, not the OS | `MinissUdpSocket` / `MinissUdpPoller` capture the owning shard's inbox handle (`CoreHandle`, installed in TLS by the worker) when they claim ownership, and when the last reference is dropped from another thread they post `CoreMessage::CancelIoToken` to that shard instead of silently skipping the cancel. Separately, `process_io_completions` selects the fused CQE path by `io_backend = "io_uring"` rather than `target_os = "linux"`, and the portable path recognises the runtime's own parking poll (mirroring `src/io/uring.rs:429-436`) so `clear_wakeup_poll` also runs on the mio backend. | Leaving the owner check as `current_core_id() == Some(owner_core)` and accepting a leaked op; drain-side dead-fd detection with one `fcntl(F_GETFD)` per live op per drain (rejected: hot-path syscall cost grows with in-flight ops); gating the wakeup-poll machinery off on epoll (rejected: the Linux sleep gate parks expecting the eventfd registration to wake it); a process-global runtime lookup instead of a per-shard handle (`GLOBAL_RUNTIME` is only set by `init_runtime`, not by `MultiCoreRuntime::new`). | The mio backend implements neither `drain_completions_fused` nor `drain_completions_into`, so on Linux the `target_os = "linux"` fused path's trait default `(0, false, 0)` meant **no completion was ever consumed** on epoll — the direct cause of the whole epoll lib suite hanging in 4-5 of 6 runs. After the change the epoll suite completes: 2/8 clean `124 passed`, 6/8 `123 passed; 1 failed`, and the target test goes from 0/20-with-hangs to 3/20 pass with 0 hangs; io_uring is unchanged (4/5 clean `125 passed`, the 1 rc=124 being the separate multicore spawn stall). The single remaining failure is a pre-existing race in the test body: the untouched baseline `c4f46a4` also fails it 0/20 when run standalone on macOS, recorded in `docs/review/runtime-safety-findings.md` #41 with no timeout raised and no test skipped. No shared state, lock, atomic or cross-core traffic is added to the data plane: `CoreHandle` is a bounded-inbox sender plus a thread handle held by I/O resources that are already `Send`, and the new message is handled in `process_messages`. | Overturn if a per-shard cancellation mailbox consumed by the drain proves cheaper than the message round-trip and is required to make off-shard retirement observable inside a busy task loop, or if a backend changes its parking-poll completion contract, in which case the `io_backend`-keyed selection needs re-deriving. |
| 2026-10-17 | Linux below 6.12 falls back to the epoll backend instead of failing the build, and `MINISS_IO_BACKEND` makes every backend buildable | `build.rs` gains a `Backend` enum: the kernel probe selects `io_uring` at 6.12+ and `epoll` below it or when the probe fails, and `MINISS_IO_BACKEND={io_uring|epoll|kqueue}` overrides the probe, panicking on an unknown value or one invalid for the target OS. `docs/DESIGN.md:83` already promised "Linux 无法使用 io_uring 时回退 epoll", so the hard `panic!` at `build.rs:86` was the document's own contradiction. | Keeping the hard `panic!` (old kernels could not build the runtime at all, although `docs/DESIGN.md:82` lists the 6.12 features as a performance baseline to be enabled after a runtime probe, not a build requirement); failing the build when the probe itself fails; letting an override name a backend the target OS does not have; leaving `io_backend = "epoll"` uncompilable on Linux — its live branches at `src/cpu.rs:57`, `src/cpu.rs:74`, `src/multicore.rs:1752` and `tests/fallback_buffer_init.rs:7` had never been seen by any compiler. | Probe verified by reading the cfgs rustc received: default on this 7.2 kernel → `--cfg has_io_uring --cfg 'io_backend="io_uring"'`; `MINISS_IO_BACKEND=epoll` → `--cfg 'io_backend="epoll"'` with no `has_io_uring`; `bogus` → "unknown MINISS_IO_BACKEND=bogus"; `kqueue` on Linux → "macOS-only"; switching backends needs no `cargo clean`, and a third no-op invocation is correctly judged fresh. The <6.12 branch is unreachable on a 7.2 host, so it was walked for real with a `PATH` shim that fakes only `uname -r` and delegates every other call to `/usr/bin/uname`: `5.15.0-fake` → epoll, `6.12.0-fake` → io_uring, `garbage` → epoll. `MINISS_IO_BACKEND=epoll` is clean under `cargo clippy --all-targets --all-features -- -D warnings` and gives `cargo test --lib` **124 passed; 0 failed** in 1.3 s, so the previously-uncompiled backend has no warnings and no failures either. This card waited on `e77bd70` deliberately: before it epoll consumed no completion at all, so falling back to it would have been worse than the old build error (`docs/review/runtime-safety-findings.md` #41, #42). Gate on this commit: `just check` 265 passed / 0 failed (including `tests/multicore_tests.rs`, no hang), `arch-audit` CLEAN, `unsafe-audit` CLEAN, `diff-audit` GREEN. On a 6.12+ host the change emits exactly the same two cfgs as before, so it cannot move the artifact the smoke benchmark measures; the benchmark was therefore re-measured rather than waved through. The previously recorded 1-core same-host baseline had been collected while the leaked worker in findings #42 held a core (165,764 rps); on an idle VM it is 289,730 / 285,066 / 292,485 rps, median 289,730. Order-swapped, 10 s interleaved A/B (n=3): baseline median 286,730 rps vs candidate 279,517 (−2.5%, inside the 5% band), p99 medians 234 vs 262 µs but overlapping samples (candidate 195–286 µs, baseline 204–303 µs). `just bench-smoke` against the clean baseline then passed 3/3, yet the same candidate binary measured 253k, 276k, 279k and 427k rps across this session, so the 5 s smoke is roughly a ±40% instrument on this host and cannot support a ±5% claim by itself. | Revisit if io_uring's feature floor moves again, or if the epoll fallback cannot serve a real old-kernel workload, in which case the honest answer is a clear error plus a documented replacement path. Any future Linux regression claim must come from 10 s interleaved runs on an idle VM, not a single 5 s smoke. |
| 2026-10-17 | The TCP write side keeps four entry points instead of six: the queued-vectored write and `write_buffers` are deleted, `write_all_slices` moves into `src/http.rs`, and `write_static_all` becomes `write_all_static` | Delete `AsyncTcpStream::write_buffers` together with `Op::WriteVectored`, `PendingOp::WriteVectored`, `CompletionKind::WriteVectored` and both backends' iovec construction/requeue machinery; move `write_all_slices` to `src/http.rs` as a private free function beside its only caller `send_response`; rename `write_static_all` to `write_all_static` in `src/net.rs` and both examples; add a buffer-ownership table to `AsyncTcpStream`'s doc comment. | Keeping a writev shape that has neither a caller nor coverage; keeping `write_all_slices` on the generic stream, where "write a head, then a body" is a response detail rather than a stream capability; the name `write_static_all`, which puts the implementation detail ("the data is `'static`") into the name instead of matching `write_all` / `write_all_slices`; deleting `Op::ReadVectored`. | `write_buffers` had 0 callers repo-wide, and since `d4ad1f7` `Op::WriteVectored` had 0 test constructors — the 2026-10-16 row kept them "for symmetry" and recorded that cost explicitly, which is exactly what this card spends. `Op::ReadVectored` is kept because `tests/fallback_buffer_init.rs` covers it on the mio backend, so removing it is a separate decision. `tests/vectored_io.rs` drives the trait's `poll_write_vectored`, not the op, so no test needed changing; `tests/integration_http.rs` and the hyper suites exercise the moved `send_response` path. `src/io/mio_poll.rs` is not compiled under io_uring, so its half was built and tested separately with `MINISS_IO_BACKEND=epoll` (the override added in the previous row) — the only way that code gets a compiler at all on a 6.12+ host. Net: 157 lines removed from the API surface (7 files, +82/−239) with the borrowed, rent and `'static` shapes intact. On the benchmark: the code the smoke binary executes is unchanged by this diff — `send_response` still reaches the same `poll_write` / `poll_write_vectored`, and the only difference in `examples/http_echo.rs` is a method rename — so this card can make no throughput claim and none is implied by `just check` passing. The `just check` leg of this card's first gate attempt did **not** complete: `tests/vectored_io.rs::linux_uring_delayed_submit_writev_survives_relocation_pressure` hangs on this host (6 of 11 standalone runs), and a control that stashes every source change of this card still hangs 6 times in 10 runs — the same rate — so the stall is a pre-existing readiness-registration/close defect, not this card's, recorded as `docs/review/runtime-safety-findings.md` #43 and tracked by `tasks/vectored-writev-armed-registration-fd-leak.yaml`. No timeout was raised, no test was skipped, and the gate was re-run rather than relaxed. | Revisit if a real caller needs one queued writev over several owned `Buffer`s; then it returns with a caller and coverage, not as symmetry. |
| 2026-10-17 | The epoll pending-op defect closes at the drain-path fix, with no drain-side cancellation channel, and the Linux measurements taken while a worker busy-spun are marked rather than re-derived | Fix: select the completion drain path by `io_backend`, and hand an off-shard cancellation back to the owning shard (`e77bd70`). Residual: `quic::tests::dropping_owner_socket_drains_pending_receive` races on its own construction. Decision: do **not** add (B) drain-side `fcntl(F_GETFD)` dead-fd probing, or (C) a per-shard cancellation mailbox consumed by the drain — the product path retires an off-shard drop on the owner's next `process_messages` turn, and only the test demands visibility inside a window that deliberately does not run the message loop. | (B): one hot-path syscall per live op per drain, plus a second completion source beside events. (C): a new cross-thread per-shard structure for a test-only requirement. Also rejected: raising a timeout, skipping the test, or rewriting the test to make the suite green. | On an idle VM — after killing the 19 h leaked process in `docs/review/runtime-safety-findings.md` #42, whose `miniss-core-0` thread had busy-spun ~18 CPU-hours — the epoll lib suite ran 20× with **0 hangs**, 5× `124 passed`, 14× `123 passed; 1 failed` on exactly the racy test, and 1× that plus `accept_ownership_tests::accepted_descriptor_closes_when_completion_is_dropped`; every run took 1.26–1.30 s, sampled per-thread CPU never exceeded 50%, and `tokio_compat_tests` passed 5/5 in 0.02 s where it had spun for 2 m 43 s. The earlier counts (4-5 hangs in 6; 3/20 standalone) were taken with that core stolen, and the `main` `c4f46a4` rps spread of 275k–397k cited in the UDP rent-send row comes from the same window. | Revisit (C) only if a real, non-test workload needs an external cancellation observed inside a busy loop, and then with that workload's measurement. Re-derive any Linux timing claim on an idle VM before using it as regression evidence. |
| 2026-10-17 | Every readiness wait collapses onto one shard-local core, and `HyperWrite::poll_shutdown` delegates to the borrowed `poll_close` | Add private free fn `poll_readiness(state: &CpuIoState, fd, descriptor, cx, events, slot: &mut Option<IoToken>, attempt: impl FnOnce() -> io::Result<usize>)` in `src/net.rs`; the five hand-copied arm/retry bodies (`AsyncRead::poll_read`, `AsyncRead::poll_read_vectored`, `HyperRead::poll_read` with the post-success `buf.advance(n)`, `AsyncWrite::poll_write`, `AsyncWrite::poll_write_vectored`) become one core plus a per-direction `fd`/`descriptor`/`events`/token-slot line; `HyperWrite::poll_shutdown` becomes `AsyncWrite::poll_close(self, cx)`, matching the four sibling methods already written that way in the same impl. | Five copies of the same arm-the-registration/retry-the-syscall block; hard-coding the direction into the core instead of passing `events` + the token slot; duplicating `HyperRead`'s copy-into-`Buffer` semantics in the core; leaving `HyperWrite::poll_shutdown` as a fourth style of the same operation; and changing the abandon path's lease behaviour inside this card, which declares no behaviour change — that fix lands separately on `tasks/vectored-writev-armed-registration-fd-leak.yaml`. | The core needs only `&CpuIoState` (`with_io_state` hands out exactly that): `clear_slot`, `submit_with_descriptor` and `store_waker_and_pending_task` all take `&self`, so the sketch's `&mut IoState` was wrong and no interior-mutability dance is needed. Direction is data, not code: `POLLIN` + `readiness_token` for reads, `POLLOUT` + `pollout_token` for writes. Five SAFETY comments collapse to two, both rewritten from the code at that site to say *why* they hold (the token was submitted on this shard; the core is the single place it leaves `slot`, always before a replacement registration; the waker association is shard-local) instead of the old "Single-threaded access". `src/net.rs` net −74 (+121/−195). Clippy clean under `--all-targets -- -D warnings` on io_uring, on `MINISS_IO_BACKEND=epoll` (the only way that backend is ever compiled on a 6.12+ host) and on macOS/kqueue. `just check` on io_uring: attempt 1 failed on the unrelated racy `quic::tests::dropping_owner_socket_drains_pending_receive` (#41) and attempt 2 was a clean pass; macOS `just check` passed; the epoll `just check` attempt died in `tokio_compat_tests::test_tokio_futures_interop`, the plain core-starvation symptom of #42 when the host is busy, not a failure of this diff. | Revisit if one direction's readiness semantics genuinely diverge from the others (different edge/oneshot handling or a different error mapping), in which case the core splits again rather than growing a `match` on direction. |
| 2026-10-17 | A readiness registration abandoned by a completed future is retired by the driver before `block_on` returns; lease lifetime stays completion-scoped | `Runtime::block_on` calls `retire_abandoned_registrations` in its `Poll::Ready` arm (`src/executor.rs`): flush, drain, and exit as soon as `pending_operation_count() == 0`, with at most `RETIRE_TURNS = 3` turns and a bounded `park(park_timeout)` only when a turn drains nothing while the shard still owes work. The two identical drain-and-deliver blocks already inside `block_on` move into one `drain_and_deliver` helper rather than being copied a third time. | Four alternatives, each rejected on a stated ground: (a) make `DescriptorLease` hold its own `dup(2)` descriptor — one extra syscall on every arm of the blocking read/write path, which is the common path; (b) make readiness registrations carry no lease, or make every lease submission-scoped instead of completion-scoped — the kernel takes a `struct file` reference at submission, not an fd, so this is a new lifetime rule for *all* operations, a far larger decision than the measured defect; (c) give `Drop`/the token take a synchronous cancel-and-reap path — a kernel entry plus CQ reclamation inside `drop`; (d) replace the retry path's `clear_slot` with `cancel_and_discard` — in this backend a lease is released only by a terminal CQE, and `UringBackend::cancel` (`src/io/uring.rs:1401-1434`) only enqueues an `AsyncCancel` SQE, as its own comment records. Also rejected: raising `park_timeout`, relaxing, skipping or ignoring the test, and editing the test's peer, which is right to wait for EOF; and turning the control-plane wrapper into a data-plane driver. | The cause was measured, not inferred: a temporary probe (descriptor `Arc::strong_count` at `Drop for AsyncTcpStream`, one line per arm, one per `release_descriptor_lease`; all removed before the commit) gave the exact invariant `refs at drop = 1 + (arms - leases released)` over 6 standalone runs on an idle VM. The 5 hanging runs reported `refs=2` with `arms/takes/releases` 193/193/192, 61/61/60, 63/63/62, 135/135/134, 125/125/124; the one passing run reported `refs=1` with 236/236/236 — one lease, always the last arm's, outliving the stream, so `close(2)` is never issued and the peer's EOF read cannot return. After the fix the same probe gives 6/6 `rc=0` and `releases = takes` every time (273/273/273, 257/257/257, 243/243/243, 160/160/160, 263/263/263, 249/249/249), i.e. no lease is left behind; then the card's acceptance: **30 consecutive `--test-threads=1 --exact` runs, 0 hangs** (0–1 s each) plus 3 full `vectored_io` binary runs clean in ~3 s. The card's own warning that "the worker loop and the shutdown path also stop armed" is refuted by the data plane's code: the worker loop drains continuously without parking between a task's poll and the next completion, and escalated shutdown already calls `cancel_all()`, flushes, then parks and re-drains until `pending_operation_count() == 0` (`src/multicore.rs:836-844`), with the ordinary drain exit gated on the same counter (`:937`, `:1000`) — the data plane was already retiring to quiescence, and only the compat wrapper returned without that step. No shared state, lock or atomic is added: the retire pass runs on the owning thread inside the existing `block_on`, and the `pending_operation_count() == 0` exit makes a `block_on` with no I/O pay one `cq.sync` and no park. Recorded residual: a registration whose completion never arrives (an armed read poll on a socket that never becomes readable, abandoned by the completed future) still holds its lease until the runtime itself is dropped, which is where every lease is released. | Overturn if a real workload abandons never-completing registrations repeatedly within one runtime's life and the leases accumulate; then take alternative (a) or (b) with that workload's measurement, rather than widening the driver's exit path. The io_uring `just check` leg of this gate reached `multicore::tests::test_runtime_creation` with every preceding lib test green and then hit the pre-existing multicore shutdown stall (live capture in `docs/review/runtime-safety-findings.md` #40), so the whole-suite evidence for this commit is the macOS/kqueue run; the retire pass itself was verified on io_uring by the acceptance loop above. |

| 2026-10-17 | File writes gain the rent shape, with backend-specific buffer identity stated honestly | Add `CompletionKind::WriteFile { bytes_written, data }`; implement `AsyncFile::write_rent_at<T: RentBuffer>(offset, data) -> io::Result<(usize, T)>`; make borrowed `write_at` a thin wrapper. io_uring returns the submitted allocation, while the mio thread-pool handoff returns its owned copy. | Leaving file writes borrowed-only; bundling `read_rent_at` into this change; adding a second completion variant; reworking the mio blocking handoff merely to preserve pointer identity; or promising that mio returns the caller's exact allocation. | The old `write_at` copied the borrowed slice into a `Buffer`, and mio copied again to hand the payload to its blocking pool. New tests verify the offset, bytes written, returned-buffer reuse, and read-back through a separate read-only handle (since `create` is O_WRONLY); io_uring additionally verifies pointer identity. `async_file_tests` passes on io_uring and macOS/kqueue; Linux epoll compilation and the full gates are recorded with the task. No io_uring payload allocation was added; mio retains the pool's already-required copy through completion. | Revert `WriteFile`'s returned buffer if measured mio peak memory doubles because both write and returned buffers remain live, or if the added field materially increases uring slab occupancy; then keep rent writes limited to TCP/UDP until file handoff is redesigned. |
| 2026-10-17 | A draining shard's own parking poll is retired in the same turn as the drain-exit check, and worker exit is observed through a bounded wait that reports instead of blocking (finding #40) | In `src/multicore.rs`: (1) a shard with `draining` set no longer arms a fresh wakeup poll before parking; (2) `cancel_wakeup_poll` becomes `retire_wakeup_poll`, which asks the kernel to cancel and then pumps the ring for a bounded window through a new `reap_pending_operations` (8 × `park(1ms)` — the shape the escalated `force_shutdown` teardown already used and now shares), leaving the poll's token installed so the drain's own wakeup branch retires the slot; (3) `join` and `Drop` wait for the `core_exited` acknowledgements through one bounded helper (10 s graceful, then `force_shutdown` plus a second 10 s window) and report the still-running core ids; the `core_exited` ack is published by a new `CoreExitGuard` drop guard so early start-up errors and panics are visible to that wait instead of looking like a stuck worker. | All three suspicions in the card (cross-core spawn delivery, a lost wakeup landing in `futex_wait`, test-lock interference); making `pending_operation_count` skip the shard's own poll; adding a uring-side synchronous discard primitive; removing the parking poll entirely; raising `park_timeout`, skipping or ignoring the test, or rewriting the test. | Cause measured by a second live capture, not inferred: main thread in `MultiCoreRuntime::join` (`src/multicore.rs:2562`) while `miniss-core-0` ran at 99.5% of a core **inside the post-park exit predicate** — `CpuCore::run` to `pending_operation_count()` (`src/io/uring.rs:1377`) at `src/multicore.rs:1000`. `arm_wakeup_poll` (`:760`) submits a PollAdd on the shard's wakeup eventfd, which is an ordinary `pending_ops` entry counted at `src/io/uring.rs:1380`, so an armed poll that has not completed reads as one pending operation indefinitely; `cancel` only enqueues an `AsyncCancel` SQE (`src/io/uring.rs:1401`), so the slot leaves `pending_ops` only once its terminal CQE is drained, and the loop re-armed a fresh poll at `:958` unconditionally — every iteration cancelled one poll and armed another, so no iteration could ever be quiescent. Both CPU profiles are this one loop: 99.5% when the just-cancelled poll's `-ECANCELED` CQE is already ready, so `park` returns `ring.completion().len()` without sleeping, and about 10% when no CQE is ready (one 100 µs park-timeout round per iteration, the earlier 22.6 s of CPU over a 3 m 36 s stall). This also explains the intermittency and the no-I/O corpus: an idle runtime parks, hence arms, and it only quiesces when the shutdown notification happens to land while it is in the park, because `CoreWakeup::notify` writes the eventfd only when the sleep gate reports sleeping (`:209`). Acceptance: **50/50** consecutive full runs of `tests/multicore_tests` under `--test-threads=1`, each bounded at 120 s, 0.59 s per run — against a rate of 2 stalls per 20 runs before; **3/3** consecutive clean `just check` runs on io_uring (39 s / 26 s / 26 s), including `multicore::tests::test_runtime_creation` and `metrics_aggregator_does_not_extend_runtime_lifetime`, the repeated stall sites; a new `parked_shards_shut_down_and_join` regression test asserts each shard is parked (`CoreWakeup::is_sleeping`) before 16 shutdown+join cycles; `just check` is also green on macOS/kqueue, `just arch-audit` is CLEAN, clippy is clean on io_uring and on `MINISS_IO_BACKEND=epoll`. No timeout was raised and no test was skipped, ignored or deleted. This also unblocks the io_uring `just check` legs of the earlier rows in this batch, which each reached the same stall with every preceding test green. No shared state, lock, atomic, runtime creation or cross-core traffic is added: the reap runs on the owning worker thread and `CoreExitGuard` stores the existing per-core exit flag. | Revisit if a legitimate shutdown can exceed the 10 s window — then the bound becomes a configuration value with that workload's measurement instead of a constant. Revisit the no-arm-while-draining rule if a draining park must be interruptible for latency rather than correctness; the park timeout still bounds message latency today, and admission is already closed when `draining` is set. |

| 2026-10-18 | Fix nine review findings with backend-aware retirement, compatible TLS defaults, and local regression checks | Replace stale readiness registrations before re-poll; give QUIC a bounded owner-shard retirement lane with explicit backpressure; report metrics sampling failures in the retained view and emit Prometheus-valid series names; roll back workers on sampler startup failure; restore Rustls safe TLS 1.2/1.3 defaults and bound client test waits; source README data from its canonical matrix; keep optional documentation and Prometheus checks as local commands, not new GitHub Actions jobs. | Dropping cancellation when the ordinary inbox fills; unbounded queues or blocking sends; retaining invalid exposition names for old scrape compatibility; TLS-1.3-only default; raising existing test deadlines; copying benchmark data without checking its source; treating io_uring-only validation as evidence for Linux epoll. | The TLS 1.2-only test failed before the fix with `Tls12NotOfferedOrEnabled`; after the fixes, full-feature tests pass on OrbStack io_uring (132 library tests), Linux epoll (131), and macOS/kqueue (127). `promtool v3.5.0` accepts a live `/metrics` scrape; README matrix/link audit, architecture audit and unsafe audit are clean. The run avoids the previously declined end-to-end A/B. Details and the remaining mio risk gaps are in `tasks/review-nine-findings.yaml` and `docs/review/validation-pipeline-gaps-2026-10.md`. | Revisit the retirement capacity only with evidence that 4096 outstanding reservations causes real backpressure; version exported metric names if a future breaking scrape migration is required; reconsider default TLS versions only under an explicit security policy. The four additional mio lifecycle risks in the validation-gaps note remain separate work. |

| 2026-10-18 | Mio file I/O and readiness lifecycle correctness | Use `FileExt::read_at`/`write_at`; count accepted file and flush completions until owner drain; let workers hold shared descriptor leases; reuse operation slots only with monotonically unique mio tokens and active-token lookup; propagate UDP registration errors through common cleanup. | `dup`+`seek`; background work relying only on a backend-owned raw fd; monotonically growing slot vectors; recycling mio event-token values; logging UDP registration failure while returning a pending op. | macOS/kqueue `just check` passed; OrbStack Ubuntu, existing shared source mount, forced-epoll `just check` passed; focused mio tests 20/20 on both. `cargo check --lib`, targeted rustfmt, `just docs-audit`, and `git diff --check` passed. `just arch-audit` and `just unsafe-audit` both report CLEAN after the owner-thread `UnsafeCell` accesses received immediate safety comments. Audit: `blocking_operations: Cell<usize>`, slot tables, free list, and token map remain shard-local and owner-thread-only; `DescriptorLease::lease` shares immutable fd ownership across the existing file pool only; no lock, atomic, runtime creation, or new cross-core message was added. | Revisit if file work is ever moved out of the existing pool/lease lifetime, or if mio token exhaustion needs a non-failing generation scheme; keep the owner-drained pending count and descriptor lease through any shutdown path. |
| 2026-10-18 | Provider-neutral metrics integration with optional Prometheus formatting | Treat `RuntimeMetrics`, `CoreMetricsSnapshot`, and bounded sampling methods as the general integration surface. Document Prometheus text rendering as a convenience adapter; the application owns its endpoint, scrape policy, and monitoring SDK. | Make the core runtime depend on a Prometheus registry/client or introduce a generic exporter plugin/callback abstraction without a second concrete consumer. | README and `docs/METRICS.md` distinguish the snapshot API from `MetricsView::render_prometheus()`; no metrics runtime behavior or dependency changed; `just docs-audit` passed. | Add a specific adapter only when a second real integration requires one; preserve the current Prometheus convenience API for compatibility. |

| 2026-10-23 | Prevent task-key ABA at slot-generation exhaustion | `TaskArena::reserve()` uses checked increment and permanently retires a slot at `u16::MAX`; `insert_external()` accepts only a strictly newer generation after first admission. | Wrapping to generation 1 or relying only on waker deactivation can let a stale queue record or message alias a later occupant. | A standalone client against baseline `2d3e6ce` fails because the exhausted slot is reused; the same client against the fixed source passes. `waker::tests::task_arena_retires_slots_after_generation_exhaustion_without_wrapping` and all six `runtime_safety_models` pass. No shared state, lock, atomic, runtime creation, or cross-core traffic was added. | Revisit only with a wider identity design that preserves stale-key rejection; never permit slot-generation wrap. |
| 2026-10-23 | Make accepted HTTP/socket/Mio operations terminal on cancellation or backend errors | Clear the listener token when an accept waiter is dropped; initiate io_uring connect exactly once; suppress SIGPIPE on stream writes; complete mio re-registration failures with errors and reclaim slot/lease/buffer state; preserve binary HTTP bodies with an 8 MiB cap, require body length to match Content-Length, validate request method/header tokens and controls, and sanitize response framing/status lines. | Reusing cancelled operation tokens, issuing a second connect after `EINPROGRESS`, leaving an unregistered operation pending, sending unvalidated response bytes, or relying on process-global SIGPIPE handling. | Each new HTTP, accept, connect, SIGPIPE, and mio re-arm regression was reproduced against the old implementation before its fix; HTTP isolated tests pass 26/26, mio lifecycle tests pass 22/22, and the full Linux epoll regular/all-feature suites pass. The 1,000-packet stress sender/receiver test now drains concurrently with bounded deadlines and retains the packet assertions. No hot-path shared mutable state or performance claim was added; architecture audit hard-fails none, and its unsafe inventory is limited to the explicit `write_no_sigpipe` syscall wrapper and raw-fd fault-injection tests, each with local `SAFETY` comments or a `# Safety` contract. | Revisit the HTTP body limit only with a deliberate API/config design; revisit backend retirement only with tests that preserve terminal completion and descriptor ownership. |
| 2026-10-23 | Keep exposed configuration and design records tied to the implementation | Wire `CROSS_CPU_CHANNEL_CAPACITY` to the actual 4096-slot inbox and retirement lane; remove unreferenced `CPU_THREAD_TIMEOUT_MS`, `INITIAL_TASK_QUEUE_CAPACITY`, and `MAX_TASKS`; document compile-time backend selection, build-host kernel probing, current task identity, message paths, and backend-specific flush semantics. Make the Linux io_uring safety script explicitly skip on kernels below 6.12 or when epoll is selected. | Leaving public no-op settings with outdated HashMap/timeout/CPU-utilization meanings; describing a nonexistent `Arc<Config>`, `Writev` op, linked fsync chain, or “no lock” guarantee; adding CI or claiming epoll performance. | Repository-wide reference search found no call sites for the removed settings; `CROSS_CPU_CHANNEL_CAPACITY` now drives both runtime capacities. README/docs audit, all-target/all-feature checks, default and forced-epoll regular suites, three Loom models, and the four-core bounded stress suite pass. On Linux 6.1.189 the safety script reports an explicit skip; the io_uring all-target build passes, but runtime io_uring safety is not claimed. | Restore a setting only when it has a defined runtime effect and tests; enable live config updates only with a versioned snapshot path; add no performance or CI claims without evidence. |
| 2026-10-24 | Close late io_uring accept, socket-write signal, and HTTP framing gaps | Keep an accept-discard marker in shard-local `SlotMeta` through terminal cancellation CQE and close any later successful descriptor; end shared metadata borrows before mutating `SlotMeta`; use io_uring `Send` with `MSG_NOSIGNAL` for socket `WriteStatic`/`WriteRent`, probe `SO_TYPE`, and retain `Write` for non-socket descriptors; reject malformed CR/LF prefixes as soon as they are read; require complete CRLF header framing and suppress unsupported response `Transfer-Encoding` rather than emit an unencoded body with `Content-Length`. | Relying on queue cleanup only at cancel time; process-global SIGPIPE disposition; serializing chunked framing without actually encoding chunks; accepting partial heads or bare LF. | Baseline regressions reproduce missing delimiter, bare LF, and conflicting response framing; the simulated late success CQE leaves its descriptor open before the fix; pipe writes fail with `ENOTSOCK` before the non-socket fallback. The streaming bare-LF regression timed out before the fix while the client kept the socket open, then passed after early prefix validation. Afterward HTTP unit tests pass 30/30, the HTTP integration suite passes 11/11, all 14 io_uring unit tests pass, including pipe writes through both write variants and a child with SIGPIPE restored to default confirming both socket write variants return `EPIPE`, and the regular library/integration/example matrix passes with 157 library tests. `cargo check --all-targets --all-features` passes. The architecture scan reports no hard-fail pattern; it notes justified test-only unsafe calls, each locally documented. No shared state, locks, atomics, runtime creation, blocking I/O, or cross-core traffic were added; the write path performs an immediate `SO_TYPE` descriptor query to choose `Send` versus `Write`; no benchmark was run and no performance claim is made. Formatting, Clippy, and the Clippy-backed unsafe-audit gate are partial because stable rustfmt/clippy components are absent and component installation is blocked by the read-only toolchain; the architecture scan reports no hard-fail pattern but lists test-only unsafe in its needs-justification inventory. | Add chunked response support only with a complete encoder and framing regression suite; keep cancellation state owner-local and tied to terminal slot lifecycle. |





## 模板

### YYYY-MM-DD: [决策标题]

**选择了什么：** [最终决策]

**拒绝了什么：** [被否决的替代方案]

**证据：** [数据、分析、或外部参考]

**推翻条件：** [什么情况下该决策需要重新评估]

## 2026-10-29 SQPOLL 从"拒绝"改为"开关保留，未验证"

**选择了什么：** `MINISS_URING_SQPOLL` 保持布尔开关、默认关。定性为"已实现、
未在目标类硬件（几十核 + 100GB 级）验证"，并记录真实约束：每个 SQPOLL ring
占一个专属内核收割线程，ring 数接近核数时性能暴跌；未来在大机器上启用应连
`IORING_SETUP_ATTACH_WQ`（多 ring 共享收割线程池，5.6+，miniss 未实现）一起测。

**拒绝了什么：** 把 SQPOLL 写成"永久拒绝"（原记录口径过强——它不是错误实现，
是交换：内核线程预算换提交侧 syscall 省略）；以及"查资料就默认打开"的路径。

**证据：** OrbStack 800 连接 p99 优于 baseline 但尾延迟不及 monoio/compio；
arXiv 2512.04859：单线程存储 +32%，~30µs 唤醒延迟；DEFER_TASKRUN 同类 flag
在两台内核上一种 setup 失败、一种 -94%，证明资料不能替代同机 A/B。

**推翻条件：** 在 ≥16 核、干净内核机器上，`just bench-uring-flags` 配对 A/B
显示 SQPOLL（含 ATTACH_WQ 共享方案）吞吐/尾延迟同时不劣于 baseline，才考虑
改默认；OrbStack 数据不作为依据。

| 2026-10-29 | Opt-in io_uring multishot receive rides one shared CQE decoder and ring-slot backpressure, never a per-layer copy | `MINISS_URING_BUF_RING=1` registers one provided buffer ring (`IORING_REGISTER_PBUF_RING`, group 1, default 256×4096) per backend through a new shard-local `src/io/buf_ring.rs` (mmap'd `io_uring_buf` entries, `BufRingEntry` tail release-stored by the owner thread); registration failure degrades to feature-off with a warning, mirroring the COOP_TASKRUN fallback. `MINISS_URING_MULTISHOT_RECV=1` switches `AsyncTcpStream::read_rent` to one long-lived `Op::RecvMultishot` arm per connection (`opcode::RecvMulti`: IORING_OP_RECV + IORING_RECV_MULTISHOT + IOSQE_BUFFER_SELECT), served through `CompletionKind::RecvMultishot { buffer_id, data }`. Every drain path (`drain_completions_fused_inline` and `drain_completions_into`) decodes multishot CQEs through ONE `UringBackend::handle_multishot_cqe` helper — the consolidation point for ledger #5 — which copies the ring payload into an owned `Buffer` at drain time, keeps the arm alive on data CQEs, and runs the standard terminal cleanup (slot + lease + metadata) on the final CQE (ret 0 → empty-payload EOF marker; -ENOBUFS/-EAGAIN → transparent net-layer re-arm; other errno → error). Ring buffers are republished only when the consumer pops the result, so the kernel's own BL_EMPTY termination bounds the per-arm queue by the ring count. Flags default OFF; `UringBackend::new_with_options` is the explicit constructor and env is read only in `new()`. | Copying at the net layer with an exposed ring base pointer (would add a two-phase buffer handoff whose failure mode starves the ring); a per-token completion *slot* instead of a FIFO queue (a second CQE would overwrite an undelivered one); republishing at drain time (unbounded result queue behind a slow reader); a readiness-backend silent fallback (mio rejects `Op::RecvMultishot` with a clear `IoError::Other` instead); IOU_PBUF_RING_INC partial consumption (6.14+; classic mode keeps 5.19 compatibility and one-CQE-one-buffer bookkeeping). | Kernel ground truth from torvalds/master `io_uring/net.c`: `io_recv_finish` posts data CQEs with MORE, finishes on ret<=0 / BL_EMPTY (-ENOBUFS) / CQ-post failure (the final CQE may still carry data — handled), and retries -EAGAIN internally, so no user-space spin. Evidence: 10 new tests in `io::uring::multishot_recv_tests` — backend-level (registration state, capability gating, 3-round arm longevity on one slot, EOF marker + slot release, 5-chunk exhaustion into -ENOBUFS with republish-on-pop, cancel republish + termination marker, flags-off single-shot regression) and net-level round-trip/EOF/exhaustion tests run as env-isolation children (the SIGPIPE pattern) with the flags on. All 173 lib tests pass on Orb Linux 7.2.12 (io_uring, `--test-threads=1`) and 158 on macOS/kqueue; integration_http (11) + hyper_http1 (1) pass with flags OFF, and integration_http + hyper_http1 + hyper_http2 + comprehensive_io + runtime_regressions + vectored_io pass with flags ON (exercising the fused drain path under real runtimes); strict clippy `-D warnings` and `cargo fmt --check` clean on both platforms; `MINISS_IO_BACKEND=epoll cargo check --lib` clean. Architecture audit: `buf_ring` (mmap'd ring + data region), `multishot_results` (bounded per-arm FIFO) and the per-stream `Cell<Option<IoToken>>` arm token are all shard-local owner-thread state (same discipline as `pending_ops`/`accept_results`); no shared state, locks, atomics, runtime creation, blocking calls, or cross-core traffic. Known pre-existing flake (unrelated): `io::uring::tests::multishot_accept_cancel_discards_late_success_cqe` fails under parallel full-suite runs on `main` identically (fd-number reuse race), passes single-threaded. | Revisit the one-CQE-per-read model if a protocol needs to drain bursts without per-read future polls; revisit the classic ring mode if 4 KiB buffers waste memory on jumbo-packet workloads (then IOU_PBUF_RING_INC + buffer_size tuning, kernel ≥6.14); revisit the shared group id if a backend-level multiplexing design ever needs per-connection rings. |
| 2026-10-31 | O(1) TaskArena admission via an indexed free structure | Replace the free `VecDeque<u16>` with `free: Vec<u16>` plus `free_pos: Vec<u32>` (slot → index, `u32::MAX` = absent, keeping the sentinel disjoint from real indices at the 65,536-slot bound). `insert_external` evicts the admitted slot with one indexed `swap_remove`; `remove` re-queues guarded by `free_pos` so a duplicate push is structurally impossible; `insert` rejects a key whose slot is still in the free structure (a replayed completed key would otherwise resurrect a task on a slot `reserve` can still hand out). Retire-at-`u16::MAX` and strict-newer-generation external admission (2026-10-23 ABA row) are byte-for-byte unchanged. | The suggested `in_free` bitset guarding the VecDeque: it suppresses duplicate pushes but cannot remove the admitted slot from a VecDeque in O(1), and lazy-deletion variants accumulate one stale entry per admission/completion cycle that only `reserve` cleans — unbounded growth under the pure external-admission churn that is exactly the hot workload. Preserving FIFO handout order: order is not contractual — multicore admission keys come from monotonic per-core counters, `reserve` needs only *a* vacant slot, and the T4 property models assert the generational contract, not order. An intrusive doubly-linked free list: more per-slot state, no gain over one swap_remove. | Pre-fix: 20k spawn storm 104.445–130.760 µs/task vs tokio 0.296–0.528 µs (ratio 201–354x, reproducing the reported 104.6 µs / 175x); macOS `sample`: 670/679 core-thread samples inside `insert_external`. Post-fix: 0.493–0.709 µs/task vs tokio 0.259–0.370 µs (ratio 1.9x, stable across 3 paired runs). Deterministic O(1) proof: a cfg(test) scan counter (every free-structure element examined by any operation reported through `note_scan`) stays ≤ 4 steps per operation across 20,000 interleaved external admissions — the pre-fix scan was ~1.3e9 steps. New adversarial tests: storm scan budget, double-free/stale-replay duplicate suppression, storm-through-generation-exhaustion retire-at-MAX; all 167 lib tests incl. the 64-case property models pass; fmt, strict clippy `--all-targets --all-features -D warnings`, architecture audit (zero new findings), and no-ignored-tests check clean. Memory: +6 bytes/slot shard-local, allocated once at startup; no locks, atomics, runtime creation, blocking calls, or cross-core traffic added. | Revisit only with measured evidence that LIFO slot reuse harms generation-space consumption or locality on a real workload, or if a future contract requires FIFO handout order. Any reintroduced free-structure traversal must report its element count through the test-only `note_scan` counter or `insert_external_storm_admission_is_constant_cost` fails. Gate follow-up (proposed, not implemented): a T5-style spawn-budget assertion in the gate (see runtime-safety-findings #47). |
| 2026-10-31 | io_uring 特性三态运行时开关：一张表驱动的内核约束决议 + 结构化 setup 错误 | 每个已实现的 io_uring setup 特性一个 `MINISS_URING_<FEATURE>=auto|on|off` 运行时开关（COOP_TASKRUN/DEFER_TASKRUN/SINGLE_ISSUER/SQPOLL/MULTISHOT_RECV，buf_ring 作为 multishot 的不可拆分对自动提升；遗留拼写 `=1`/`=0`、`MINISS_URING_NO_COOP_TASKRUN`、`MINISS_URING_BUF_RING` 全部保留）。`src/io/uring_features.rs` 的 `resolve_uring_flags(request)` 是唯一决议函数，由 `CONSTRAINT_TABLE` 驱动（判定优先级=声明顺序）：显式 on+显式 on 跨内核拒绝对 → 结构化冲突错误（报文含请求开关、约束原文、双方最低内核版本）；auto 侧让位并记录；DEFER⇒SINGLE_ISSUER 硬前置 auto 提升；SQPOLL⊕COOP/DEFER 内核 `-EINVAL`（核实 v6.1+master）；SQPOLL×SINGLE_ISSUER 核实为非约束（不编码规则，冗余记录）；每条 auto 决议记录并经 `tracing::info!` 浮出。非法取值按 `MINISS_IO_BACKEND` 先例启动即 panic；epoll/kqueue 上开关惰性（构造成功 + debug 注记）。 | 编译期 cfg 门控（特性是 ring 构造参数，同机 A/B 需要同一二进制换开关；重编译把"试一个 flag"变成"重建一次"，与 bench-uring-flags 方法学冲突）；静默 auto 决议（旧路径三处：SQPOLL+默认COOP 触发内核 `-EINVAL` 后静默回退普通 ring——即旧代码的 SQPOLL 从未真正生效、SQPOLL⊕DEFER warn、multishot 降级单发——全部改为显式错误或记录浮出）；发明未核实的内核约束（SQPOLL×SINGLE_ISSUER 按内核源码核实为非约束，不编码；COOP⊕DEFER 保留运行时互斥但如实注释"内核接受原始对，运行时为语义诚实而强制"）；实现 SEND_ZC/fixed files（维持文档缺席）。 | 内核约束逐条核实：io_uring_setup(2) + torvalds/linux `io_uring/io_uring.c` v6.1 与 master 的 `io_uring_sanitise_params()` 原文。测试：布尔约束层穷举 2^5=32 格（对独立 oracle 逐格断言）+ 三态矩阵 3^5=243 格 + 版本门/报文/遗留拼写/惰性专项；macOS 30 个测试二进制 290 测试全绿（含新模块 13 个）；Orb `MINISS_IO_BACKEND=io_uring cargo clippy --all-targets -- -D warnings` 0 错，lib 测试 197/200——3 个失败为 main b96cb24 上逐字复现的既有环境问题（runtime-safety-findings #48，OrbStack 10-22 新内核），与本改动无关（本分支比 main 还少一次 flaky QUIC 失败）；`MINISS_IO_BACKEND=epoll cargo check --lib` 通过；flag-matrix 冒烟（3 flagset×1 轮×5s）跑通且机制计数器证实修正生效：sqpoll flagset 的 io_uring_enter 从 993k 降到 135k（SQPOLL 线程接管提交），旧行为下该 flagset 会静默跑普通 ring。行为修正：决议器让 auto COOP 给 SQPOLL，SQPOLL 首次真正生效（`bench_uring_flags.sh` 的 sqpoll flagset 在此之后的数字才算数）。默认集零变化（COOP auto→on，其余 auto→off）。架构审计：新增代码全部为构造期纯 std（env + /proc 各读一次），无共享状态/锁/原子/runtime 创建/热路径阻塞/跨核流量；`ResolvedFlags` 分片本地、构造后不可变。 | 某个约束行被新内核版本证伪（如内核开始拒绝 SQPOLL+SINGLE_ISSUER）→ 改表行；干净内核（gcloud 6.18+）上 DEFER/SQPOLL 的配对 A/B 产生新默认值证据 → 只改 `default_on()` 与默认行，不动决议结构；用户报告开关语义与本文档不符 → 以 `src/io/uring_features.rs` 的表与注释为准修订文档。 |
| 2026-11-07 | SendZc 零拷贝发送以 per-op opt-in API 落地（取代 2026-10-31 行"实现 SEND_ZC/维持文档缺席"的拒绝决议） | 新增 `Op::SendZc`/`CompletionKind::SendZc` 与 `AsyncTcpStream::send_zerocopy`/`write_all_zerocopy`：显式 opt-in，普通 `write_rent`/`write_all` 行为零变化。**不设 `MINISS_URING_SEND_ZC` 全局开关**：三态开关（上一行）针对隐式改变全部流量的 ring setup 特性；send_zc 是 per-op socket flavor（feature-policy :107 的 Photon 定性），由调用方逐调用选择，B 类 knob 要求不适用。io_uring 腿实现双 CQE 协议：`IORING_CQE_F_MORE` 首个 CQE 存 `first_result` 并保留 buffer/lease/slab 槽位，终止 CQE（NOTIF 或单 CQE 回退）统一经 `handle_send_zc_cqe` 释放并投递；mio/kqueue/epoll readiness 腿以非阻塞写循环回退（与 WriteRent 处理器同构）。| 默认路径接入（policy :39 "22 字节 echo 明确吃亏"的结论维持有效，echo/http 仍走 write_rent；选择权留给调用方）；readiness 后端的同步 fast path（`send_zerocopy` 恒走后端提交，与 write_rent 的对称优化留待测量后决定）；给被取消的 SendZc 复用 `discard_queued_results` 槽位标记（该标记当前仅 accept/multishot 语义，SendZc 取消走 cancel SQE + 终止 CQE 统一回收）。| `just check` Tier 2 全绿（fmt/clippy/check/check-backends/test-regular/docs-audit，macOS）；`just unsafe-audit` CLEAN；双平台 `cargo test --test zero_copy` 7/7（macOS kqueue 0.03s / OrbStack Linux 7.2.12 io_uring 0.10s——双 CQE 成功/对端 RST/取消三路径均在真实 io_uring 上行使）；新增后端单测 `io::uring::multishot_recv_tests::send_zc_cancellation_and_notif_lifecycle`（submit→cancel→drain 双 CQE→断言 `pending_operation_count()==0` 且 `retained_descriptor_count()==0`）Orb Linux 通过；取消集成测试重写为 `futures::poll!` 驱动首次提交后再 drop（修复原测试 async fn 惰性导致的空转），断言 `descriptor_leases_held==0`/`pending_ops_live==0`；`just arch-audit` 0 hard fail。| 真实负载 A/B 显示 per-op 分派开销不可接受 → 收敛 API 或加尺寸分支；内核行为变化（NOTIF CQE 携带非零/负 res）→ 改 `handle_send_zc_cqe` 终止语义；出现需要默认零拷贝的大包生产者 → 重新评估默认路径接入与全局开关。本行同时记录：feature-policy 表 SEND_ZC 行与 DESIGN.md 内核基线表"未使用"标注自本决议起过时，待业主批准后修订。 |
## 2026-10-31 借式 API 统一到租约：POLLOUT readiness arm 让位于 armed-rent 慢路径（取代 2026-10-16 行）

**选择了什么：** `refactor/unify-io-api-over-rent`（7f64b62）把借式 API 家族
（`poll_read` / `poll_read_vectored` / `poll_write` / `poll_write_vectored` /
`HyperRead::poll_read`）统一为租约原语上的薄适配：socket ready 时仍直接对
调用者切片做 `read(2)`/`write(2)` 系统调用（快路径零拷贝，与旧行为一致）；
EAGAIN 慢路径不再注册 POLLIN/POLLOUT readiness 并在唤醒后重试裸 syscall
（旧 `poll_readiness` 核心，零拷贝），而是 armed 一个持有池化 Buffer 拷贝的
租约 op，完成时再把数据拷入/出调用者切片——**等待路径 +1 拷贝**。
`readiness_token` / `pollout_token` 与 `poll_readiness` 核心删除，代之以
`BorrowedRead` / `BorrowedWrite` 两个 armed-rent 状态机；`Drop` / `IntoRawFd`
经 `clear()` 取消 armed 租约 op。

**拒绝了什么：** (1) 双路径并存——保留 0 拷贝 readiness arm 与租约 arm 共享
同一套接口。**如实记录：业主复核确认旧设计本可同时支持 tokio 生态所需的
全部接口，删除 0 拷贝慢路径是本次统一工程中的范围决策，不是必要条件**
（2026-10-16 行当时拒绝 copy-and-queue 的理由在慢路径上被本决策推翻，
其 crossover 8-9KB / ~130ns 测量本身仍然成立）；(2) 按缓冲区大小门控的
混合方案（小拷贝、大 readiness）——业主判定为过度优化，未实现；
(3) 维持三形状（借式/租式/'static）各自独立驱动原语的现状——业主已批准
按 monoio 方式合并两端 API：上层只分租约与不租约两种，下层实现对应
epoll、kqueue、io-uring。

**证据：** 定性为**用慢路径 +1 拷贝换取单一驱动原语**：租约族成为唯一
驱动原语后，multishot recv、provided buffer ring 等内核特性只需落在租约
族一次（见 feat/multishot-recv-buf-ring）。Orb ka32 配对测量统一后
~3.2% 吞吐差（共享 VM 上个位数百分比不可分辨，见
`docs/review/performance-baseline-2026-10-30-gcloud.md` 方法论），机制
归因即慢路径拷贝；monoio 的 tokio 兼容层 borrowed API 同样付一次拷贝，
生态兼容语义对齐。

**推翻条件：** 干净内核（非 OrbStack）配对 A/B 显示统一后 borrowed 写路径
相对 pre-unify 出现超出噪声的回退，特别是 2026-10-16 行测得的 >8KB 阻塞
写主导负载；恢复方式是在 `BorrowedWrite` 内整条恢复 readiness arm（不做
尺寸门控），并把测量回填此行。

## 2026-10-31 执行循环空闲即阻塞：删除 flush-as-work 尾路径，busy_rounds 只计产出轮（#46 修复）

**选择了什么：** `CpuCore::run` 的轮次在没有 CQE、没有就绪任务、没有跨核
消息、没有 timer 到期时**直接进入 `park(timeout)`**（100µs 上界保留）；
park 的 `submit_and_wait` 把 batched flush 攒下的 SQE 交给内核并事件驱动
阻塞。`busy_rounds` 重定义为只计产出轮（poll 到任务/CQE/消息/timer），
`MAX_BUSY_ROUNDS=96` 只保留为自唤醒任务的反饥饿兜底。mio 后端行为字节级
不变（其 `pending_submission_count` 恒 0，被删分支在 mio 上本是死代码）。

**拒绝了什么：** (1) 保留自旋地板、只调小 `MAX_BUSY_ROUNDS`——自旋烧整核
是并发编程大忌（业主定性：满足条件唤醒，否则主动让出 CPU），调参不纠正
"把空转当工作"的错误本身；(2) 速率/尺寸门控的自适应自旋——与过度优化
原则一致；(3) 把批量 flush 阈值（61）改小让"flush 成为真工作"——把修复
押在批量参数上，且增加 syscall 数。

**证据：** 根因定位到 c749821 的 flush-as-work 尾路径与 batched flush 的
碰撞：uring `flush()` 在 61-SQE 阈值以下是 no-op，"有未提交 SQE"本身成了
永久工作，循环以 ~1µs/轮重扫空队列、永不进 park，直到 96 轮兜底。配对
探针（Orb ka32，同会话交替）：7 worker busy:polled 25-26:1 → 0.09-0.10:1
（其中 95% 的 busy 轮是 no-op flush 轮），CPU/万请求 214-243ms → 62-67ms
（monoio 56.6），parks 7-8.5k/s → 20-22k/s，吞吐 +48-70%，p50 减半；
1 worker 吞吐 +6-10%、CPU -9%、p50 改善，p99 310-567µs → 374-755µs
（不自旋的预期唤醒抖动代价）。**验证系统缺口同步闭合**：新门禁
`bench/scripts/park_efficiency_check.pl`（每个 polled≥1000 的核
busy:polled ≤5 且 parks>0，缺指标即失败）接入 `bench_http.sh` 多 worker
路径与 `just bench-multicore`，实测 main 上 RED（15-48:1）、修复上 GREEN
（0.03-0.14:1）——当初没拦下该缺陷的正是这条缺失的断言（成因取证见
`docs/review/defect-forensics-2026-10.md`）。

**推翻条件：** 若生产出现大量自唤醒任务（timer 密集 / tick 型负载），
使 park 唤醒延迟在 p99 上可测地差于自旋，则以该负载的测量重新评估 96 轮
兜底与 park 超时；单 worker 饱和场景的亚毫秒 p99 抖动若触及生产 SLO，
同上。

## 2026-10-31 Gate 三层层级与受影响目标选择（业主批准；`refactor/gate-hierarchy`）

**选择了什么：** 测试/gate 配方收拢为三层——Tier 1 `just fast`（`test-fast`
别名；秒级：fmt + ignored 扫描 + arch-audit + `--lib` + 纯性质模型；负清单：
任何 socket/fd/thread/sleep/wall-clock 测试不得进入，protocol-sim 一律不收编
——业主 2026-10-31 裁定）；Tier 2 `just gate`（提交门：check 增 check-backends
编译矩阵与 docs-audit，**unsafe-audit 留在 gate 顶层不进 check**；串入 **`just
affected` 受影响目标选择**——`scripts/test-affected.sh` 读 diff 相对 BASE
（缺省依次 origin/main → main → HEAD~1 的 merge-base），经
`scripts/test-affected-mapping.yaml` 把改动子系统映射为具体测试二进制 × 后端 ×
平台腿并执行；序列 check → affected → arch-audit → unsafe-audit → diff-audit
→ bench-smoke）；Tier 3 `just nightly`（`test-full` 别名；feature 矩阵、
differential、loom、stress、linux-safety、miri，**新增业主批准的变异测试
`test-mutants-quic`**：cargo-mutants 打 `src/quic.rs` + `src/multicore.rs`，
强制 `--timeout 60`，nightly/手动，存活变体补性质/补映射、永不放宽 oracle）。

**拒绝了什么：** (1) 把 unsafe-audit 并入 `check`——业主评审否决：它是 RED
（exit 2）语义，被 check 捕获会沦为 YELLOW（exit 1），违反返回码契约，gate
顶层本已独立运行；(2) 把 affected 的 rc=2 拒绝降级为 YELLOW——业主评审否决：
拒绝 = 映射/配置错误，静默即假绿，gate 按 RED 透传；(3) QUIC 方法论
（quic-test-methodology-2026-10.md §3）提议的 T4 sim-flavor 收进 test-fast——
业主裁定 test-fast 不收编任何 protocol-sim 测试，落位改为 Tier 2 受影响选择
（该文档需一行修订，见 gate-hierarchy-2026-10.md §2.4）；(4) 人脑枚举测试
用例法——维护比否决（同 v2 方法论 C2）；(5) 用"每次全跑"解决选择问题——
Tier 2 预算被 everything 腿吃掉，开发者会绕过 gate；(6) 映射实现用 bash
关联数组或引入 YAML 依赖——保持与 audit_architecture.sh 相同的 bash 3.2 +
python3 既有依赖面。

**证据：** 盘点（gate-hierarchy-2026-10.md §1）发现 5 处结构性重复与 1 个零
引用孤儿配方：`check-backends`（P2 编译矩阵，`13fcca1` 引入起无任何 check/
gate/test-full/CI 调用）；CI 三条 OS 腿内联复刻 recipe 且 feature-matrix 内部
把 clippy+全量 test 各再跑一遍；test-regular 与 test-all-features 维护逐字
相同的 10 行 `--skip` 清单；test-fast 含 runtime_regressions（socket I/O）
失去秒级资格且 CI 五个 job 无一运行它（违反旧合同"默认开发与 CI 先跑
just test-fast"）；stress × linux-safety 重复同一用例×3 轮。合同漂移 5 条
（§1.7）。业主评审轮找出映射表假绿缺口并已闭合（`9f898c3`）：src/lib.rs +
src/ 通配（src/ 下未登记文件绝不落 docs 兜底）、metrics、signal、examples
各得专属腿、tls 从 quic 拆分（quinn_h3 只覆盖 h3 握手）、net 腿补 vectored_io、
multicore 腿补 integration_multicore。自证：scratch 仓合成 9 文件 diff → 8 条
精确选择（新规则全触发、最长前缀优先级保持）；契约 dry-run vs 分支基线
ccaf11b → 3 条命令（docs-audit、check-backends、test-regular）；脚本实测
匹配/去重/平台过滤/真实执行 GREEN/空 diff 拒绝（rc=2）。

**推翻条件：** 若 affected 选择在真实使用中产出假绿（该跑的腿没配），**优先
收紧映射（加规则/加腿）而不是放宽兜底**；同一映射规则两次以上假绿，则受影响
选择降级为"提示层"（只打印不阻塞），Tier 2 恢复整包 test-regular + 双后端
全量；若 Tier 2 热缓存超 15 分钟常态化，把 affected 改为可选步并重新划分腿的
预算；映射表被三个以上子系统共用后出现规则冲突，则升级为 per-目录映射文件；
变异测试若在 nightly 常态化超时或产生不可判读的存活清单，先收窄 --file 范围
再议扩面。以上任一触发时，先在本日志记一条推翻行再动 gate。

## 2026-11-05 核心运行时并发/生命周期/调度死锁缺陷修复与租约状态机暂存隔离

**选择了什么：**
1. 将对抗性扫描与审查发现的 8 项核心运行时缺陷一次性修复并变基合入 `main`（commit `f6e82e3`）：
   - `src/buffer.rs`：新增 `max_publish_len` 约束 `publish_read_len`，杜绝池化 Buffer 暴露未初始化脏内存；
   - `src/cpu.rs`：`cancel_and_discard` 校验 token 归属与 generation，防篡改活跃 operation；就绪后端同步取消时立即可见回收 slot，防永久泄露；补全 io_uring terminal CQE 回收逻辑；
   - `src/io/mio_poll.rs` / `src/io/uring.rs`：增加分片本地 `io_slot_generations`，拦截双重释放与过期 token 回放；修复 uring 中 `has_terminal_completion` 的 slab meta 与 slot index 混淆；
   - `src/waker.rs`：在设置 `overflowed = true` 并发布 hint 前先清空 `scheduled`，消除 owner retry 异常中断的并发窗口；
   - `src/io/future.rs`：在 `poll` 期间通过 `current_task_id().or(this.task_id)` 动态刷新任务 ID，避免唤醒交付给陈旧任务；
   - `src/multicore.rs`：`spawn_on` 与 `spawn_on_any_core` 探测到目标核为当前核时，绕过跨核有界 channel 与 1.0s `recv_timeout` 阻塞，直接走本地 `push_local_spawn`/`spawn_local`，根除自派发生死锁；
   - Tier 1 负清单门禁：增加 `scripts/check_tier1_negative_list.sh` 接入 `just fast`，将所有涉及 socket/thread/sleep 的测试从 `src/` 迁移至 `tests/`，严格维持 Tier 1 纯 CPU 性质模型的秒级与确定性；
   - 测试与攻防套件：新增 `tests/buffer_pool_attacks.rs`、`tests/runtime_regressions.rs` 等。
2. 租约状态机（`src/lease.rs`）目前仅处于 Phase 1 脚手架阶段，尚未端到端接入生产 I/O 驱动与内核 terminal CQE 隔离池；按业主指令，先在特性分支完整打磨并替换既有驱动路径、通过全量测试后再变基至主线；不作为未完成状态引入主线。

**拒绝了什么：**
- 拒绝在主线引入未端到端接入生产路径的 Phase 1 租约状态机半成品（避免主线包含无调用方或两套并存的割裂状态）；
- 拒绝在主线混入尚存在诸多缺陷与不稳定性的 Tonic / gRPC / Tower 兼容层原型；
- 拒绝采用 GitHub PR 审查流仪式（单人独立开发场景，全流程遵循“变基至主线 + 删除废弃分支”）；
- 拒绝放宽 Tier 1 负清单（任何进入 `src/` lib 测试的 socket/sleep/thread 必须外迁至 `tests/`）。

**证据：**
- `just fast` **exit 0**：fmt、no-ignored-tests、Tier 1 负清单（0 违规）、arch-audit（0 违规）、186 个 lib 单元测试、6 个 runtime_safety_models 全部毫秒级通过；
- 专项对抗与回归测试：`cargo test --test buffer_pool_attacks`（4/4 通过）、`cargo test --test multicore_tests`（44/44 通过，`spawn_on_self_from_worker_task_does_not_deadlock` 0.02s 通过）、`cargo test --test runtime_regressions`（12/12 通过）；
- 架构审计 `scripts/audit_architecture.sh` 结果为 CLEAN（0 hard fail）。

**推翻条件：**
- 若租约状态机 Phase 2 完成且已将 `src/net.rs`、`src/io/uring.rs`、`src/io/mod.rs` 等遗留原语完全替换，并通过所有端到端集成测试，则按计划整体变基合入主线；
- 若自派发直接本地分发破坏了跨核负载公平性或产生新的递归深度问题，需引入分片本地延迟分发队列。

## 2026-11-05 线性租约状态机（RentLease / DescriptorLease）接入生产与隔离安全闭环

**选择了什么：**
1. 完整实现线性类型状态机并替换遗留驱动原语：
   - 内存租约 `RentLease<B, State>`：类型状态 `Unsubmitted`（完全独占读写）→ `Submitted`（编译期封锁切片访问与变形）→ `Quarantined`（撤销后隔离）→ `Returned`（终态回收）。在 `AsyncTcpStream` 接入 `read_rent_lease` / `write_rent_lease`，原 `read_rent` / `write_rent` 无缝运行在状态机之上；
   - 描述符租约 `DescriptorLease<State>`：类型状态 `DescriptorOpen`（原 `RegisteredDescriptor`）→ `DescriptorInFlight`（原 `DescriptorLease`）→ `DescriptorQuarantined` → `DescriptorClosed`。在 `src/io/mod.rs` 将遗留 `RegisteredDescriptor` 与 `DescriptorLease` 全面收敛为 `DescriptorLease<DescriptorOpen>` 与 `DescriptorLease<DescriptorInFlight>`，在 `UringBackend` 与 `MioBackend` 释放端显式执行 `.complete()` 线性终态推进；
2. 隔离池（Quarantine）安全闭环：
   - 解决 Phase 1 隔离池无界盲目回收漏洞（攻防探针 #1-#5）：为隔离条目绑定 `IoToken` 与 `terminal_confirmed` 标记；
   - `reclaim_buffer_quarantine` / `reclaim_descriptor_quarantine` 与 `drain_*` 严格拒绝回收或暴露未确认终态完成（CQE 未到）的在途资源，返回 0 并累计 `premature_reclaims_detected`；
   - 描述符在隔离期间维持 OS fd 开启，彻底封死数值 fd 复用劫持（Finding #43）；终态 CQE 到达或驱动退出确认时，才允许安全释放 fd 与内存；
   - 修复 `Buffer::recycle_vec` 在线程局部存储注销期间因 `BUFFER_POOL.with` 引发的 `cannot access TLS during destruction` 崩溃，改为 `try_with`。

**拒绝了什么：**
- 拒绝在在途 I/O 未确认完成时允许盲目清空隔离池（消除此前“文档契约无代码断言”的 BROKEN 状态）；
- 拒绝维持 `RegisteredDescriptor` 与 `DescriptorLease` 两套非类型化结构并存；
- 拒绝直接在 `DescriptorInFlight` 析构时无条件隔离（避免普通短连接正常释放时将 fd 泄漏进隔离池导致引用泄露）。

**证据：**
- `tests/lease_adversarial.rs` 10 项攻防对抗测试全绿（通过率 10/10，原 BROKEN 判定全部转为 HELD）；
- `tests/buffer_pool_attacks.rs`（4/4）、`tests/runtime_regressions.rs`（12/12）、`tests/multicore_tests.rs`（44/44）全绿；
- `cargo test --doc lease` 6 项文档测试全绿（含 3 项状态权限阻止与 3 项关闭态方法缺失 compile_fail 断言）；
- `just fast` **exit 0**（191 lib 测试 + 6 纯 CPU 性质模型，Tier 1 负清单与 arch-audit 0 违规）；
- `just check-backends` 与 `just docs-audit` 通过；
- `cargo clippy --all-targets -- -D warnings` 0 警告 0 错误。

**推翻条件：**
- 若生产端在途租约状态机导致吞吐相比同机 baseline 产生 >2% 不可归因回退，需分析慢路径对象开销并收敛 PhantomData 布局。

## 2026-11-06 方案 C 统一零成本租约架构、UDP 描述符加固与顺序 I/O 修复

**选择了什么：**
1. 方案 C（统一零成本租约架构）：
   - 彻底删除 `read_rent_lease`、`write_rent_lease`、`recv_from_rent_lease`、`send_to_rent_lease` 等双轨冗余 API；
   - 对外公开接口统一收拢为标准无后缀的 `read_rent`、`write_rent`、`recv_from_rent`、`send_to_rent`、`read_rent_at`、`write_rent_at`；
   - 为 `RentLease<B, Unsubmitted>` 实现 `From`/`Into<Buffer>`，融入多态 `RentBuffer`。调用方无论是传入原始 `Buffer`、`Vec<u8>` 还是 `RentLease`，统一调用同一套方法，零成本原样归还同类型；
   - 在底层的 Future 中通过取消和 discard 机制维护真正的物理所有权，消除“第 1 行解包、第 5 行假造租约”的形式主义合规。
2. UDP 描述符防 ABA 穿透加固：
   - 将 `AsyncUdpSocket` 内部升级为持有 `RegisteredDescriptor`；
   - 所有 UDP 读写操作（`recv_from`, `recv_from_rent`, `send_to`, `send_to_rent`）全部绑定 `DescriptorLease` 并通过 `submit_with_descriptor` 提交，彻底杜绝 socket 被 Drop 时内核描述符重用引发的竞争劫持。
3. 顺序 I/O 10x 提速与缓冲区偏移越界修复：
   - 修复 mio 线程池完成时漏调 `waker.wake()` 导致 QD=1 操作在 `poll.poll` 中空等 100µs 的延迟缺陷；
   - 消除文件读写每次循环都调用 `libc::dup` 和 `libc::close` 的系统调用开销，改用零系统调用的 `borrow_file`；
   - 修复 `Buffer::prepare_for_safe_read` 在对齐偏移量 `self.offset > 0` 时未累加 offset 导致切片越界 panic 的隐蔽 Bug。

**拒绝了什么：**
- 拒绝形式主义合规（Compliance Theater：第 1 行直接 complete()、结尾凭空造假租约的虚假安全）；
- 拒绝暴露带有 `*_lease` 后缀的双轨 API 污染公共接口；
- 拒绝在数据平面引入任何共享锁，继续维持 Thread-per-Core 零锁架构。

**证据：**
- `just fast` 100% 毫秒级通过（191 项单元测试 + 6 项性质模型，Tier 1 负清单与架构审计 0 违规）；
- `just check` 100% 通过（格式、clippy -D warnings、后端编译矩阵、常规测试、文档审计全绿）；
- 混沌与对抗测试 27 项全绿：`chaos_fd_rst_attack`（11/11）、`chaos_cancellation_storm`（6/6）、`lease_adversarial`（10/10）；
- 本地 `file_io_bench` 性能实测：
  - 4KB 顺序写 147.25 MB/s（超 Compio 131.50 MB/s）；
  - 4KB 顺序读 130.51 MB/s（10x 跃升，超 Compio 113.04 MB/s）；
  - 1MB 顺序读写分别达到 1.33 GB/s 与 11.1 GB/s；
  - QD=64 4KB 随机读达到 716,826 IOPS（P99 238µs），远超 Tokio（90,961 IOPS, P99 2,146µs）与 Compio（139,336 IOPS, P99 670µs）。

**推翻条件：**
- 若未来适配不支持线性所有权消费的非 Rust 生态绑定（如 C FFI），需额外提供包装适配层。


## 2026-11-07 租约收尾：描述符租约全覆盖、读边界统一与隔离区接入

**选择了什么：**
1. **描述符租约全覆盖（Scheme C 收尾）**：`AsyncFile` 与 `AsyncTcpListener` 改持
   `RegisteredDescriptor`（与 TCP/UDP 流同构），全部 op 走
   `submit_with_descriptor`。uring 后端 provided lease 直接入 slab——socket/
   文件/listener 全部零 per-op `dup`/`close`。**mio 后端维持 correctness-first
   per-op `dup`（初版曾覆写 `submit_with_descriptor` 直通 provided lease，
   已回退）**：readiness 注册在 epoll/kqueue 上是每 fd 一条注册项，注册项只在
   被注册的（dup）fd 于槽回收时 close 才由内核自动移除；让所有 op 注册
   资源的原始 fd 会使第二次注册 EEXIST 并滞留第一条 interest
   （integration_multicore UDP 交换确定性复现）。per-op dup 在 readiness
   后端是结构性成本，不是可优化项。
2. **读边界统一**：`Buffer::read_window()` 成为唯一跨后端读长度契约——内核
   填充长度（net 快路径、uring Recv/ReadFile/RecvMsg/Readv 的 iovec）与完成
   发布（`publish_read_len`）共用。修复三处漂移：uring 按 capacity 读而 mio 按
   `max_publish_len`；mio 对清空缓冲（max==0）读出 0 字节假 EOF；uring 文件读
   可越过 `max_publish_len` 发布（池化超配场景）。
3. **隔离区接入**：slot 释放点（`clear_slot`/`take_discarded`/`cancel_and_discard`
   三个立即回收分支）调用 `confirm_terminal_token`；工作循环在每个 completion
   边界调用 `reclaim_*_quarantine`（空隔离区时零开销）。无 token 的被弃租约按
   文档只在 shutdown drain（`confirm_all_terminal`）释放。reclaim 与观测 drain
   语义分离：例程回收不计 premature 计数。
4. **所有权转移修复**：`DescriptorLease::into_raw_fd` dup 失败时归还 fd 引用
   （try_unwrap 失败证明存在其他引用，归还后 drop 是纯引用计数递减）；
   `AsyncUdpSocket` 的 `IntoRawFd` 去掉返回无主 fd 号的 fallback，与
   `AsyncTcpStream` 的 expect 语义对齐。
5. **acquire 收口**：`audit_architecture.sh` 新增 `DescriptorLease::acquire`
   调用点白名单检查（lease.rs 定义、io/mod.rs 管道助手、两后端 submit
   fallback 之外出现即 HARD FAIL），防止 per-op dup 静默回潮。
6. **登记与文档**：EX-004..007 标记废除（`ShardLocal` 取代全部 unsafe impl，
   grpc.rs 现零 unsafe），新增 EX-008 登记 grpc 启动便利构造；`AsyncUdpSocket`
   无 owner-local marker 的理由（运行时无状态、租约随 op 进入使用方 shard）
   落档；mio 池完成 O(n²) 排水登记为架构备忘技术债 #4；`fs.rs::write_rent_at`
   文档与代码对齐（两个后端都归还原分配；单次 pwrite，短写由调用方重试）。

**拒绝了什么：**
- 拒绝为无生产者的 `Op::Close` 增加 Close type-state API（Speculative
  Generality）——设计已记录（close 仅当 `Arc::try_unwrap` 成功即无在途克隆），
  触发条件：出现真实 Close 生产者。
- 拒绝触碰 send 路径（`SendZc` 姊妹分支并行开发中，避免冲突面；其 mio 落地
  WIP 在工作树中保持原样，缺 SAFETY 注释一事移交其作者）。
- 拒绝把 buffer 侧 `RentLease` 接入生产热路径（独立轴，另行立项评估）。

**证据：**
- `cargo check --all-targets` 0 error；`cargo test --lib` 200/200（新增
  read_window 语义 ×3、quarantine 确认/回收闭环 ×2）；
- **措辞澄清（2026-11-07 review 后）**："每 op 省 2 次 syscall" 是结构性算术
  （uring 上 provided lease 通路不再执行 `DescriptorLease::acquire` 的
  dup/close，可由代码与 strace 直接验证），**不是 benchmark 实测**；对 IOPS/
  吞吐的收益幅度待同机 baseline 的 `bench-smoke` 确认后方可引用；
- `scripts/audit_architecture.sh` 含新收口段通过（本轮两处新 unsafe 的 SAFETY
  注释按 3 行窗口归位）；
- 架构审计：本变更未新增共享状态、锁、原子、运行时创建、阻塞调用或跨核流量；
  confirm 为线程本地空 Vec 扫描；
- mio 直通回退的发现过程有确定性复现支撑：UDP 跨 shard 交换测试 4/4 失败
  （override 下）→ 3/3 通过（回退后）；
- 已知偶发：`accepted_descriptor_closes_when_completion_is_dropped` 在并行
  测试下出现过一次断言失败（fcntl 检查窗口内其他测试复用了同号 fd 的竞态），
  单独运行与连续 3 轮全量均绿——属测试形状问题，非本变更引入。

**推翻条件：**
- ~~若 mio `submit_core` 重构在混沌测试中暴露 ledger 不平衡，回退为"仅
  文件/listener 走 provided lease、socket 维持 per-op dup"~~——已触发并执行
  （EEXIST 根因见选择 1，回退为 mio 全量 per-op dup）；
- 若深并发下隔离区边界回收成为可测开销（当前空转 O(0)），把 reclaim 移到
  更低频边界；
- 若 Phase 4 合并隔离区平行账本落地，本条的 confirm/reclaim 接线一并拆除。

## 2026-11-07 gRPC 门面关停语义修复、超时/限流零成本化与 engine 级证据矩阵

**选择了什么：**
1. **`Server::serve` 语义修复（C3）**：`serve()` 现在在 server 停止后返回
   `Ok(())`——`MinissServerHandle` 携带 per-worker done 通道（复用
   `serve()` 启动失败路径已有的 `DoneGuard` 机制），`wait_stopped()` 等到
   通道断开（全部 worker accept loop 退出）。拒绝继续保留"oneshot sender
   绑在局部变量上永不 resolve"的假信号实现。
2. **`serve_with_shutdown` 等待 drain（C4）**：`shutdown_with_timeout(timeout)
   -> bool` 阻塞等待全部 worker 退出并报告是否 drained；`serve_with_shutdown`
   调它之后才返回。`Drop` 保持非阻塞 broadcast。控制面阻塞等待从 shard
   线程调用时 panic（`assert_not_on_worker_shard`）。
3. **S1**：`MinissHyperExecutor` 非 shard 路径 `spawn` → `spawn_detached`
   （该函数注释本就为此场景而写：foreign runtime 的 spawn 契约无法返回
   admission 结果）。消除 tokio/外部线程上每 hyper 后台任务 ≤1s 的阻塞。
4. **S2**：`MultiCoreRuntime::block_on` 在 worker shard 上明确 panic。原行为
   是把 shard 事件循环堵死（I/O future 永久挂死）或在外部线程 panic I/O；
   挂死不可诊断，panic 可诊断。
5. **P1**：`MinissTimeout` 持 `Option<Duration>`——`None` 为纯 pass-through
   （不建 `Timeout` future、不插 timer wheel、无 cancel）；`serve_handle`
   的 `(None,·)` 配置不再插"100 年超时"。`ShardConcurrencyLimitLayer::
   unlimited()` + `usize::MAX` 短路：无限制配置不再走 permit 机制。
6. **P0 证据**：新增 `tests/grpc_engine_matrix.rs`——serve/unary RPC +
   drain 布尔、serve() 在 runtime 关停后返回（修复前该行为无法被测试，会
   永久挂死）、serve_with_shutdown 返回后 listener 已关、worker 内
   block_on panic 且 shard 存活。Linux 腿含线程数不增长断言（S3 回归
   守卫）。

**拒绝了什么：**
- `serve()` 携带 fatal accept 错误返回 `Err`：done 通道不传错误类型，
  保持 `Ok` + 文档语义（tonic 的 `Err` 对应 transport 建立失败，等价物在
  `serve_handle` 阶段）。
- `MinissTimeoutLayer::new` 改签名的破坏性变更：保留 `new(Duration)`，
  新增 `optional(Option<Duration>)`。
- `drain 等待打开的空闲连接直到窗口超时`不是缺陷：与 tonic 优雅关闭
  语义一致（已在 engine 矩阵测试注释中固定），不改。
- S3（per-sleep 线程回退）、P5（park deadline 驱动）、P6/P7 等运行时级
  改动：另行批次，本轮不做。
- `tests/quic_lifecycle_props::real_flavor_schedule_integrity_and_quiescence`
  在 macOS/kqueue 的既有失败（timer_count 残留）：已在
  `docs/review/runtime-safety-findings.md` #50 登记，不属于本批。

**证据：**
- `just fast` GREEN（202 lib + 6 property models）。
- `just check` 前段全绿（fmt/no-ignored/clippy/check/check-backends）；
  test-regular 65 个目标全绿，唯一失败为上述 main 既有 QUIC 残留
  （stash 本分支 src 改动后在干净 main 上复现同型失败，非本批回归）。
- `docs-audit` GREEN；架构审计（MUST #8）：本批未新增共享状态、锁、
  原子、runtime 创建、阻塞调用或跨核流量；hyper executor 改用既有
  bounded-inbox 非阻塞派发；done 通道为控制面 std mpsc（沿用既有模式）。

**推翻条件：**
- 若未来关停管线重构使 force-escalation 不再 drop 剩余 future（DoneGuard
  不触发），`serve()` 的退出依赖失效——届时需给 server 加显式 stop
  channel，而不是退回假信号 oneshot。
- 若后续 gRPC 对照 bench 显示 timeout/limit pass-through 无收益（预期
  不成立），可回退 5。
- `block_on` worker 守卫若与未来 `block_on_cpu` 落地冲突，由 EX-002 的
  收敛方案取代。

## 2026-11-07 对抗性 review 修复：drain 语义真实化与证据补齐

**背景**：`ee5f927` 提交后按合同执行对抗性 review（两个独立审查 agent +
变异实验；第三个 API-语义镜头的 agent 因 prompt 生成错误未运行，其核心
检查项——block_on 调用点分类、超时/限流语义等价性——由另两轮覆盖）。

**发现并修复：**
1. (MAJOR) **drain 超时假动作**：窗口到期仅使 accept loop 退出并触发
   DoneGuard（drained=true），连接任务继续无限期服务；warn 文案
   "forcing shard shutdown" 与实现不符。修复：连接任务自己对优雅关闭执行
   **有界宽限**——窗口到期强制关闭连接（`drain_timeout` 从 worker 任务
   捕获传入 conn select），"drained" 现在真正意味着连接已终结。
2. (MAJOR) **stop 广播订阅晚于 accept**：广播接收器只看到订阅后的发送，
   信号后接受的连接可能永远错过 stop。修复：每轮迭代的连接 stop 接收器
   提升到 `accept` 之前订阅，僵尸连接窗口消灭。
3. (MAJOR) **async 门面在 tokio 线程上阻塞**：`serve_with_shutdown` 旧实现
   用 `recv_timeout` 阻塞轮询线程最长 drain_timeout（对 tokio current_thread
   是冻结）。修复：done 通道 std mpsc → `tokio::sync::watch`（waker 驱动、
   无 reactor 依赖、无 unbounded 模式）；`wait_stopped` 变 async；`serve()`
   不再 park 线程；`serve_with_shutdown` 用 miniss 原生 `timer::timeout` 做
   有界 async 等待。阻塞等待只剩控制面 `shutdown_with_timeout`（保留 shard
   守卫）；`MinissGrpcServer::serve`/`serve_handle` 新增 shard 守卫
   （启动握手含每核 ≤1s admission 等待，文档同步写明）。
4. (证据) **drained=false 路径无测试**（变异 M1 存活）——新增
   `shutdown_with_timeout_reports_undrained_while_request_in_flight`：
   in-flight 慢请求先断言 false（短 deadline），再断言窗口强制关闭后 true，
   同时钉住修复 1 的 conn 侧行为。`MinissTimeout` None 透传与 Some 触发
   各补一条（后者放 Tier 2，避免 Tier 1 wall-clock 负清单违规）。
5. (证据) **S1 完全未被测试钉住**（变异 M2 存活：回退 spawn_detached 后
   29 个测试全绿）——按审查建议**不做假 pin**，证据等级标注为
   "代码检查 + 接线测试 + 有界 inbox 背压语义等价"，回退条件同前。
6. (doc) serve() 停止原因删除不可达的"另一 handle owner"路径；
   wait_stopped 覆盖面、serve_handle 阻塞说明修正。

**拒绝了什么：** 为 S1 硬造时序测试（无法确定性钉住 ≤1s 阻塞而不依赖
真实线程调度）——标注证据等级而非伪造证据。

**证据：** 全测试矩阵 66 目标 GREEN（--no-fail-fast 串行）；`just fast`
GREEN（203 lib + 6 property models）；clippy -D warnings GREEN；
docs-audit GREEN；变异 M1/M1b 由新测试闭合；`quic_shutdown_props` 串行
模式单次失败已补进 runtime-safety-findings #49 附加说明（负载敏感，
复跑 3/3 绿）。

**推翻条件：** 若 watch 通道在 no-tokio 链接环境下表现异常（tokio::sync
原语不依赖 reactor，理论无影响），回退为自研 waker 通道（即 C2 方向的
miniss-native sync 模块）。

## 2026-11-07 timer 残留根因与确定性修复（findings #50）

**选择了什么：**
1. **确定性探针先行**（业主要求：不依赖多次运行）：`tests/timer_residual_probe.rs`
   三探针——跨线程 drop / owner-thread drop 对照 / 自然到期对照。**修复前
   单次运行 RED（timer_count=1）坐实机制**：`SleepFuture` 在 shard wheel
   注册后跨线程 drop，`cancel_timer_waker` 的 `with_current_timer` 在非
   owner 线程返回 `None` → `unwrap_or(false)` 静默放弃 cancel，entry 永久
   残留。对照探针全绿排除其他机制。
2. **修复复用既有 owner-routing 模式**（与 `CoreMessage::CancelIoToken`
   同构）：新增 `CoreMessage::CancelTimer`（bounded crossbeam inbox）；
   `SleepFuture` 注册时捕获 `origin_thread` + `origin_outbox`
   （`RuntimeContextGuard::enter` 新增第 4 参，worker TLS 安装）；`Drop`
   直接 cancel 失败且 thread≠origin → `outbox(id)`（try_send + notify）；
   inbox 满时 entry 自然到期兜底（唤醒死 waker，语义安全，仅快照可能滞后）。
3. **eBPF 不采用**（业主"不行再上"）：macOS/kqueue 腿无 eBPF；Rust 原生
   探针确定性、可移植、单次运行即可判定，完全覆盖。Linux 腿如需内核级
   证据再议。

**拒绝了什么：**
- 放宽/移除探针断言换取 GREEN——探针转为永久回归钉。
- 为 QUIC real leg 造"多跑几次"证据——业主要求确定性手段，且事后证明
  机制本身一直是确定性的，"负载敏感"只是决定哪个线程恰好 drop 的随机性。
- executor 单核 Runtime 的 wheel 未接 outbox（无 inbox 可路由）——代码
  注释标注为已知限制。

**证据：** 探针修复前 1 次运行 RED、修复后 3/3 GREEN；`quic_lifecycle_props`
从确定性失败（9/9）转 5/5 稳定；全矩阵 67 目标 GREEN（--no-fail-fast 串行）；
`just fast` GREEN（203 lib + 6 property models）；clippy -D warnings GREEN。

**架构审计（MUST #8）**：新增 TLS `Option<Arc<dyn Fn>>`（每 shard 安装，与
`CURRENT_TIMER_WHEEL` 同模式）；`CpuCore` 每核持有 outbox；`CoreMessage`
新增 bounded 变体（合同第 4 条批准的跨核通道）；`SleepFuture` 每 future 增
两字段（注册时捕获）。无锁、无共享可变热路径状态、无 runtime 创建、无
阻塞调用新增；fast path（owner 线程直接 cancel）不变。

**推翻条件：** 若 inbox 满导致 cancel 丢失频率可观（自然到期兜底延迟快照
收敛），为 cancel 消息单独开更高容量的 bounded 通道；若未来 timer wheel
迁移为跨线程安全结构，撤除整条路由。

## 2026-11-07 生命周期安全统一方向：lease.rs 四不变量 + 跨线程放弃路由

**选择了什么：**
1. **以 lease.rs 的思想（非代码形状）作为全生命周期安全的统一机制**：四不变量
   已在生产验证（线性 typestate / 放弃≠释放（隔离区）/ 代际身份 / 账本闭环），
   泛化的缺口是**第五件套：跨线程放弃路由**——现有隔离区是 thread-local，
   假设放弃发生在 owner 线程；finding #50 暴露非 owner 线程 Drop 无路可走。
   统一机制 = 泛型 ShardQuarantine + 统一 OwnerMailbox（bounded）+ 全资源账本，
   quiescence 不变量只有一条：shutdown 时所有账本 acquired-released == 0。
2. **形状按资源分类**：descriptor/buffer 保留 full typestate；timer 不套
   typestate（相位用户不可见、误序非 bug 类，`Option<timer_id>` 内部状态机已够）；
   gRPC worker/conn 采用 supervised-lease（drain = 全部 child lease Returned），
   取代 DoneGuard/drain_tx/drain_rx 三层手工编排；ShardLocal entry 与限流 permit
   获得 lease 记账 + owner 路由。
3. **吸收映射**：`CancelIoToken`（无发送点半成品）被 `LeaseAbandoned` 替代或删除；
   `IoRetirementMailbox` 并入统一 OwnerMailbox 后按账本数据决定是否保留独立通道；
   本批新引入的 `CoreMessage::CancelTimer`/`TimerCancelOutbox`/enter 第 4 参是
   同一概念的第三个实例，统一机制落地时一并吸收，避免三通道固化。
4. **合同增量落地**（业主批准）：AGENTS.md MUST #9/#10、MUST NOT #9/#10 及
   修订注记 2026-11-07；涌现概念审计进入对抗 review 必答项。

**拒绝了什么：**
- Arc<Mutex> 式共享清理上下文 / 全局资源注册表（违反合同第一性）。
- 对 timer/task 硬套 typestate（相位不可见 → 编译期收益为零，API 摩擦为实）。
- 把"多跑几次绿"制度化；把涌现概念默认保留（默认默认是移除，论证才保留）。

**证据：** #50 修复的探针链（单次 RED → 修复 → 3/3 GREEN，`tests/
timer_residual_probe.rs`）；S6/P6 的五个不一致实例；变异实验存活（M1/M2）；
`CancelIoToken` 零发送点审计；`RuntimeContextGuard::enter` 已因此三改签名。

**推翻条件：**
- 若统一 OwnerMailbox 的单通道在压测下成为 timer/IO 放弃的吞吐瓶颈，恢复
  独立保留通道（IoRetirementMailbox 形状）但纳入同一账本与同一合同条款。
- 若 supervised-lease 在 gRPC 编排外的场景（QUIC driver、spawn 族）出现
  记账开销可观，child 追踪退化为 opt-in 层。
- 若 typestate 在新资源上被证明有编译期收益（误序成为真实 bug 类），按
  descriptor 先例逐类引入。

## 2026-11-07 删除发明常数 deadline：spawn/cancel 确定性交付语义

**选择了什么：** 同步 spawn 族与 cancel 族不再阻塞等待 owner shard 的
acknowledgement——`CoreMessage::Task`/`CancelTask` 的 reply 通道整体拆除
（含 `TaskAdmissionOutcome` enum 与 `await_task_admission`），每个结果在
调用时刻即确定。语义映射表（AGENTS.md MUST #10）：

| API | 旧语义 | 新语义 |
|---|---|---|
| `spawn`/`spawn_on`（非 worker） | Ok=已准入（阻塞 ≤1s；超时谎报 RuntimeStopping） | Ok=已投递 owner bounded inbox（确定性 try_send）；Full→Err、Disconnected→Err；准入在 owner 异步完成，防御性 slot 冲突走 tracing |
| `spawn_wait`/`spawn_on_wait` | 用户超时管容量 + 1s 常数管准入（async fn 内隐藏阻塞） | 用户超时只管容量（其文档契约），投递即返回 |
| `cancel_task`/`cancel_task_outcome` | Accepted=owner 确认已取消（阻塞 ≤1s；超时谎报） | Accepted=取消请求已投递（owner 异步执行；对不存在任务是 no-op）；NotFound 仅限 owner shard 越界；Full→Backpressured |
| worker 线程调用 | 本就无等待（reply None） | 不变 |

**拒绝了什么：** 无上限阻塞等真回执（wedged shard 挂死调用方）；为"真取消
确认"新增 async 变体（无生产调用方——`cancel_task` 仅测试使用，YAGNI）；
保留 reply 字段但无人消费（CancelIoToken 式半成品模式复发）。

**证据：** `tests/spawn_delivery_probe.rs` 双探针——busy-spin 占住 shard
单次 poll 300ms，修复前 spawn/cancel 各阻塞 270ms（RED，单次确定性）；修复
后 <100ms 返回（GREEN）。全矩阵 68 目标 GREEN；`just fast` GREEN（203+6）；
clippy -D warnings GREEN。quic_shutdown_props 间歇失败经 stash 对照在干净
main 同频率复现（5/6 过），与本报无因果（finding #49 既有）。

**推翻条件：** 若出现需要同步准入确认的真实调用方，提供显式 async 变体
（`spawn_admitted().await`），永不恢复发明常数；若 cancel 需要"真取消确认"，
同路数。`spawn` 与 `spawn_detached` 在外部线程语义现已重合，保留两个名字
作为意图标注，合并留待 supervised-lease 批次。

## 2026-11-08 验证环境优先级：Linux/io_uring 第一腿，eBPF 为内核侧证据源

**选择了什么（业主裁定）：** 开发/验证环境从"macOS 便利优先"反转——
**Linux + io_uring 是第一验证腿**（OrbStack Ubuntu VM，`just obs-ebpf`/
`just linux-safety`），macOS/kqueue 降为开发便利腿。理由是实测的：macOS 上
间歇失败的 `guard_drop_reports_drain_outcome`（finding #49）在 Linux
io_uring 腿 3/3 稳定通过；io_uring 是本架构的第一后端，其内核侧行为
（submit/park/唤醒）只在 Linux 上可见。

**eBPF 证据包落地**（`scripts/ebpf/`，VM 内 bpftrace 0.21 实测通过）：
- `io_uring_enter.bt`：enter 延迟直方图——实测主峰 2-4ms，直接量化 P5 的
  park 策略在内核侧的真实等待；
- `shard_wake_latency.bt`：shard 线程唤醒→上 CPU（主峰 8-32µs）与 park
  时长分布——准入 ACK、timer 路由、park 策略的调度真相；
- `io_uring_opcode.bt`：按 opcode 统计 SQE（内核 17 个 io_uring tracepoint
  可用，含 complete/cqring_wait）。

**Rust 探针与 eBPF 的分工边界**（写入 scripts/ebpf/README.md）：机制已知且
可构造 → Rust 探针（隔离机制 + 确定性前置 + 单次判定 + 留驻回归钉）；
机制未知或证据在内核侧 → eBPF。顺序纪律：先 Rust 探针定位机制，再按需
eBPF 验证内核行为；禁止"多跑几次看 eBPF 抓什么"。

**推翻条件：** OrbStack VM 内核（7.2-orbstack 定制）若在 tracepoint 覆盖或
行为上失真，以 CI Linux 腿/真机为准；bpftrace 版本漂移破坏脚本语法时以
实测为准（本次即被 0.21 的 `str()`/`=~` 类型规则纠正过两处）。

## 2026-11-08 混沌工程腿：内核级故障注入 + 账本 oracle

**选择了什么（业主方向落地）：** 混沌层承接 sim 腿的故障语义（loss/dup/
delay/reorder），下移到真栈：`tc netem` 网络损伤（实测可用）+ 用户态确定性
冻结原语（单 poll busy-spin）。两个实验已跑：netem 下 drain 最终完成但顶破
固定 bound（finding #52 → oracle 原则：最终完成 + 账本清零，bound 参数化）；
5s shard 冻结下交付语义/有界关停/账本清零全部成立，join 无界缺口被确定性
构造（finding #53 → join_with_timeout）。

**拒绝/边界：** bpftrace 只能观察不能注入——syscall 拒绝类故障需要 BPF LSM/
BPF_MODIFY_RETURN 的 libbpf C 组件（列为混沌套件待做项，不假装 bpftrace 能做）；
SIGSTOP 冻结单线程不可行（进程级），采用 busy-spin 原语替代（完全确定性）。

**推翻条件：** 若 ptrace SEIZE 单线程冻结在 CI 可稳定运行，替换 busy-spin
原语以覆盖"线程真死"而非"事件循环阻塞"两类冻结；BPF LSM 注入器落地后，
netem 网络损伤保留（职责不同：网络 vs syscall）。

## 2026-11-08 退役跨核任务投递：两层边界定形（代码保留，禁止新增使用）

**选择了什么（业主裁定）：**
1. **退役集**（代码保留、禁止新增调用方）：`spawn`/`spawn_on`（非 owner
   调用）、`spawn_wait`/`spawn_on_wait`、`cancel_task`/`cancel_task_outcome`、
   `ping_all`、`block_on_cpu`。实证基础：全部零生产调用方（cancel/wait 族
   仅测试、ping_all/block_on_cpu 全死）；src 内唯一跨核投递点是 grpc 启动
   （`grpc.rs:627`——supervised-lease 批次迁移为 per-core 工厂指令）。
2. **白名单**（合同认可的跨核模式）：(a) shard 私有写/全局读遥测
   （`CoreMetricsSlot` 固定槽位——业主点名的无竞争模式，命名为本仓标准形状）；
   (b) bounded 清理路由（隔离区/放弃消息——!Send 化落地前资源仍可能死于
   非 owner 线程）；(c) 控制面命令（启动工厂/有界关停/快照）。
3. **方向定形**："别移动 future，发送构造配方"——startup 邮寄工厂、
   核上自建；supervised-lease 批次迁移 grpc 启动 + quinn/hyper 适配器后
   删除退役代码。

**关于 executor::Runtime 的澄清（业主问"这是干什么的"）：** 它是最早的
单核运行时实现，现在生产路径零调用，只作为测试驱动（grpc/uring/集成测试的
`block_on` 驱动器）存活。单一上下文模型下它的定位待 Handle 批次裁决：
CPU-only 测试工具，或并入 MultiCoreRuntime 单核形态。

**拒绝了什么：** 直接删除退役代码（迁移未完成，删除即断测试与 grpc 启动）；
`#[deprecated]` 属性（内部调用方会撞 deny(warnings)——迁移完成后加）；
硬性 arch-audit grep 规则（同因，随迁移落地）。

**证据：** 退役集零生产调用方审计；grpc.rs:627 为唯一跨核投递点；本会话
全部生命周期缺陷都位于协调对象上（admission ack/关停编排/cancel 路由/done
通道），monoio/Seastar 无协调者故无此类缺陷——两层边界收敛于同形状。

**推翻条件：** 若出现合法的动态跨核放置需求（长连接重均衡），以
"fd 经 bounded mailbox 显式交接"实现（不放行 future 邮寄复活）；若
supervised-lease 的工厂指令模型在启动路径上有不可接受的复杂度，重新评估
"控制面保留有限投递能力"的折中。

## 2026-11-08 退役执行设计：删除跨核任务投递，落地方言为"构造配方"

（业主裁定：跳过两阶段保留，直接删除；多工人并行；执行后对抗性 review。）

**删除集（连同 API、消息形状与专用测试一并删除）：**
`MultiCoreRuntime::spawn`、`spawn_on`（非 owner 跨核形态）、`spawn_wait`/
`spawn_on_wait`、`cancel_task`/`cancel_task_outcome`、`ping_all`、
`block_on_cpu`、`CancelOutcome`、`CoreMessage::Task`（Send future 邮寄
形状）。调用图已全量核实（详见退役审计）。

**替代设计：**
1. `CoreMessage::StartTask { id, factory: Box<dyn FnOnce() -> Pin<Box<dyn
   Future<Output = ()>>> + Send> }` —— 所有跨线程任务投递统一为**配方**；
   工厂 Send、产出 future **无 Send 约束**（Task::from_pinned 本就不要求
   Send——!Send 化第一步无需动 Task/arena/waker，核上 future 可立即持有
   `Rc<RefCell>`）。
2. `start_on(core_id, factory)` —— 启动拓扑 API（gRPC per-core accept
   loop、examples 迁移目标）。
3. `spawn_detached` 保留为**唯一适配器 seam**（quinn Runtime trait / hyper
   Executor trait 归我们改不了）；内部实现改为把 future 装箱成返回自身的
   工厂，与 start_on 共用 StartTask 形状。
4. 核上工作 `spawn_local` 不变；控制面三动词（构造/观测/命令）不变。

**迁移清单：** grpc.rs:627→start_on；examples（hello_world/http_echo_rent/
http_echo/metrics_export/http_h3_echo）→start_on 或 spawn_detached；tests
（tonic_grpc/quic_*/engine_matrix/stress/integration_multicore/multicore_tests/
chaos_shard_freeze）→start_on；spawn_wait/cancel 专用测试删除。

**保留集（白名单）：** spawn_local、spawn_detached（适配器 seam）、
SPMR 遥测（CoreMetricsSlot）、bounded 清理路由（StartTask/CancelTimer/
CancelIoToken 消息）、控制面命令（有界关停/快照/join）。

**顺带：** finding #53 修复 `join_with_timeout`（Chaos B 已 pin 缺口）。

**推翻条件：** 若工厂指令在 quinn 适配器上产生不可接受的开销（每连接
装箱），适配器 seam 允许保留直发 future 形状并显式标注；若 !Send future
进 arena 后 waker 路径暴露 Send 隐含假设（clippy/loom 抓到），回退为
StartTask 产出 future 加 Send 约束并延后 Task 类型手术。

## 2026-11-08 退役执行完成：删除落地 + 对抗性 review 收口

（接上条执行设计。业主裁定直接删除；四迁移工人 + 两 review 镜头工人并行。）

**选择了什么（执行结果）：**

1. **删除集全部落地**：`spawn`/`spawn_on`/`spawn_on_any_core`/`spawn_on_core`/
   `spawn_wait`/`spawn_on_wait`/`cancel_task`/`cancel_task_outcome`/`ping_all`/
   `block_on_cpu`/`CancelOutcome`/`TaskAdmissionOutcome`/`await_task_admission`/
   `cancel_deferred_local_spawn`/`CoreMessage::{Task, Ping, CancelTask}`/模块级
   `pub fn spawn`/`CoreHandle::post` 的唯一退役形态测试（Ping 灌注）。核对了
   `CoreHandle::post`/`io_retirement_counts` 双双保留（新覆盖测试为它们重新
   建立了真实消费者，`#[allow(dead_code)]` 摘除）；`core_ready_hint` pub 访问器
   孤儿删除（内部 `core_ready_hints` 数据结构保留，`select_spawn_core` 仍消费）。
2. **迁移统计**：QUIC 簇 16 处 + 1 个退役前提测试删除；多核测试簇 ~37 处
   （含裸 `spawn` 清扫）；examples 11 文件 + lib.rs Quick-Start doc；bench 簇
   11 处；grpc.rs:627；手工收尾 3 漏网（scheduling_throughput/
   shutdown_quiescence/global_runtime_join——裸 spawn 不在最初 grep 模式里的
   教训：模式必须含 `.spawn(`）。
3. **随删测试的账目（删测试即删其依赖面）**：
   - `cross_shard_socket_drop_retires_under_full_inbox_pressure`（Ping 灌注
     形态随 Ping 退役）→ **同轮重建**为
     `cross_shard_socket_drop_retires_while_owner_inbox_is_saturated_with_
     recipes`：StartTask 惰性配方灌满 inbox（严禁 CancelIoToken 伪造），
     oracle 比原版更强（strong_count==1 前置断言 + mid-flight (1,1) 证明走
     mailbox 而非饱和 inbox + 终态 (0,0) 账本清零）；
   - `spawn_routes_around_the_shard_that_already_holds_runnable_work`
     （2026-10-15 行证据测试）→ 未重建，已在对应行登记证据缺口；
   - `deferred_local_spawn_can_be_cancelled_before_arena_installation`
     （cancel 前提退役）；
   - chaos_cross_core_stress：Attack 1B 改写为投递语义 pin、Attack 3 的
     cancel 分支删除、Attack 4A 的 spawn_detached 分支并入单一 start_on。
4. **review 收口修复**：src 文案 8 处（multicore.rs 六处仍推荐已删 API 含
   block_on 的 panic 文案、hyper_rt.rs 两处 1s admission-ack 陈旧理由、
   grpc.rs 一处"up to 1s each"）；start_on 跨核路径统一 DetachedTaskFuture
   每-poll panic 隔离（owner 臂包装，三条投递路径同形状）；DESIGN.md API 表
   重写 + AGENTS.md MUST NOT #11 改为完成时态（代码已删）+ EX-002 收敛目标
   改写 + findings #53 重定性（join 从非真无界，缺的是调用者可控 bound）。

**拒绝了什么：** 伪造迁移（cross_cpu_latency 测量对象=被退役能力本身，删除
而非改名续命）；用 CancelIoToken 填 inbox（unsafe 所有权路由消息不可伪造）；
给 spawn_micro/spawn_latency 保留旧测名（测的是 start_on 投递吞吐，名字必须
诚实——bench 基线作废重采）；保留 start_on 双路径的 panic 行为不对称
（executor 兜底虽存在，但同 API 两形状是隐性契约分叉）。

**证据：** `just fast` 202/202（一次 fd-recycle 干扰 flake，定性为 #54，
单测与复跑均过，非本批回归）；`just check` 全绿（exit 0）；clippy
`--all-targets --all-features -D warnings` 干净；quic_tests 3/3、
tonic_grpc+grpc_engine_matrix 13/13（串行单轮）；spawn_admission_storm bench
运行退出（0.605µs/task，无残留进程）；对抗性 review 双镜头 0 P0——删除
彻底性（全仓退役名仅剩 0 处代码残留）与回归风险（40+ 迁移点语义保真：所有
I/O 构造本就在 async block 体内，副作用执行位置从未改变）。

**基准重置（bench-smoke 纪律）：** `scheduling_throughput::spawn_complete_*`
→ `start_on_complete_*`；`spawn_micro`/`spawn_latency` 测量对象从
least-loaded 分发变为 start_on(0) 确定性投递。旧 summary.csv 全部不可比，
下次 gate 需重采同机 baseline。

**推翻条件（增量）：** 覆盖重建测试若在满 inbox 下 flake（配方 admission
与退休竞争），先查 StartTask owner 臂的 insert_external 拒绝路径，不得放宽
bound；若 spawn_detached 的 placement hint 出现真实回归而纯函数测试抓不到，
补活体验证测试而不是回退退役。

## 2026-11-08 审查九项修复：timer 所有权、gRPC 完成语义、配方 panic 与确定性探针

**选择了什么：** `SleepFuture` 的取消在触碰当前线程 wheel 前先核对
`origin_thread`（owner 就地取消，非 owner 走既有 bounded `CancelTimer`
回源）；gRPC 的 `DoneGuard` 完成所有权扩展到 accept / connection / Hyper
child 三层，`serve_with_shutdown` 不再用外层 deadline 冒充成功，改为等待
watch 真正关闭；`start_on` 的 owner 臂在构造配方处 `catch_unwind`，panic 只
记日志、不杀 worker；`busy_spin_poll` 用 `SyncSender` 入场握手替代 20ms
sleep；`chaos_shard_freeze` 默认跳过，仅 `MINISS_CHAOS_FREEZE=1` 显式运行；
`run_freeze.sh` 改用 `vm_run` + `MINISS_IO_BACKEND=io_uring`。另：accept
loop 因 fatal accept error 退出时向 sibling accept loop 与全部连接广播
stop（drain timer 移除后，一个 shard 卡死会永久撑开 done watch，而
`serve_with_shutdown` 已无外层 deadline，会无限挂——该协议行为按
MUST NOT #10 登记于任务卡，pin 缺口见 findings #61）。

**拒绝了什么：** 保留“先按当前 wheel 取消、再检查 owner”的旧顺序（会误删
同 slot/key/generation 的无关 timer）；给 `serve_with_shutdown` 保留外层
drain deadline（把超时伪装成 drained 成功）；用 `sleep(20ms)` 当“owner 已
进入阻塞 poll”的证明（只证明调度器跑过，不证明冻结）；把
`chaos_shard_freeze` 留在默认 `--all-features` 路径（会把 Linux 5s 冻结
探针拖进普通门禁）。

**证据：** 三个确定性 pin 在旧实现上单次 RED、修复后 GREEN：
`timer_residual_probe::foreign_sleep_drop_does_not_cancel_colliding_local_timer`
（双 wheel 同号，foreign drop 不得动当前 wheel 的 timer）、
`multicore_tests::start_on_constructor_and_poll_panics_leave_owner_alive`
（构造/每-poll 两条 panic 路径都不得杀 worker）、
`grpc_engine_matrix::engine_shutdown_waits_for_inflight_handler_drop`
（pending handler 必须随 connection 完成被 drop；watch 完成语义的端到端
wiring pin）。`grpc::tests::server_completion_waits_for_hyper_children` 是
watch 关闭协议的 design-model pin（MiMo 复审指正：它在旧实现上同样 GREEN，
不构成承诺-pin，只 pin “sender 克隆全部 drop 才关 watch”的协议形状）。
MiMo R2 变异实验显示 `engine_shutdown_waits_for_inflight_handler_drop`
在删除 P2 机制（child 的 `_done` 持有）时仍 GREEN（oracle 采样点晚于
watch 关闭）——故把 wrap 抽成 `supervised_child` seam 并补机制 pin
`hyper_rt::tests::scoped_child_holds_completion_until_cancelled`（删
`_done` 持有或 cancel 路径即 RED、非挂死；无 socket/fd/thread/sleep/时钟），
两个语义映射表的 pin 格改指该机制 pin +
`engine_shutdown_waits_for_inflight_handler_drop`（wiring）。
`just fast` 203/203；`just check`（exit 0，含 clippy/check-backends/
docs-audit）；三后端腿：kqueue 203/203、epoll 203/203、io_uring
`just chaos-freeze` 5.02s 绿；`arch-audit` 仅既有
测试 `unsafe` 为 needs-justification（rc=0），`unsafe-audit` CLEAN；
`diff-audit` 全部落在任务卡 allowed_files。

**推翻条件：** 若 timer 的 `TimerId` 未来携带 shard 身份，owner 核对可退化为
一次身份比较；若 `serve_with_shutdown` 的“无外层 deadline”被证明会让
control-plane 永久阻塞，改为显式返回 `Err(Undrained)` 而不是重新引入成功
超时；若 gRPC 的 `watch` scope 在 child 任务被 spawn 后仍能证明完成过早，
改为按 child 计数而不是 sender-drop。

## 2026-11-06 UDP/QUIC 多核扩展性：修复度量混淆 + io_uring UDP 每包分配

> 归并说明：本条记录 2026-11-06 的分支工作，在 2026-11-08 rebase 到 main 时并入，
> 故按并入顺序列于文件末尾（非日期顺序）。

**选择了什么：**
1. `udp_perf_client` flood 模式改为在发送任务内用非阻塞 `try_recv` 内联排空回包（每轮有界批量 + 收尾排空），删除同 runtime 的接收任务；消除发送循环不让出调度器、接收任务被饿死造成的 95% 虚假丢包；
2. `quic_perf_client` 新增 `--client-sockets`（默认 `min(connections, 64)`），每个源端口一个 endpoint，worker 轮询分配；单 endpoint/单源端口会让所有连接落入同一 `SO_REUSEPORT` 分片，使 per-core 扫描只测到一个核；
3. io_uring `Op::UdpRecv` / `Op::UdpSend` 每数据报的 4 个 `Box`（iovec、msghdr、sockaddr_storage、socklen_t）合并为单个 `UdpMsg`（盒指针移动、pointee 地址稳定），严格 echo 从 8 次分配/包降到 2 次；
4. `build.rs` 改用 `CARGO_CFG_TARGET_OS` 选择后端（原 `cfg!(target_os)` 是宿主），使 io_uring 路径可被交叉 `cargo check`；
5. 单流跨核调度选项与 QUIC 运行时路径分析记录在 `docs/quic-single-flow-scaling.md`。

**拒绝了什么：**
- 拒绝在无 Linux 实测的情况下改造 QUIC 的 `PollAdd`/multishot 接收路径（消费者 token 生命周期需整体重设计，属推测性改动）；
- 拒绝把 eBPF DCID reuseport 当作"单流跨核"方案（内核不迁移已建立流，且不改变单流只用一个核的事实）；
- 拒绝 per-packet 跨核转发（违反 AGENTS.md 热路径无跨核流量约束）。

**证据：**
- macOS：`cargo check --lib`、bench `cargo check --bins`、`cargo fmt --all -- --check` 通过；`scripts/audit_architecture.sh` 0 hard-fail；`git diff` 仅触及 allowed 目标（bench 客户端、`src/io/uring.rs`、`build.rs`、docs）；
- io_uring 代码为 Linux-only，本机无法编译/执行；build.rs 已修正目标 OS 选择，但本机无 musl 交叉 C 工具链（aws-lc-sys 编译失败），因此**未产生任何 Linux 实测数字**；
- rebase 到 main 后的移植差异：`UdpMsg::new_recv` 的 iovec 长度取 `Buffer::read_window()`（放弃分支版本的 `capacity()`，服从 main 的读边界契约），完成发布仍走 `publish_read_len`；新增 `udp_msg_tests::udp_msg_self_pointers_survive_owner_move` 固定"自引用 `msghdr` 在 slab 式移动后仍指向自身"这一不变量。

**推翻条件：**
- 若 Linux 1/2/4/8 核扫描显示 UDP 仍不随核数近线性增长，需回到 `src/io/uring.rs` 的提交/等待路径（单次 recv 提交 + park 的 `submit_and_wait` 往返）继续定位；
- 若 QUIC 单核仍显著慢于 quinn-tokio，按 `docs/quic-single-flow-scaling.md` §4 落地 async/`RecvMsgMulti` 接收。

## 2026-11-06 io_uring 资源注册特性：fixed files / fixed buffers 实现并保持 opt-in（2026-11-10 rebase 重落地到三态开关）

> 归并说明：本条记录 2026-11-06 的业主决定与实现，在 2026-11-10 rebase 到
> main（三态开关 + 约束表 + multishot/buf_ring opt-in 已落地）时重落地，故按
> 并入顺序列于文件末尾（非日期顺序）。分支原 5 个提交（default-on 初版 →
> multishot 默认接线 → 决策文档 → 短 update 修复 → opt-in 回退）在此合并为
> 三个提交，见"移植差异"。

**选择了什么：**
1. **能力必须存在**：`MINISS_URING_FIXED_FILES`（`IORING_REGISTER_FILES` +
   `IOSQE_FIXED_FILE`）与 `MINISS_URING_FIXED_BUFFERS`
   （`IORING_REGISTER_BUFFERS` + `READ_FIXED`/`WRITE_FIXED`）接入既有唯一三态
   解析器（`src/io/uring_features.rs`），与 multishot recv 一起构成三个资源注册
   类特性。业主当前口径：**运行时必须支持 io_uring 的全部特性**，注册类里
   registered buffers 比 registered files 更要紧；支持 ≠ 默认开。
2. **默认 `auto → off`（opt-in）**：`default_on()` 仍只对 `COOP_TASKRUN` 返回真。
   业主 2026-11-06 指示：只有同机 A/B 证明这些特性只改善、不回退，才把 `auto`
   默认提升为开；在此之前只交付能力与正确性，不主张默认收益。`CONSTRAINT_TABLE`
   不新增行——两个新特性与其他 flag 无内核级成对约束（2^7 显式矩阵 + 3^7 三态
   矩阵为证）。`auto` 在内核/注册 syscall 拒绝时按 `ResolutionAction::Degraded`
   记录并降级（`resolved_features()` 与日志同时可见）；显式 `on` 仍响亮失败。
3. **纯 shard-local 表**：`FixedFileTable`（`src/io/fixed_file.rs`）与
   `FixedBufferPool`（`src/io/fixed_buf.rs`）不含任何 syscall，在**任意平台**单测
   （12 项）：generation 戳 + refcount + 有界 idle-only eviction；表槽持
   `Arc<OwnedFd>` 使 fd 号在注册期间不可复用，故以 fd 号为键安全。
4. **后端接线**：构造期一次稀疏 `register_files([-1; N])` 与一次
   `register_buffers`；持久 `DescriptorLease` 首次出现时用
   `register_files_update` 装表并以 `IOSQE_FIXED_FILE` 提交（`FileTarget` 集中
   Fd/Fixed 分支，避免 18 处手写 match 漂移）；`Op::ReadFile`/`Op::WriteFile`
   租用固定 buffer 走 `READ_FIXED`/`WRITE_FIXED`，池空/超长回退普通路径；所有
   terminal 路径经既有 `release_descriptor_lease` 钩子归还租约。
5. **短 `register_files_update` 必须当失败**（原 f0cc5e0）：内核返回实际安装的
   entry 数，单 fd 安装要求恰好 1；短更新回滚表槽并回退普通 fd 路径，否则表会
   声称一个内核并未安装的 fd。
6. **未实现 direct descriptors**：accept/open 的 `IORING_FILE_INDEX_ALLOC` 需要把
   `CompletionKind::Accept { fd: OwnedFd }` 改成索引完成类型并改 net 层所有权，
   超出本范围；当前 accept 仍回退普通 fd 表，fixed files 服务其后的 SQE。

**拒绝了什么：**
- 拒绝在同机 A/B 无回退证据前把任一资源注册特性 `auto` 默认提升为开（业主
  2026-11-06 指示）；能力已实现，是否进默认由 `just bench-uring-flags` 配对测量
  决定；
- 拒绝为 fixed files/buffers 发明内核约束行（无事实依据）；
- 拒绝把固定 buffer 的额外拷贝包装成性能收益——只交付能力与正确性；
- 拒绝让 fixed files 服务 plain `submit` 的逐操作 `dup`（无稳定身份，且会把
  dup 出来的 fd 常驻注册表）；只对 `submit_with_descriptor` 的持久租约生效；
- 拒绝在本范围改造 net 层完成类型以支持 direct descriptors。

**证据：**
- macOS/kqueue（本机唯一可执行腿）：`just fast`、`just check`（fmt + clippy
  `--all-targets -D warnings` + check-all-targets/all-features +
  check-backends + test-regular + docs-audit）、`cargo test --lib`（217 通过，
  含 2^7/3^7 解析矩阵与 12 项纯表单测）、`just arch-audit` 无 hard fail 且
  `src/io/uring.rs` 无新增 needs-justification 条目；
- Linux/io_uring 真实编译（rust:1.98-slim + `MINISS_IO_BACKEND=io_uring`）：
  `cargo check --lib --tests` 与
  `cargo clippy --lib -- -A warnings -D clippy::undocumented_unsafe_blocks`
  干净；`cargo test --lib` 的失败集 = main 基线 47 项 EPERM（docker seccomp
  封锁 `io_uring_setup`）+ 本次新增 3 项同因失败，**无新增失败机制**；
- 运行时证明脚本：`scripts/verify_io_uring_resource_features.sh`
  （`just uring-resource-features`），在能构造 ring 的内核上跑显式
  WRITE_FIXED/READ_FIXED 往返、持久租约装表 + `IOSQE_FIXED_FILE` 读回、
  `Op::Close` 退役表项、默认集合仍全关。**本机（容器）无法执行**，故这三个
  Linux 运行时断言目前是"已编译、未运行"，与 multishot 族的既有状态一致。

**移植差异（rebase 到 main 后，服从 main 的代码赢）：**
1. 保留 main 的 `ResolutionAction` 集合，仅新增 `Degraded` 一个 variant；main
   既有的 legacy `MINISS_URING_BUF_RING` 降级由裸 `warn!` 改为记录
   `Degraded` + warn（同一"auto 决议必须浮出"原则）。
2. `Op::ReadFile` 在 main 里以 `Buffer`（而非 `len`）提交，读长度为
   `read_window()`；fixed 路径据此租 buffer、SQE 长度取 `read_window()`，
   完成拷贝走同一 `publish_read_len` 契约（先校验池区域与读窗口再拷贝）。
3. `FileTarget` 覆盖 main 新增的 opcode（`SendZc`、`RecvMultishot`、
   `UdpRecv`/`UdpSend` 的 `UdpMsg` 形态）；main 的"每数据报一次分配"UdpMsg
   未被回退（只把 `types::Fd` 换成 `target(fd).recv_msg/send_msg`）。
4. 分支 84cd185 的"multishot recv/buf ring 默认开"与 921c3b0 的"回退为 off"
   合并为空：main 早已是 off，同一决定的最终状态已存在，故不再制造
   default-on/default-off 的中间提交。
5. fixed files 的退役路径按 main 的 `dup` 语义重新定性:plain `submit` 对每条
   操作 `dup` 一个 fd,因此只有 `submit_with_descriptor` 的持久租约能识别注册
   身份;`Op::Close` 永不走 fixed 索引(内核会顺带清表项),而退役的常态路径
   是表满时的 idle eviction 与 ring 析构。代价显式记账:注册缓存容量
   (`MINISS_URING_FIXED_FILES_MAX`)即该 shard 被钉住的 fd 上限。
6. 分支 bd1fab7 的决策记录按 main 的"文件末尾追加 + 归并说明"格式重锚定
   （main 顶部是表格行，尾部是分节体）；特性策略文档改为在 main 既有
   `docs/review/io-uring-feature-policy.md` 末尾追加"资源注册类特性"一节，
   并修正该文"fixed files 文档缺席（不实现）"的旧表述。

**推翻条件：**
- 若同机 `just bench-uring-flags` 配对 A/B 证明某特性吞吐/尾延迟不回退（且有
  净收益），则把该特性的 `default_on()` 提升为开，并把证据回填本行；
- 若目标硬件 A/B 证明固定 buffer 的额外拷贝使文件吞吐回退，维持
  `FIXED_BUFFERS` 默认 off，仅保留开关；
- 若固定文件表在短连接高并发下 eviction 线性扫描成为热点，改为 O(1) idle
  free-list 或调小 `MINISS_URING_FIXED_FILES_MAX`；
- 若注册表长期持有 `Arc<OwnedFd>` 使 fd 数在长连接高并发下逼近上限（隔离区
  回收被表槽阻塞），需要按 shard 记账并把 idle 回收挂到事件循环边界，而不是
  只在表满时回收。

## 2026-11-11 活体资源收支不变量 + `assert_quiescent!` 进入 test-regular

forensics 第一梯队第 3+4 项（`docs/review/defect-forensics-2026-10.md` §5）：
把"获取/释放配对靠约定维持"这一类（P3：findings #40/#43、D24/D25/D26b）
从 flaky 挂死变成同秒确定性失败。

**选择了什么：**

1. **每后端 shard-local `ResourceLedger`**（`src/io/mod.rs`）：四个
   `Cell<u64>` —— descriptor lease acquired/released、pending op
   acquired/released，只由后端 owner 线程写（AGENTS MUST #3/#6：与
   `CoreMetrics`、`MioBackend::park_left_events` 同一纪律），无原子、无锁、
   无跨核流量。计数与断言统一 gate 在 `cfg!(any(test, debug_assertions))`：
   release 构建里连 `Cell` 写都不存在，热路径与没有本模块的构建等价。
2. **不变量是收支方程，不是"永远为零"**：`released == acquired - in_flight`，
   其中 `in_flight` 取后端自己的表占用（lease 表扫描 / pending slab·slot
   占用）作为 ground truth，不引入第三个计数器。断言点在各 drain/park 尾部：
   mio drain tail、mio poll-error tail、mio park entry、mio park tail；
   io_uring fused drain tail、plain drain tail、park entry、park tail。
   quiescence 形 `acquired == released ∧ held == live == 0` 由
   `ResourceBalanceSnapshot::is_balanced_and_empty()` 表达，并进入
   `CoreTerminationSnapshot::is_zero()`。
3. **两个半场各覆盖一类缺陷**：方程抓"配对漂移"（清表不计数、计数无表变动、
   槽位既未回收也未复位）；quiescence 半场抓"永不释放"（条目仍在表里，方程
   依然平衡——D24 残差正是这一类）。二者缺一都不是 oracle。
4. **退役后发布一次**：`termination_snapshot().cores[*].resources`；reader 只在
   `join` 之后读，不引入运行中读端。
5. **`assert_quiescent!`**（`tests/common/quiescent.rs` 的 `QuiescenceGuard`）
   = 归零 termination snapshot + 进程 fd 计数差（Linux `/proc/self/fd`、macOS
   `/dev/fd`，容差 +2，有限 settle 窗口，`Drop` 里 bounded cleanup）。作为
   runtime-constructing 测试的最后一行；初批落在
   `tests/shutdown_quiescence.rs` 两个用例（loaded shutdown with timer tasks、
   pending UDP socket leases），从 `just stress` 提升进 `test-regular`，原
   `stress_test` 用例不动，迁移按增量推进。
6. **方程自身另加 Tier-1 pin**（`io::resource_ledger_tests`，纯 `Cell` 算术，
   无 socket/fd/thread/sleep/时钟）：合法在途集不报错、quiescence 判定、以及
   两个漂移方向（清表不计数 → 断言；无准入却计数 → 断言）。

**拒绝了什么：**

- 全局原子计数器（MUST #6：per-request 原子就是 cache line 乒乓）；把计数放进
  运行中可读的 metrics slot 让读端在数据面聚合。
- "不变量 = 永远为零"：会把所有合法在途 I/O 变成噪声，并且恰好看不见 D24 类
  "永不释放"（条目仍在表里，方程平衡）。
- 在 `src/executor.rs` 里断言：executor 手里没有表，只能看自己记账的借还，
  "表格真相"不可见；backend 的 drain/park 尾部同时握有借还点与表，是唯一能
  验证方程两侧的位置（这也是本卡允许 executor.rs 但最终没用它的理由）。
- 让 release 构建也维护计数（原实现的两条无条件 `Cell` 加法）：每 I/O 多两次
  写与"MUST #6 热路径零成本"相悖。改为 debug-only 后 release 只保留
  `held`/`live` 真值，`is_balanced_and_empty()` 退化为半点仍能报出泄漏。
  **已知代价（显式记录）**：release 构建里四个 acquire/release 字段读 `0`，
  因此"断言准入发生过"的测试必须在 debug/test profile 跑（所有 `just` gate
  命令都是）；例如 `tests/chaos_cancellation_storm.rs` 的
  `pending_ops_acquired > 0` 属这一类，它不在任何 gate 配方里，且该文件不在本
  卡 `allowed_files` 内，故只记录不改。
- 放宽 fd 半场容差 / 忽略并行失败来"解决" finding #49：并行同二进制互相看到
  对方 runtime 的 fd 是 oracle 缺陷（应按测试隔离或二进制内串行化解决），不以
  放松断言冒充绿灯（MUST NOT #9）。

**证据：**

- 两个方向的确定性变异（landing 前做过并复原）：mio drain take 里去掉
  `op_released()` → 首个完成的 op 即报
  `pending op ledger imbalance at mio drain tail: acquired=1 released=0
  in_flight=0`；io_uring fused drain 去掉 `release_descriptor_lease` →
  `pending_udp_shutdown_reclaims_socket_leases_quiescently` 以
  `descriptor_leases_acquired=8 released=4 held=4` 失败。
- 新增四个方程 pin：`io::resource_ledger_tests::
  snapshot_quiescence_requires_balance_and_emptiness`、
  `release_path_that_clears_the_table_without_counting_trips_the_equation`、
  `counted_release_without_an_admission_trips_the_equation`、
  `pending_set_entry_added_without_counting_trips_the_equation`
  （`cargo test --lib` 4/4 通过，同批 lib 221 测试全绿；`cargo check
  --release --lib` 与 `cargo clippy --lib -D warnings` 干净）。
- `just fast` 与 `just check`（macOS/kqueue，Tier 1/2）绿。
- 文档：`docs/METRICS.md`「Resource-balance diagnostics」记载计数口径、方程、
  断言点、release 形状与已知 limit；findings #7/#40/#43 回填本 oracle 的定性。

**推翻条件：**

- 若 release 构建也需要收支证据（例如生产中要抓 D24 类残差），把 gate 换成显式
  cargo feature（`--features resource-ledger`），并在该 feature 下用同机 A/B
  承认热路径成本，而不是静默恢复无条件计数。
- 若出现第三种资源族（buffer ring、timer slot、registry slot）同样以"借还靠
  约定"维持，必须并入同一账本（或统一 OwnerMailbox 账本）而不是另起一套
  计数器；否则本行不覆盖它。
- 若 fd 半场在 `--test-threads>1` 下持续产生 finding #49 式噪声，改为
  shard-local fd 记账或二进制内串行化 guard，不放宽容差。
- 若某个后端新增 completion 路径却既不改表也不走既有 terminal 回收点，方程会
  在首个走该路径的 op 上失败——那是本 oracle 工作正常，撤回条件是"该路径合法
  且表不再是真相"，不是"放宽断言"。

**架构审计：** 新增状态全部是 shard-local `Cell<u64>`（owner 线程独占写），
无原子、无锁、无跨核流量、无 runtime 创建、无热路径阻塞调用。唯一跨线程可见
面是既有的 `OnceLock<CoreTerminationSnapshot>`（worker 退出时写一次，`join`
之后读）。fd 计数 helper 只跑在测试线程上。

## 2026-11-11 QUIC sim 可重放性与排空语义：fixture 证书 / 播种 endpoint RNG / 双向 bounded transport（findings #64）

**选择了什么：**

1. **世界必须可重放，否则没有 pin**。`common/quic_sim` 的确定性契约
   （same seed + schedule = identical world）此前不成立：自签证书每次现生成
   （ECDSA 签名是 DER 整数编码，长度逐次不同 → TLS 记录长度 → 分段 → 每个
   `submit` 的 RNG 抽取整体错位），且 quinn-proto 每个 endpoint 的 `StdRng`
   从 OS 播种。改为：`tests/common/quic_sim/sim_test_{cert,key}.der`（ed25519，
   签名定长，SAN=DNS:localhost）作为 checked-in fixture；两个 endpoint 都走
   `EndpointConfig::rng_seed`。实测同一 `Schedule` 连跑 20 次 counters 逐字段
   相同。
2. **排空预算与场景 bound 分开表达**。`run_sim` 推进预算具名为
   `SIM_DRIVE_BUDGET = 25s`，并新增 `assert!(!report.timed_out)`；场景的
   `IDLE_TIMEOUT`(1500ms) 同时施加于 client 与 server transport
   （`sim_client_endpoint_with_transport`）。判据是：世界只允许因**场景自己
   声明的 bound** 收敛，不允许因 quinn 默认 30s idle timeout 收敛。
3. **模拟器不假装能测 path MTU**：`SimUdpSocket::may_fragment()` 回到 trait
   默认 `true`（= quinn 关闭 MTUD），与真实 UDP socket 常见行为一致。
4. **`assert_sim_drained` 不动**：books 方程 + `is_quiescent()` 逐字保留；
   off-by-one（unreachable 同时计 delivered）在计数器侧修正，不在断言侧放宽。

**拒绝了什么：**

- **把预算抬到 40–60s 让它变绿**：残留任务确实会在 30.007s/33.9s 自然终结，
  但那意味着"一条握手全丢的连接把整个调度拖住 30s"继续存在，只是被更大的
  窗口掩盖（MUST NOT #9 的另一种形式：用放宽阈值换绿）。
- **给 `sim_client_run` 的每个 await 套 `sim_timeout`**（real leg 的形状）：
  正确但不是本次的因——瓶颈是 client transport 的 30s idle timeout，套 await
  上界只是绕过它；先修 transport 对称性，必要时再补 await 上界。
- **在 `assert_sim_drained` 里容忍 `timed_out`**：把"仍在跑"与"有残留"混成
  一个信号，等于放弃区分 hang 与泄漏。
- **为 MTUD 断言加 quinn-proto 版本 pin**：assert 是 quinn-proto 内部的 debug
  断言，模拟器不该靠"能触发它"来测 path MTU；关掉 MTUD 是建模选择，不是绕过
  一个已定位的上游缺陷（触发条件未最小化，故不下"上游 bug"结论）。
- **用随机证书 + 固定 seed 硬凑"看起来稳定"**：同一 Schedule 会给出不同世界，
  任何 pin 都只是偶尔通过。

**证据：**

- 修复前：同一 `Schedule` 提交 127/132/156/176 个数据报；seed 182 在 30s 预算
  下 `tasks_spawned: 12 / tasks_completed: 4`，`timers=[30007ms]`，
  `report.timed_out: true`；把预算加到 40s/60s 同 Schedule 静止。
- 修复后：同一 `Schedule` 20/20 次 counters 逐字段相同；seed 182/77 在 25s
  预算内静止。
- 反向验证（landing 前做过并复原）：撤掉 client 侧 bounded transport →
  `findings64_lost_handshake_is_bounded_by_the_scenario_idle_timeout` 以
  `world still busy after 25s`（`leftovers=tasks=8`）失败；恢复旧的双计数 →
  `findings64_unreachable_datagram_closes_the_packet_books` 以 books 方程失败。
- `cargo test --test quic_lifecycle_props -- --test-threads=1` 7/7；
  sim-flavor property 600 case 扫描 0 residue（最大虚拟耗时 15.7s）；
  `quic_sim_canary` 3/3、`quic_acceptor_props` 8/8（共用 sim 模块的两个
  二进制）；`just fast` GREEN。

**推翻条件：**

- 若 `SIM_DRIVE_BUDGET` 被抬到 > 30s（或 quinn 默认 idle timeout 降到预算以下），
  第 2 条的判据失效：必须改为按场景推导的 deadline，或保留 `!timed_out` 并在
  fixture 之外再加"虚拟总耗时上界"断言。
- 若 rustls/quinn 后续把更多随机量引入 packet 长度（例如新的 PQ key share
  长度可变），fixture 证书 + 播种 endpoint RNG 不足以保证可重放——届时改用
  `TransportConfig::initial_mtu` 固定分段，或在 harness 里对 `submit` 长度做
  记录式回归（比对整条 trace）而不是只比 counters。
- 若确需在 sim 中覆盖 path-MTU 行为，先给 `mtud.rs:88` 的 debug_assert 做最小
  复现并单独立项（可能是上游缺陷），再打开 `may_fragment()=false`。
- 若将来出现 QUIC 之外的协议仿真需要"虚拟世界可重放"，本条的 fixture 证书
  + 播种 RNG 两条做法应抽成 `common/` 的共用约定，而不是每处各自实现。

**架构审计：** 全部改动在 `tests/common/quic_sim/`（测试仿真器）与
`tests/quic_lifecycle_props.rs`（属性测试）+ 两个 `.der` fixture + 文档。没有
触碰生产 `src/`：无新增共享状态、无锁、无原子、无 runtime 创建、无跨核流量、
无热路径阻塞调用。仿真器自身的 `parking_lot::Mutex`（世界锁）保持既有形状
（只在叶子状态访问期间持有，不跨 poll/waker）。

## 2026-11-11 shard-local sync 原语（批次 3 phase 1）：facade 复用 `local-sync`，缺口三个手写

**选择了什么：**

1. **新公开模块 `src/sync.rs`，最小完备集全部 `!Send`**：`oneshot`、
   `mpsc::bounded`（**只有** bounded，无 unbounded）、`watch`、`Notify`、
   `Semaphore`、`Mutex`、`RwLock`。每个原语在模块文档里带语义映射表
   （tokio 语义 → miniss 语义 → 等待/阻塞差异 → pin 测试名，AGENTS.md
   MUST #10），测试固定在 `tests/sync_primitives.rs`。
2. **`local-sync` 0.1.1（monoio 团队）承担 oneshot / mpsc::bounded /
   Semaphore**，我们只包一层 facade（`src/sync.rs` 里的 newtype + 转发）。
   业主裁定 2026-11-11："复用经过验证的 crate，不要手搓"。
3. **`watch` / `Notify` / `Mutex` / `RwLock` 手写**，构造与 `local-sync`
   同构：`Rc`/`Cell`/`RefCell` + 每个原语一条本地 waker FIFO 队列
   （`WaitQueue`，`Weak<WaitSlot>` + 唤醒时清理死槽）。手写的理由不是偏好，
   而是事实：**`local-sync` 0.1.1 没有这三个/四个原语**（crate 只导出
   `oneshot` / `mpsc` / `semaphore` / `OnceCell`），`watch`、`Notify` 是任务卡
   明确授权手写的两项，`Mutex`/`RwLock` 是同一授权精神下的最小补齐。
4. **跨核通信明确不在本模块**：模块文档开头即写清，跨 shard 只有有界
   inbox（含 `CoreMessage::StartTask` 构造配方）+ SPMR 槽位
   （MUST NOT #11）。本模块不提供任何 `Send` 原语。
5. **值所有权语义两处刻意的简化**（均进语义映射表，均有用例）：
   - `Mutex` 的 guard 在加锁期间**持有值**（`Option<T>` 搬入/搬回），
     因此 `Deref`/`DerefMut` 不需要 `RefCell` 借用，不会 poison；
   - `RwLock` 读者拿 `Rc<T>` 快照，写者取走快照并在解锁时发布回去，
     代价是每次写获取搬一次值、分配一次 `Rc`，收益是读 guard 无借用、
     无 panic 路径。
6. **`Notify` 的通知是真实交接**：`notify_one` 把槽位标记 `notified` 后唤醒，
   被唤醒的 `Notified` 在 `Drop` 时若尚未消费则 `hand_off()` 转交（tokio 兼容），
   不会静默丢失。

**拒绝了什么：**

- **手搓 oneshot / mpsc / Semaphore**（业主裁定已排除；这些正是 `local-sync`
  覆盖且被 monoio 生产使用的那三个）。
- **重新引入 unbounded mpsc**：AGENTS.md MUST NOT #5，槽位与语义表都只给
  bounded。
- **为对齐 tokio 加 `try_send` / `capacity()` / `len()` / `acquire_many` /
  `send_modify`**：`local-sync` 内部无这些钩子，硬造会在热路径重复实现
  permit 记账；本相位记成已知缺口（写进语义映射表），留给真正需要它的
  phase 2/3 调用方立项。
- **在 `src/sync/` 目录里拆多文件**：任务卡 `allowed_files` 只放行
  `src/sync.rs` 单文件，不越界。
- **测试用 `tokio::time::timeout` / 线程 / sleep 做上界**：见证据（MUST #10
  的变异教训）。

**证据：**

- **`local-sync` 的 `!Send` 主张先在源码里核实，再依赖**：`oneshot::{Sender,
  Receiver}` 持 `Rc<Inner>`；`mpsc::bounded::{Tx, Rx}` 持 `Rc` 通道状态；
  `semaphore::Semaphore` 是 `RefCell` 内部状态 + `NonNull` 链表。整个 crate
  只有内部 `LinkedList`/`Pointers` 辅助类型有 `unsafe impl Send/Sync`（且带
  `T: Send`/`T: Sync` 约束），**没有任何公开类型被手动标记 `Send`**。
- **`!Send` 是编译期 pin**：`tests/sync_primitives.rs::
  sync_primitives_are_not_send_or_sync` 用
  `static_assertions::assert_not_impl_any!` 钉住 7 个原语 + 3 个 guard。
- **变异实验（MUST #10 要求的"删掉承诺必须失败而不是挂死"）**：逐个删掉
  `Mutex` 解锁唤醒、`watch::send` 唤醒、`RwLock` 读 guard 释放唤醒、facade
  `Semaphore::add_permits` 转发、`watch::send` 的 receiver 计数检查、
  oneshot facade 的 `send` 转发 —— 每一处都让对应 pin 以 `rc=101` **失败**
  （`future is pending with no wake source` / 断言失败），**没有一次挂死**。
  过程中还抓到自己的一处假 pin：`mutex_unlock_wakes_waiter` 最早写成
  同一 `join!` 里先释放后等待，删掉唤醒它照样通过（与 MUST #10 记录的 M2
  同一机制）；已改成"先注册 `Probe`（自带 waker 计数）→ 再释放 → 断言收到
  1 次唤醒"的机制探针，重跑变异后才失败。
- **测试 harness 是确定性的**：`run_bounded` 用单一 future 的 wake 计数驱动，
  pending 且计数未增即 panic（"promise is not redeemable"），并有 256 次
  poll 预算；`Probe` 给单个 waiter 独立 waker 计数。零 socket / fd / thread /
  sleep / wall clock。
- 验证：`just fast` 全绿（223 lib 测试 + 6 模型测试 + arch-audit
  `NEEDS JUSTIFICATION`(既有 `unsafe`/`SeqCst`) + Tier-1 负清单 GREEN）；
  `just check` 全绿（fmt、no-ignored、clippy `-D warnings`、`--all-targets
  --all-features`、后端编译矩阵、`test-regular`、`docs-audit`）。
- **诚实记录一次一次性 flake**：某次 `just check` 里
  `tests/quic_shutdown_props.rs::guard_drop_reports_drain_outcome` 失败
  （`connection not accepted` + `drop-path drain outcome not published within
  the bound`，耗时 10.17s 刚好触到 bound）。该用例随后单跑 4 次全绿、
  把我的改动整体回退后单跑也绿、再跑完整 `just check` 也绿。本 diff 到
  QUIC 路径没有因果链接（不共享状态、不加原子、不改进程内时序），故记为
  **已观察到但未复现的负载敏感 flake**，未改 timeout、未跳过，留给该用例的
  归属批次按 MUST NOT #9 立机制探针（本 card 的 `allowed_files` 不含
  findings 文件，故记录在本行 + 计划文档）。

**推翻条件：**

- 若 `local-sync` 后续版本自带 `watch`/`Notify`/`Mutex`/`RwLock`，手写实现应
  被删除并让位（公开 API 不变，只换内部）。
- 若 phase 2/3（`miniss::tokio` 门面、tonic client 腿）真的需要
  `try_send`/`capacity`/`acquire_many`/`send_modify` 或 owned-watch
  `send_replace`，则为这些方法单独立项，并优先用 `local-sync` 上游能力而不是
  在本模块重造 permit 记账。
- 若真实负载下 `RwLock` 的"写获取搬值 + 一次 `Rc` 分配"出现在 profile 里，
  改为读者持 `Ref`（自引用代价）或改用别的形状需要新证据。

**架构审计：** 全部新增状态都是 shard-local：`Rc`/`Cell`/`RefCell` +
`Weak` waker 队列，`src/sync.rs` 内 **无** `Arc`、无 `Mutex`/`RwLock` 同步
原语（名字只是公开 API 的借用）、无原子、无 `unsafe`、无 runtime 创建、无
阻塞系统调用、无跨核流量、无全局队列；`local-sync` 依赖同样只引入
`Rc`/`RefCell` 状态。`tests/sync_primitives.rs` 的 `Arc<AtomicUsize>` 只存在于
测试 waker 计数（非生产路径）。涌现概念登记：新增 `WaitQueue`/`WaitSlot`
（本模块内部唯一新增抽象，服务于四个手写原语，不是平行半成品系统）；
`Probe`/`run_bounded`/`WakeCounter` 是测试脚手架，属于 MUST #10 的 pin 机制，
不是产品概念。

## 2026-11-11 `miniss::tokio` 门面（批次 3 phase 2）：最小表面 + 原生 `tokio::io`，适配器只持有 in-flight future

> **2026-11-11 撤销（业主裁定）：** 本条的门面形态已被同日后续条目「Tokio
> 兼容形态修正：原生 impl 落在自家类型上，删除 `miniss::tokio`」取代。原生
> `tokio::io` impl 的结论保留（改落 `src/compat.rs` 的 `AsyncTcpStream` 上）；
> namespace、newtype 与 listener/UDP 适配器删除。

**选择了什么：** 新增公开模块 `src/tokio.rs`（`pub mod tokio;`），形态是
**门面而不是分叉**——每个条目要么是既有 miniss 类型的 newtype，要么是重导出：

- `tokio::net::TcpStream` 包 `AsyncTcpStream`，**原生**实现
  `tokio::io::AsyncRead`/`AsyncWrite`（`poll_read` 直接委托 `futures::io` 的
  `poll_read`，`poll_flush`→`poll_flush`，`poll_shutdown`→`poll_close`
  = `shutdown(SHUT_WR)`，`is_write_vectored`=true），用户不再写 `.compat()`。
- `tokio::net::{TcpListener, UdpSocket}` 用**每个方向一个装箱 future** 的
  shard-local 适配器桥接 miniss 的 future 形状 API。
- `tokio::time` 重导出 `sleep`/`timeout`/`Interval`/`Sleep`/`Timeout`/
  `Elapsed`(= `TimeoutError`)/`Instant`/`Duration`。
- `tokio::task::spawn_local(&runtime, fut) -> Result<TaskId>` 映射到
  `MultiCoreRuntime::spawn_local`。
- `tokio::sync` 再导出 `crate::sync`（phase 1）。
- 按业主 2026-11-11 裁定保持最小：**没有** `process`/`signal`/`fs`/`rt`
  表面，没有多线程 `spawn`，没有 `spawn_blocking`，没有 `JoinHandle`。

**拒绝了什么：**

- **在门面内部用 `tokio_util::compat`**：任务卡明确要求原生 impl；compat 会把
  `futures::io` 再包一层，且用户仍要 `Unpin`/`AsyncRead` 两套概念。
- **给 `TcpListener::poll_accept(&self)` 造自引用 future**：`accept` 是
  `&mut self` 的 async fn，把它的 future 存回同一个结构就是自引用（需要
  unsafe 或 `Rc<RefCell<>>`+guard 搬移）。改为把监听器**移进** future、完成时
  移回，`local_addr` 在 bind 时缓存 —— 零 unsafe、零锁。
- **给 UDP 复制 miniss 的后端提交流程**（直接构 `Op::UdpRecv`）：那会绕过
  `src/net.rs` 的 rent 语义并在门面里复制一份后端调用，且需要给
  `AsyncUdpSocket` 新开 pub 方法。改为 `Rc<AsyncUdpSocket>` 克隆进 future +
  既有的 `recv_from_rent`/`send_to_rent`（future 自带 buffer，不自引用）。
- **`TcpStream::connect` 接受 `ToSocketAddrs`/字符串**：域名解析是阻塞系统
  调用（AGENTS.md MUST NOT #7 禁止在 shard 上做），保持 `Into<SocketAddr>`，
  文档写明“控制在控制面解析”。
- **`spawn_local` 隐式找当前 runtime**（tokio 的 thread-local runtime 形状）：
  miniss 的 shard 上没有 runtime 句柄 TLS（只有 `CoreHandle` 消息 inbox），
  凭空加一个 runtime TLS 注册表就是新的全局可变态。改为显式传
  `&MultiCoreRuntime`，签名差异写进表；`JoinHandle` 也不提供（需要完成通知
  就用 `sync::oneshot`）。
- **`ReadBuf::unfilled_mut()` 的 unsafe 路线**：tokio 的 `ReadBuf` 未填区可能
  未初始化，而 miniss 的借式读只接受初始化过的 `&mut [u8]`；用
  `initialize_unfilled()`（tokio 自己的默认 `poll_read` 也这么做），代价是
  慢路径上一次 memset，写进语义表。

**证据：**

- 语义映射表（AGENTS.md MUST #10）：`src/tokio.rs` 模块文档是总索引，`net`/
  `time`/`task` 三个子模块各自一张四列表（tokio 语义 → miniss 语义 → 等待/
  阻塞差异 → pin 测试名）；`sync` 沿用 `src/sync.rs` 的单一真相源。
- Pin：`tests/tokio_facade_net.rs`，15 个测试，全部 loopback + 每个等待都套
  `time::timeout(BOUND=10s)`，无 `#[ignore]`，无无界等待。编译期 pin：
  `assert_not_impl_any!(…: Send, Sync)`（三个 net 类型）、`Unpin` +
  `AsyncRead`/`AsyncWrite` 断言、重导出同一性（`time::Sleep` =
  `timer::SleepFuture`、`tokio::sync::Notify` = `sync::Notify`）。
- **变异实验（承诺删掉必须失败而不是挂死）**：`poll_read` 丢掉
  `buf.advance(filled)` → roundtrip 0.01s 失败；`is_write_vectored` 改成 false
  → 0.00s 失败；`poll_shutdown` 退化成 `poll_flush`（不发 FIN）→ 10.0s 后被
  peer 的 socket `read_timeout` 抓住失败（有界，非挂死）；`is_armed` 恒 false
  → 0.01s 失败；`spawn_local` 丢掉 future → 立刻
  `the spawned task must run within the bound: Disconnected`。另记一条**诚实
  的无效变异**：把 UDP 回收路径的 `received.min(dst.len())` 去掉、或把 arm
  容量写死成 64 KiB，两处都**没有**让截断 pin 失败 —— 因为 arm 容量来自
  `buf.remaining()`，socket 层已经截断，`min` 只是“换更小 `ReadBuf` 再 poll”
  的防御。该 pin 钉的是**可见承诺**（截断即丢弃：第二个 recv 必须从下一条
  数据报边界开始），而不是那段防御代码。
- 验证：`just fast` / `just check`（fmt、no-ignored-tests、clippy -D warnings、
  `--all-targets --all-features`、后端编译矩阵、test-regular、docs-audit）见
  任务报告；`just arch-audit` 无新增 hard fail。

**推翻条件：**

- 若 phase 3 的 tonic client 需要 `spawn_local` 的完成通知（`JoinHandle`）或
  `TcpStream::peer_addr`/`local_addr`，按“有真实调用方再补”补在门面里，而不是
  提前铺开 tokio 全表面。
- 若真实调用方（hyper/tower/h3）确实并发 poll 同一个 `TcpListener`
  （tokio 允许 `&self` 多任务 accept），单 in-flight accept 会丢一次唤醒；届时
  改成每 listener 一个显式 accept 队列/其它无锁形状需要新证据，而不是加锁。
- 若 tokio 的 `ReadBuf` 语义需要避免那次 memset（可测的大缓冲区热路径），
  再评估给 `src/net.rs` 增加一个接受未初始化目标的读入口（那是 net.rs 的
  设计问题，不是门面的）。

**架构审计：** 全部新增状态都是 shard-local：`TcpListener` 的
`RefCell<Option<AcceptState>>` + 缓存的 `SocketAddr`、`UdpSocket` 的
`Rc<AsyncUdpSocket>` + 两个 `RefCell<Option<Pin<Box<dyn Future>>>>`，都只被
创建它的 shard 触碰，`!Send` 由编译期断言钉住。**没有**锁、原子、`Arc<Mutex>`、
runtime 创建、热路径阻塞系统调用、无界队列、全局队列或跨核流量；跨核形状仍
只有有界 inbox + `CoreMessage::StartTask` 配方 + SPMR 槽位（MUST NOT #11）。
涌现概念登记：`AcceptState`/`ArmedAccept`/`ArmedRecv`/`ArmedSend` 是“持有
in-flight future 的 poll 适配器”这一**任务卡已授权形状**的四个内部别名
（不是平行半成品系统）；`TcpListener::is_armed` 是诊断/测试用只读谓词，用来
pin 适配器自身的形状。唯一 `unsafe` 是 accept `addr: None` 回退里的
`ManuallyDrop<TcpStream>::from_raw_fd` + `peer_addr()`，带即时 SAFETY 注释。

## 2026-11-11 Tokio 兼容形态修正：原生 impl 落在自家类型上，删除 `miniss::tokio`（业主裁定）

**选择了什么：**

- `tokio::io::AsyncRead` / `AsyncWrite` **直接实现**在
  `rust_miniss::net::AsyncTcpStream` 上（孤儿规则：外部 trait + 本地类型），
  落在既有 `src/compat.rs`（该模块本来就是 tokio 生态 compat 的家），不再有
  newtype 门面。适配机制原样保留：`poll_read` 先
  `ReadBuf::initialize_unfilled()` 再委托 `futures::io` 的借式读家族
  （`filled` → `advance`，EOF 为空）；`poll_shutdown` = `poll_close` =
  `shutdown(SHUT_WR)` 半关；`is_write_vectored()` = true（同一路径真做
  `writev`）。
- `time` / `task` / `sync` **不提供**任何 tokio 形状的 re-export：用户写
  `timer::sleep` / `timer::timeout` / `timer::Interval` /
  `MultiCoreRuntime::spawn_local` / `rust_miniss::sync`。
- 语义映射表（MUST #10）搬到 `src/compat.rs` 模块文档：`tokio trait 语义 →
  miniss 类型语义 → 等待/阻塞差异 → pin 测试名`，另附「用 miniss 名字」对照表
  （timer / spawn_local / sync / listener / UDP 各给出 pin 名与不提供理由）。
- 监听器与 UDP **不做适配器**：`tokio::io` 没有 listener/datagram 的 trait 可
  实现；`AsyncTcpListener::accept` 与 `AsyncUdpSocket::{recv_from, send_to}`
  本来就是 async fn 形状，且 `AsyncUdpSocket` 本来就 `Send + Sync`（门面的
  `Rc` 包装反而把这个类型变窄成 `!Send`）。

**拒绝了什么：**

- `miniss::tokio` 门面 namespace（`net::{TcpStream,TcpListener,UdpSocket}`
  newtype + `time`/`task`/`sync` 再导出）：业主裁定「work-stealing vs
  thread-per-core 意味着用户代码永远不可能相同；目标是用户少做底层工作、少
  操心，不是照抄 tokio」。门面只是把「改 import」包装成「改 import」，还额外
  造出一个与 `rust_miniss::net` 平行的类型家族。
- **`TcpListener`/`UdpSocket` 的 poll 适配器**（监听器移入 armed accept future
  再取回；`Rc<AsyncUdpSocket>` + 每方向一个
  `RefCell<Option<Pin<Box<dyn Future>>>>`）：没有调用方需要
  `poll_accept(&self)`/`poll_recv_from`——没有 trait 绑定它，也没有只接受
  listener 的生态 API。把它们塞进生产类型只是为一个假设的消费者付 `RefCell`
  + 每操作一次装箱的代价（MUST NOT #10：必要性论证不成立的涌现概念不引入）。
- 门面 15 个 pin 里只钉「重导出同一性」的部分（`time::Sleep` ≡
  `timer::SleepFuture`、`tokio::sync::Notify` ≡ `sync::Notify` 等）：重导出
  不存在了，同一性承诺随之消失；剩余承诺改钉真实类型。

**证据：**

- Pin：`tests/tokio_io_native.rs`，13 个测试，全部 loopback + 每个等待都套
  `timer::timeout(BOUND=10s)`，无 `#[ignore]`，无无界等待。编译期 pin =
  `assert_not_impl_any!(AsyncTcpStream: Send, Sync)`、
  `assert_impl_all!(AsyncUdpSocket: Send, Sync)`、
  `AsyncTcpStream: tokio::io::{AsyncRead,AsyncWrite} + futures::io::{AsyncRead,
  AsyncWrite} + Unpin`（新增 tokio impl 不取代既有 futures impl）。
- **变异实验（承诺删掉必须失败而不是挂死，本轮实测）**：`poll_read` 去掉
  `buf.advance(filled)` → 0.07s 失败（`native_tcp_stream_roundtrip_without_compat`
  + `native_tcp_listener_accept_returns_a_connected_stream`）；`is_write_vectored`
  改 false → 0.07s 失败；`poll_shutdown` 退化成 `poll_flush`（不发 FIN）→ 10.1s
  被 peer 的 socket 读超时抓住失败。三次全部失败，**无一次挂死**。
- 编译期连带修复（必需且最小）：`tests/tokio_compat_tests.rs` 同时 import 了
  `futures::io::{AsyncReadExt as …, AsyncWriteExt as …}`（带别名且从未使用）与
  `tokio::io::{AsyncReadExt, AsyncWriteExt}`；`AsyncTcpStream` 同时实现两套
  trait 后这些方法调用变成 E0034 二义。修复 = 删除那行未使用的 futures ext
  import（1 行、零行为变化），已登记进任务卡 `allowed_files`。该二义是「同一
  类型实现两套 ext trait」的固有后果，已写进 `src/compat.rs` 与
  `docs/grpc-compatibility.md` 的移植提示。
- 验证：`just fast` / `just check` 见任务报告。

**推翻条件：**

- 若真实生态调用方要求 listener/datagram 的 poll 形状（有具体库与失败用例为
  证据），按「有真实调用方才补」加在 `src/net.rs`，而不是恢复门面 namespace。
- 若 `ReadBuf::initialize_unfilled` 的首次 memset 成为可测的热路径成本（大
  缓冲区），再评估给 `src/net.rs` 增加接受未初始化目标的读入口（那是 net.rs 的
  设计问题，不是 compat 层能解的）。
- 若 tonic 客户端必须走 `tonic::transport::Channel`（而非 `hyper::client`），
  则要先用显式证据处理其 `C::Response: rt::Read + rt::Write + Send` /
  `C::Future: Send` 约束（例如专门的 Send 适配 seam），**不得**为「像 tokio」
  谎报 `Send`。
- 若跨核任务投递重新立项（MUST NOT #11 被正式推翻），`tokio::task::spawn`
  形状才可能重新有意义。

**架构审计：** 本变更只增/删 trait impl，**没有新增状态**：impl 逐字段转发到
既有 shard-local `AsyncTcpStream` 机制（descriptor lease、borrowed read/write
适配器、shard waker）。无锁、无原子、无 runtime 创建、无热路径阻塞系统调用、
无无界队列、无全局队列、无跨核流量；`AsyncTcpStream` 仍是 `!Send`，这些 trait
无法被用来把流带到别的 shard。涌现概念登记：本变更**删除**概念（namespace、
newtype、poll 适配器、`Rc` 包装），未引入任何新类型/通道/哨兵常量。

## 2026-11-12 gRPC client 腿（批次 3 phase 3）：hyper h2 client + 自有 `GrpcService`，不碰 `tonic::transport`

**选择了什么：**

- 客户端路径固定为 `AsyncTcpStream` → `hyper::client::conn::http2::handshake`
  → `tonic::client::Grpc`，落在 `src/grpc.rs` 的 `MinissGrpcTransport`
  （实现 `tonic::client::GrpcService<tonic::body::BoxBody>`）。unary +
  server-streaming + client-streaming + bidi 四种形状全部端到端跑通，**全程
  没有 tokio runtime**（pin 在 worker shard 线程上直接断言
  `tokio::runtime::Handle::try_current()` 为空）。
- 新增**第二个** hyper executor 类型 `MinissLocalHyperExecutor`
  （`src/hyper_rt.rs`），只做 `spawn_local`。理由是被 rustc 一致性逼出来的：
  同一类型上不能同时有 `impl<F: Future + Send> Executor<F>` 与
  `impl<F: Future> Executor<F>`；hyper 的 h2 **client** 连接任务把 I/O 装在自己
  体内（server 的 per-stream 任务不持有 stream，所以服务端原来的
  `MinissHyperExecutor` 够用），配上 `!Send` 的 `AsyncTcpStream` 就是 `!Send`。
  读卖失败只记 `tracing::error!`，**没有** fallback 传输通道：`!Send` future
  没有第二个合法的家，不能假装有。
- `MinissGrpcTransport` 是 `Clone` 但**故意 `!Send`**（与 `AsyncTcpStream` 同一
  个 `PhantomData<Rc<()>>` 标记）：连接任务存在创建它的 shard 上，把句柄搬到
  别的核只会把每个请求变成一次「目标核永远跑不了」的跨核唤醒（MUST #3/#4）。
  在控制面调 `connect` 直接返回 `MinissGrpcClientError::NotOnWorkerShard`。
- connect 有界：`timer::timeout` 包住「TCP connect + h2 handshake」，超时返
  `ConnectTimeout`；不用 `block_on`/`spawn_blocking`，不阻塞 shard 线程。
- 请求 URI 由 transport 补全（tonic 无 origin 路径留相对 URI，hyper h2 要
  `:authority`），所以生成代码 `EchoClient::new(transport)` 不需要
  `with_origin`。
- 服务端补了三种流式方法（`Echo::{echo_expand, echo_collect, echo_chat}`，
  默认实现 + `EchoResponseStream`），内部用的就是 tonic 生成代码那套
  `ServerStreamingService`/`ClientStreamingService`/`StreamingService` trait
  形状。没有它们，客户端腿没有可调用的对象（本仓不做 `protoc` codegen）。

**拒绝了什么：**

- `tonic::transport::Endpoint` / `Channel` / `connect_with_connector`：其
  `C::Response: rt::Read + rt::Write + **Send**`、`C::Future: Send` 与 shard-local
  `!Send` stream 结构性冲突；`Channel` 还自带 Send+Sync 句柄、后台连接任务、
  重试/均衡策略。**不为「像 tokio」谎报 `Send`**（沿用 2026-11-11 条目的同一
  裁定）。
- 一个 `Grpc` 包装类型（`MinissGrpcClient`）：tonic 自己的
  `tonic::client::Grpc` 与生成客户端已经接受任何 `GrpcService`，包装只会复制
  它的 API 并让 MUST #10 的语义映射表翻倍。公开面收敛为
  `connect` / `connect_with_timeout` / `origin` + 一个 trait impl。
- 为 connect 上界开一个公开测试 seam：上界通过公开的
  `connect_with_timeout` + 会话看门狗钉住，不往生产 API 里塞测试钩子。
- 把 `MinissHyperExecutor` 的 `Executor` impl 放宽成 `!Send`：那会让「不在
  worker shard 上」的既有路径（`block_on` 主线程 / 外部运行时）失去
  `spawn_detached` 这条唯一合法出口，是行为回退。
- 用 `tokio-rustls` 做 gRPC-over-TLS：需要 tokio reactor（timer + I/O driver），
  且握手 future 是 `Send` 约束。明确列为 out of scope，不声称支持。

**证据：**

- Pin：`tests/tonic_grpc_client.rs`，12 个测试，全部 loopback + 有界等待
  （会话内 `timer::timeout(BOUND=20s)`，测试线程 `recv_timeout(BOUND)`），
  无 `#[ignore]`：unary、三种流式、8 路并发共享一条连接、双核、客户端与服务端
  分属两个 runtime、控制面拒接、连接拒绝错误映射、连接超时、
  UNIMPLEMENTED → `Code::Unimplemented`、`!Send`/`Clone`/`GrpcService`
  编译期断言。整套 0.5s 跑完。
- **变异实验（承诺删掉必须失败而不是挂死，本轮实测 5 个）**：去掉连接任务的
  `spawn_local` → 0.03s 失败（`poll_ready: channel closed`）；去掉 connect 的
  `timer::timeout` → 20s 在会话上界失败（不是挂死）；去掉 URI 补全 → 0.03s
  失败（h2 protocol error）；去掉服务端 `/EchoExpand` 分支 → 0.03s 失败；
  去掉 `NotOnWorkerShard` 前置检查 → 0.02s 失败。五次全部失败，无一次挂死。
- 语义映射表（MUST #10）：`MinissGrpcTransport`（`src/grpc.rs`）与
  `MinissLocalHyperExecutor`（`src/hyper_rt.rs`）的文档注释；
  `docs/grpc-compatibility.md` 的「The client leg」节有汇总表与 out-of-scope
  清单（`Endpoint`/`Channel`、`tokio-rustls`、DNS、重试/对冲、负载均衡）。
- 验证：`just fast` / `just check` 见任务报告。

**推翻条件：**

- 若真实调用方必须走 `tonic::transport::Channel`（有具体库与失败用例为证据），
  先为 `Send` 约束做显式设计（例如专门的 Send 适配 seam 或把连接任务搬到
  独立线程），**不得**用 `unsafe impl Send` 或谎报 `Send` 绕过。
- 若 hyper 未来把 client 连接任务的 I/O 从任务体内移出（像 server 那样），
  `MinissLocalHyperExecutor` 就失去存在理由，应合并回 `MinissHyperExecutor`。
- 若客户端需要跨核共享（一个 transport 服务多个 shard），那要先推翻 MUST #3
  的 shard 亲和前提，而不是给 transport 加锁。
- 若 `Box::pin` 的每请求一次装箱成为可测成本，再评估给
  `GrpcService::Future` 找可命名的具体类型（hyper 的 `send_request` 返回
  opaque `impl Future`，当前无法命名）。

**架构审计：** 无共享可变状态、无锁、无原子计数器、无 runtime 创建、无热路径
阻塞系统调用、无无界队列、无全局队列、无跨核流量。连接任务与所有 hyper 子任务
都走 `spawn_local`（shard 私有）；`MinissGrpcTransport` 是 `!Send`，无法被搬到
别的核；connect 上界用既有 timer wheel，不新建 runtime。涌现概念登记（MUST NOT
#10，逐条必要性见 `tasks/tokio-compat-surface.yaml` 的 phase 3 段）：
`MinissLocalHyperExecutor`、`MinissGrpcTransport`、`MinissGrpcClientError`、
`DEFAULT_GRPC_CLIENT_CONNECT_TIMEOUT`、`EchoResponseStream`、
`Echo::{echo_expand, echo_collect, echo_chat}` 与三条流式 RPC 路径。

## 2026-11-12 findings #66 的 drop 路径 flake：修的是测试排序（服务端 accept 回执），不是超时也不是驱动

**选择了什么：** `tests/quic_shutdown_props.rs::guard_drop_reports_drain_outcome`
在 `drop(guard)` 之前插入**服务端 accept 回执**——acceptor 把 shard-local 计数快照
`AcceptorCounters{accepted, active}` 发回 owner 线程，测试等回执并断言
`(accepted, active) == (1, 1)` 之后才关掉 endpoint；acceptor 里那条
`assert!(accepted.is_some(), "connection not accepted")` 删除（shard 任务 panic 被
`catch_unwind` 吞掉，只留一条日志，是 #66 被误读成"两个现象"的原因）。同时按
MUST NOT #9 留驻确定性单跑探针
`drop_with_accept_in_flight_publishes_timed_out`：客户端跑在自建单核 runtime、只
`connect` 不 await，服务端 accept 点手工驱动到"连接已 tracked、`Connecting` 未
poll"，再用既有 `common/probe.rs::busy_spin_poll` 把客户端 shard 冻在一个 poll 里，
使服务端握手确定性地无法完成，然后 drop guard，断言 drop 路径在界内发布
`TimedOut`（真话），既非静默 `Drained` 也非挂死。

**拒绝了什么：** (a) 抬 `DRAIN_TIMEOUT`/等待上界——失败不是"界太短"而是"关闭状态
错了"；(b) 跳过或 `#[ignore]` 该腿；(c) "多跑几次绿就算过"；(d) 把回执写成
`Option::is_some` 式"任务返回了"——那不能证明连接被 accept 点**跟踪**，故用
`AcceptorCounters`；(e) 让 acceptor 在 shard 里 `assert!`（panic 不可见，会把可诊断
失败变成沉默）；(f) 改 `src/quic*` 生产代码——失败形态（accept 飞行期 close ⇒
3×PTO 排空 ⇒ `TimedOut`）本身就是 guard 的正确语义，不是缺陷。

**证据：** 6 个 CPU hog 下 `--exact guard_drop_reports_drain_outcome`：修复前
**9/20 失败**，失败文本与原记录逐字一致（`connection not accepted` +
`left: TimedOut`）；回执有无的 6 次对照：有 ⇒ 6/6 `Drained` 90–125ms，无 ⇒ 3/6
accept 输掉竞争且排空 3.073–3.081s（3×PTO，> 2s 界）。修复后整文件在同样负载下
`--test-threads=1` **12/12 绿**（默认 test-threads 再 6/6），drop 腿累计 27/27 绿。
探针单跑 8/8 + 6/6 均 `TimedOut`（2.01–2.03s，无负载依赖）。`cargo test --test
quic_shutdown_props -- --test-threads=1` 4/4、默认 4/4、`just fast` rc=0、
`just arch-audit` rc=0（needs-justification 项全为既有条目）。完整机制、两个被推翻的
错误前提与推翻条件见 `docs/review/runtime-safety-findings.md` #66 修复记录。

**架构审计：** 测试层改动，`src/` 未动。无共享可变状态、无锁、无原子计数器、
无生产路径 runtime 创建（测试里额外建一个单核 runtime 供客户端冻结属测试装配）、
无热路径阻塞调用、无无界/全局队列、无跨核任务投递；回执走 `futures::oneshot`，
冻结走既有 `busy_spin_poll`。涌现概念登记（MUST NOT #10）：本轮**没有新类型/新通道/
新哨兵常量**；唯一新增的机制是"用 `AcceptorCounters` 作 accept 回执"（复用既有类型）
与"用 `busy_spin_poll` 冻结客户端 shard"（复用既有原语，只扩了它的消费方注释）。

**推翻条件：** 若 quinn 让"未 accept 完成的连接"在 close 后 < 2s 排空，探针会发布
`Drained` 并故意失败——届时重新裁定 drop 路径的 `Drained` 承诺，而不是放宽断言；
若真实服务端会在 accept 飞行期 drop guard，则那次的 `TimedOut` 应作为语义正确性
记录保留，不得再当 flake 修掉；若 `AcceptorCounters` 不再能表达"accepted 且 tracked"，
回执需换成等价的 shard-local 事实，不得退化为"任务返回了"。

## 2026-11-12 readiness arm 的 RAII/typestate 试点：遗弃成为不可表示（D24 / findings #43 结构灭绝）

forensics 第 10 项（`docs/review/defect-forensics-2026-10.md` §5）第一次落地，范围
按业主裁定收在 pilot：**只做 readiness arm**（它们不携带 payload，
`b0a31f2` 自己指出的划分），completion 作用域的 `DescriptorLease` 对 payload op
保持原样。

**选择的推翻条件已触发。** 本行不是"再想一次"，而是执行 2026-10-17 那行写下的
推翻条款——原文："Overturn if a real workload abandons never-completing
registrations repeatedly within one runtime's life and the leases accumulate;
then take alternative (a) or (b) with that workload's measurement"。findings #43
的残余正是该形态：armed read poll 打在一个永不 ready 的 socket 上、被已完成的
future 遗弃，lease 一直持有到 runtime 自己被 drop。既然条件已触发，就不再用"把
驱动退出路径加宽"这类缓解继续顶。

**选择了什么：**

1. **唯一 arming 入口，返回线性 guard。**
   `rust_miniss::io::arm_readiness(&CpuIoState, fd, events) -> Result<ReadinessArm,
   IoError>`（`src/io/readiness.rs`）。guard 非 `Clone`（`static_assertions` pin），
   实现 `Future<Output = Result<u32, IoError>>`（返回 `POLLIN`/`POLLOUT` 位）；
   取到 completion 即置 `released`，之后再 `Drop` 是空操作。guard 就是注册本身：
   "armed 注册没有所有者"这一状态没有可写的代码形状。
2. **Drop = cancel-and-record，落点是既有的唯一终态回收点。**
   `CpuIoState::cancel_and_discard`（→ mio `recycle_slot` / io_uring
   `release_descriptor_lease` + `try_remove`）。**guard 不新增任何计数器**：一次
   arm 恰好一次 `lease_acquired` + `op_acquired`，退休恰好一次对应 release。这是
   ResourceLedger 收支方程继续精确成立的原因（双计/漏计都只会是 guard 的实现
   bug，不是放宽 oracle 的理由）。
3. **跨线程 Drop 走既有有界 owner 路由（MUST #9），并给遗留半成品接上线。**
   arm 时捕获 arming 线程身份 + `CoreHandle`（仅 multicore worker 上存在）；异线程
   Drop 投递既有 `CoreMessage::CancelIoToken` 到 owner 的有界 inbox，owner 下一轮
   消息处理跑同一条终态回收路径。这正是 2026-11-07 遗留清单里
   "`CoreMessage::CancelIoToken`（消费端无发送点的半成品——由统一机制替代或接线）"
   的接线：**没有新增通道、没有新增消息变体、没有新增 coordinator**（MUST NOT #11）。
   无路由可用时（arm 建在非 multicore worker 上，例如 `block_on` 式兼容壳）→ 线程
   本地计数 `unrouted_readiness_arm_releases()` + `tracing::error!`，并且 arm 仍留在
   后端表里，由 quiescence 半边（`is_balanced_and_empty()`）报告。MUST #9 要的是
   "不许静默"，这条路径可观测且不静默。
4. **一个实现，不是两个后端各自实现。** `arm_readiness` 是自由函数、只接
   `&CpuIoState`，两个后端都经同一个 `submit(Op::PollAdd)` 与同一个
   `cancel_and_discard`；**没有**每后端 guard 代码可漂移（兄弟路径漂移正是本类缺陷
   的成因）。两后端的差别只在"何时落表"：mio 在 `cancel()` 内同步退订，io_uring 在
   取消 CQE 上释放。这一差异由 guard 契约表达为"退休已请求"，而不是"表已空"。
5. **multishot readiness 不暴露。** 重臂注册没有单一终态，无法被一个线性 guard
   拥有；暴露它会把"单次拥有"的承诺变成谎言。

**拒绝了什么：**

- 2026-10-17 已否的三条旧方案维持否决，理由不变：per-arm `dup(2)`（每次 arm 多一次
  syscall）、提交作用域 lease（改所有 op 的生命周期规则）、Drop 内同步
  cancel-and-reap（drop 里做 kernel entry + CQ 回收）。guard 是第四个方向：删掉
  "遗弃"这个形状，而不是给遗弃加一条更贵的补救。
- **每 arm 预留 retirement 配额**（QUIC 的 `reserve_io_retirement` 形状）：那是每
  arm 一次原子 CAS，落在跨核共享的 cache line 上，违反 MUST #3/#6。改用 owner 的
  普通有界 inbox，只在异线程 Drop 这条非热路径上花一次 `try_send`。
- **把 `arm_readiness` 做成 `IoProvider` 的可覆写默认方法**：那会留下"某个后端
  覆盖成别的形状"的漂移面。自由函数 + `&CpuIoState` 让后端没有可覆写点。
- 新通道 / 新 coordinator / 统一 OwnerMailbox 提前落地（MUST NOT #11）；
  `IoRetirementMailbox` 原样保留，其去留仍按 2026-11-07 条目由统一机制落地时的账本
  数据决定，本行不掺和。
- 共享清理上下文（`Arc<Mutex<_>>` 式）、全局资源表；为了让 pin 变绿而放宽或跳过
  ledger 断言。

**证据：**

- pin（单跑确定性失败，非挂死，全部 bounded）：
  `tests/readiness_guard_abandon.rs`（4 个）——
  `dropping_an_armed_guard_without_awaiting_retires_the_registration`、
  `awaiting_a_ready_arm_releases_exactly_once`、
  `rejected_arm_leaves_no_registration`、
  `same_thread_release_reports_the_owner_thread_route`；
  `tests/readiness_guard_cross_thread.rs`（2 个）——
  `foreign_thread_drop_reaches_the_owner_shard`（`QuiescenceGuard` 全量 oracle：
  归零 termination snapshot + fd 计数）、
  `unroutable_drop_is_recorded_and_never_silent`。另有 `src/io/readiness.rs` 内的
  纯 CPU pin：`ReadinessArm: Send` 且非 `Clone`（线性性编译期钉住）。
- **变异实验（落地前做过并逐个复原）：**
  (a) `Drop` 改成空操作 ⇒ `dropping_an_armed_guard...` 立即失败：
  `guard drop (...): lease reclaims ... left: 0 right: 1`——漏计被确定性抓住；
  (b) mio `recycle_slot` 里多加一次 `lease_released()` ⇒ 三个用例以
  `descriptor lease ledger imbalance at mio drain tail: acquired=1 released=2
  in_flight=0` 失败——经 guard 的释放路径双计被方程抓住；
  (c) 删掉 `CoreMessage::CancelIoToken` 投递 ⇒
  `foreign_thread_drop_reaches_the_owner_shard` 以 shard 侧有界等待超时失败
  （`descriptor_leases_held: 1, pending_ops_live: 1`），7s 内给出结论而不是挂死；
  (d) **存活**的变异（如实记录）：去掉 `is_released` 闩锁让 `Drop` 总是取消，全部
  pin 仍绿——因为后端终态回收点本身按 token 身份幂等，`cancel_and_discard` 对已回收
  的 token 不产生任何计数。故"双计"这一方向的证据不来自该变异，而来自 (b) 的后端
  双计变异；闩锁保留为目的本身（io_uring 侧避免给永不完结的 token 留 `discarded`
  cpu 槽标记），且上面的 delta 断言会在真双计时报 `released == 2`。
- **双后端腿都跑过**（pilot 的核心主张：两个后端同一 guard 语义）：
  macOS/kqueue：两文件 `--test-threads=1` 连跑 8 轮全绿；Linux/io_uring（OrbStack
  内核 7.2.12，容器需 `--security-opt seccomp=unconfined` 才能 `io_uring_setup`）：
  编译 + 连跑 **10 轮全绿**。**Linux 腿第一跑就抓到一个真问题**：`drop` 之后
  "立刻"断言 ledger delta 是 kqueue/mio 语义（`cancel` 内同步退订）而不是 io_uring
  语义（取消 CQE 才释放），与本文档自己的"退休已请求"契约冲突。修法不是放宽断言，
  而是把观察改成有界等待 + 由 shard 侧 delta 承担 exactly-once（`wait_for_arm_release`）；
  同一处还发现 Linux worker 每次 park 前 arm 的 wakeup poll 与测试共用同一账本，
  会污染采样窗口，故跨线程 pin 用自唤醒兄弟任务把 shard 挡在 `park` 之外
  （`keep_shard_awake`，wall clock + `stop` 双重上界），把"多跑几次求一个干净采样"
  换成"确定性窗口"。两条变异在 Linux/io_uring 腿复验：(a) `Drop` 空操作 ⇒
  5.05s 有界失败并打印 `descriptor_leases_held: 1, pending_ops_live: 1`；
  (c) 删 `CancelIoToken` 投递 ⇒ 7.03s 有界失败（路由断言之外的同一失败面）。
- `just fast` rc=0（lib 225 通过，含新增 2 个单元 pin）；`just check` rc=0（75 个
  测试二进制全绿，含两个新 pin 文件；clippy `--all-targets -D warnings` 干净、
  `check-backends`、`docs-audit` 通过）；`just arch-audit` 无 hard fail，
  `just unsafe-audit` CLEAN。
- 文档：`docs/METRICS.md` 增「Readiness arms contribute no counters」（口径、
  为什么不双计、`unrouted_*` 是 drop 路径诊断而非 metrics）；
  `docs/review/runtime-safety-findings.md` #43 增「Residual closed structurally」
  处置段（含未迁移的两个生产调用点，见下）。

**架构审计：** 无 `Arc<Mutex/_RwLock/_Mutex>`、无 `DashMap`、无全局可变状态、无
runtime 创建、无 `block_on`/`spawn_blocking`、无无界通道、无全局队列、无跨核任务
投递。arm 时两次线程本地读（当前线程 id、`CoreHandle` 克隆）与一次 `submit`；
owner Drop 是既有 shard-local 状态机；异线程 Drop 是一次既有有界 inbox 的
`try_send` + 唤醒。新增的 `unrouted_readiness_arm_releases()` 是线程本地
`Cell<u64>`（与隔离区计数同一纪律，MUST #3/#6），只由 drop 路径写、从不由数据面读。

**涌现概念登记（MUST NOT #10）：** 计划内且已登记在任务卡的两件：
`ReadinessArm`（guard 类型）与它的 drop 路由（`ReleaseRoute` +
`ArmOwner`）。其余全部复用既有抽象：`CoreMessage::CancelIoToken`（接线，非新建）、
`CpuIoState::cancel_and_discard`（既有唯一回收点）、`CoreHandle::post`（既有有界
inbox）、`ResourceLedger`（零改动）。唯一需要显式登记的小件是
`unrouted_readiness_arm_releases()` 这枚线程本地计数器——它是 MUST #9"路由失败必须
可观测"要求的最小可测实现，写在任务卡的 emergent-concept 声明里，替代方案（全局
原子/counter 进 metrics slot）违反 MUST #3/#6 而被否。

**未完成项（记录，不掩盖）：** pilot 只交付了 seam + pins。两个既有生产调用点
（`src/multicore.rs::arm_wakeup_poll`、`src/quic.rs` 的 POLLIN/POLLOUT arm）仍在用
未受 guard 保护的 `submit(Op::PollAdd)` + 手工退休，因为它们不在本卡
`allowed_files` 内。迁移它们是把 D24 类从"seam 内不可表示"推到"全仓不可表示"的
下一步，需另开卡（改动面：`src/multicore.rs`、`src/quic.rs`）。

**推翻条件：**

- 若真实负载出现"arm 建在没有 `CoreHandle` 的线程上、又在异线程 drop"的合法场景
  （目前只有兼容壳），说明需要在 arm 时预留 owner 路由（付出 QUIC 式配额原子），
  届时以该负载的测量重开，而不是把 `unrouted_*` 当噪音调低。
- 若统一 OwnerMailbox 落地，`CancelIoToken` 与 `retire_io_token` 合并成单通道，本
  guard 的异线程分支改投新 inbox，但"一次 arm 一次 release、无自己的计数器"两条
  不变量保持不变。
- 若 io_uring 侧出现"取消 CQE 永不到达"的真实形态（内核 bug 或被丢弃的
  AsyncCancel），guard 的"退休已请求"契约会在 quiescence 半边暴露为 `held > 0`；
  那时的正解是把它升级成 quarantine + 显式确认，而不是弱化 `is_balanced_and_empty()`。
- 若 multishot readiness 出现真实调用方，必须先有"一件臂 = 一个终态"的语义
  （例如 multi-CQE 复合 guard），否则维持不暴露。

## 2026-11-12 readiness guard 迁移：QUIC poller 接入，wakeup poll 与 QUIC recv 记录为非适配

**选择了什么：**

1. **`src/quic.rs::MinissUdpPoller` 的 POLLOUT arm 迁移到 guard。** 它是唯一同时满足
   guard 两个前提的生产调用点：`poll_writable(self: Pin<&mut Self>)` 与
   `Drop(&mut self)` 都持有 `&mut self`，所以线性 guard 可以放在普通字段里，不需要
   锁；它是一次性 arm（完成即消费，下一次 `WouldBlock` 再 arm 新的），正好是
   `ReadinessArm` 的 `Future` 形状。迁移后 poller 的 `Drop` impl 整体删除：guard 的
   `Drop` 在 owner 线程就地 `cancel_and_discard`，在异线程把 token 交给 owner 的
   有界 retirement lane；guard 的 `Future` 取代手写的 take-completion /
   store-waker 对。
2. **guard 增加 opt-in 的 reserved 路由**（`RetirementReservation` +
   `arm_readiness_reserved`）。QUIC poller 的 admission control 在 submit 前预留一个
   retirement 槽位，异线程 drop 因此不可能被普通 inbox 压力丢掉。迁移必须保留这条
   语义，所以 guard 接受调用方已经持有的 reservation：owner 线程完成/就地退休时
   就地释放，异线程 drop 时把 token 交给 reserved lane、由 owner 在终态回收后释放。
   **默认路由不变**：`arm_readiness` 仍然只投普通有界 inbox，pilot 对"每 arm 预留
   retirement 配额"的否决继续有效——本行没有把配额变成 guard 的默认代价，只是让
   已经付了这笔代价的调用点把 token 所有权交给 guard。reservation 不是 ledger
   计数器，不进入 `ResourceBalanceSnapshot`。
3. **`src/multicore.rs::arm_wakeup_poll` 记录为非适配，不迁移。** 它的完成由事件循环
   的 drain 消费（`process_io_completions` 识别 token 后自己
   `recycle_unprepared_slot`），不是由 future 消费；它从不准备 cpu 侧 slot，没有
   waker/pending task 可存。更关键的是 findings #40 的修复要求 token 在 bounded
   reap 期间**保持安装**，让 drain 在同一轮识别并退休它；guard 的 `Drop` 会经
   `cancel_and_discard` 提前退休，正好是 #40 移走的记账时刻。D24 的遗弃类是
   "future owner 走了、注册还 armed"，而这个 poll 的 owner 就是 shard 事件循环，
   也就是退休它的 drain，没有第二个 owner 可以遗弃它。代码内注释与
   `retire_wakeup_poll`/`process_io_completions` 两端的既有注释共同固定这条理由。
4. **`src/quic.rs::MinissUdpSocket` 的 POLLIN recv arm 记录为非适配，不迁移。**
   quinn 的 `AsyncUdpSocket::poll_recv` 是 `&self`，socket 必须 `Send + Sync`；线性
   guard 没有无锁的存放位置：`Mutex`/`RwLock` 会把锁放进数据面热路径（MUST NOT #1），
   `RefCell`/`Cell` 会让 socket 失去 `Sync` 并破坏 trait。该 arm 继续用
   `AtomicU64` token + 两处手工配对（`poll_recv` 取完成、`Drop` 退休），退休走既有
   reserved lane。字段注释记录了这个论证。

**拒绝了什么：**

- 把 wakeup poll 强行塞进 guard（会改 findings #40 的记账时刻，并给一个从不准备
  cpu slot 的注册制造 `discarded` 标记）。
- 把 QUIC recv arm 塞进 guard（需要锁或 `unsafe impl Sync`，两者都是红线）。
- 迁移 QUIC poller 时丢掉 reservation（异线程 drop 会退化成可失败的普通 inbox
  `try_send`，与"preserve semantics exactly"冲突）。
- 把 reservation 变成 `arm_readiness` 的默认路由（pilot 已否决的每 arm 原子 CAS
  代价；默认仍是普通 inbox）。
- 为迁移而放宽 ledger 断言、跳过 pin、或把 `unrouted_*` 当噪音。

**证据：**

- 新增 pin：`tests/readiness_guard_cross_thread.rs::reserved_arm_foreign_drop_uses_the_retirement_lane`
  —— 在 owner shard 上 `RetirementReservation::reserve`（断言 lane 计数 `(0,1)`）→
  `arm_readiness_reserved` → 把 arm 送到异线程 `disarm()`；断言路由是
  `OwnerShardMessage`、`unrouted == 0`、ledger 恰好一次 lease/op release、owner
  处理后 lane 计数回到 `(0,0)`，最后 `QuiescenceGuard::finish_quiescent` 全量归零。
- 既有 pin 全绿：`tests/readiness_guard_abandon.rs` 4/4、
  `tests/readiness_guard_cross_thread.rs` 3/3（含新 pin），macOS/kqueue
  `--test-threads=1`。
- `ReadinessArm` 的编译期断言从 `Send` 扩到 `Send + Sync`：QUIC poller 是
  `Send + Sync` 的 `UdpPoller`，guard 放在普通字段里且无内部可变性，这是它能无锁
  存放的前提。
- ledger：guard 仍然零自有计数；reserved 路由只改变 token 交给谁，终态回收仍是
  后端唯一释放点，所以 `released == acquired − in_flight` 不变。QUIC poller 的
  reservation 计数（`CoreHandle::io_retirement_counts`）由新 pin 直接断言。
- 验证：`just fast` rc=0（lib 225 通过 + 6 个 runtime_safety_models）；
  `just check` rc=0（fmt/clippy `--all-targets -D warnings`/check/check-backends/
  test-regular/docs-audit 全绿，含新 pin）。宿主是 macOS/kqueue，所以
  `check-backends` 只编译 kqueue 腿；非 macOS 的 QUIC poller 分支用临时 cfg 交换
  在宿主上单独 `cargo check --lib` 通过（rc=0），Linux/io_uring 的运行时腿未在本机
  执行——这是宿主限制，不是跳过。

**推翻条件：**

- 若统一 OwnerMailbox 落地，`CancelIoToken` 与 `retire_io_token` 合并成单通道，
  `RetirementReservation` 可以退化成该通道的预留句柄，但"默认路由不付配额原子、
  只有已预留的调用点走 reserved 路由"这条区分必须保留。
- 若 quinn 的 `AsyncUdpSocket` 改成 `&mut self`（或提供可持有线性 guard 的 poller
  形状），QUIC recv arm 应迁移到 guard，并删除 `recv_token` 的原子配对。
- 若 findings #40 的 drain 识别被重构掉（例如 wakeup poll 不再需要保持安装），
  wakeup poll 可以重新评估 guard 形状；在那之前不迁移。

## 2026-11-12 findings #67 的 metrics fold flake：修的是"精确值读在哪个发布之后"，不是超时也不是计数器

**选择了什么：** `tests/metrics_aggregation.rs` 里"按精确 per-shard 值断言"的读点
全部搬到**能证明包含这批流量的发布**之后——即 `shutdown_with_timeout` + `join`
之后的**退出发布**（worker 在 `core.run()` 返回后无条件 `publish_metrics()`，不经
rate limit；`CoreExitGuard` 在闭包返回时才 Release 置 `core_exited`，`join` 又是线程
句柄 join，所以这是一条硬 happens-before）。ack 之后的那次活体 scrape 降级为
"任意一轮都成立"的断言：`cores`/`core_id`/`consecutive_failures`、38 个 descriptor
的"合并值 = 同一次视图的 shard 折叠"，以及"这一轮永不超过流量"
（`spawned <= TASKS`）与"live 轮是 final 的前缀"。同一读法的
`concurrent_scrapes_during_worker_activity_stay_consistent` 收敛断言一并搬到 join
之后（quiesce ≠ published）。按 MUST NOT #9 留驻确定性单跑探针
`findings67_mid_turn_receipt_does_not_imply_publication`：1 shard、1 任务，
任务在自己的 poll 里发回执后用 `tests/common/probe.rs::busy_spin_poll` **按 10 ms
切片对 gate 反复冻结**（gate 驱动而非固定时长，否则断言重新依赖读端耗时即又负载
敏感），测试在"回执到手但该轮未结束"时读 slot 断言 `spawned{shard="0"} == 0`，
release+join 后断言精确为 1——把"发布迟到"与"增量丢失"在一次单跑里分开。

**拒绝了什么：** (a) 抬 `metrics_refresh` 的 timeout / 加 sleep / 轮询等发布追上
——`metrics_refresh` 早已忽略 timeout，等待只会把确定性换成猜测；(b) 跳过、`#[ignore]`
或用 `--test-threads=1` 掩盖；(c) "多跑几次绿就算过"；(d) 在测试里等到"值等于期望"
——那是把断言当条件，永远绿或永远等；(e) 给 fold 测试加 #63 式两阶段探针来保住
**活体精确值**——探针自身会多加 1 个 spawn 且它那一轮的发布是否落地不可判定
（歧义与原来同级，只是窗口更小），不如用语义上本来就确定的"退出发布"；(f) 改
`src/`（`CoreMetricsSlot` 暴露发布代际、或 `metrics_refresh` 等一代发布）——本卡的
失败不是承诺缺失，而是测试对"turn 边界发布"的误读，优先在测试层消除；代际读是
可选增强，另开卡；(g) 新造第二套"冻结 shard"原语——改用既有 `busy_spin_poll`。

**证据：** 机制为**发布是 turn 边界事件**：`drain_inbox` 的 `StartTask` 分支在 poll
之前就 `tasks_spawned += 1`，同一轮 `tick_tasks` 里 poll 到任务、ack 就在此刻发出，
而计数器进 slot 只在该轮结束的 `publish_metrics_if_due`。诊断实验（4 个计数任务后
追加"入轮自报 + 持轮"任务，FIFO inbox + FIFO ready 队列 ⇒ 同轮排在它们之后）单跑
1/1、4 个 hog 下 15/15 逐字复现原签名：
`MID-TURN (all 9 acks in hand): spawned0=Some(5) spawned1=Some(0)` →
`FINAL: spawned0=Some(5) spawned1=Some(5) completed=Some(10)`，即 :152 通过、
:153 `left: 0, right: 4`。用**未修复的读法**重复 150 轮（每轮新建 2-shard runtime、
9 个 tiny task）：空闲机 shard 0 失手 1、shard 1 失手 2~5；6 个 hog 下 1~3 / 1~3，
失手值全部是 `0`（偶见 `1`）——约 0.7%–3%/shard/轮，与"全量偶发两次、单独 12/12 绿"
吻合（0.98^12≈0.79），且排除 (c)"丢增量"（丢增量会是确定性偏差且不自愈）。
变异自检：(i) 中途断言改成"读到新值"⇒ 0.02 s `FAILED`（`left: Some(0)`）；
(ii) 删冻结循环 ⇒ 6 个 hog 下 9/10 `FAILED`（冻结正是确定性来源）；
(iii) 断言 panic 不再把 shard 留 10 s 自旋（读→release→断言顺序）。验证：
`cargo test --test metrics_aggregation` 默认与 `--test-threads=1` 各 10 次全绿，
6 个 hog 下默认 10/10、serial 10/10（合计 40/40 次整套运行 0 失败），8 个 hog
（8 核 1:1 超订）serial 8/8，pin 单独 hog 下 20/20。

**架构审计：** 纯测试层改动，`src/` 一行未动。无共享可变状态、无锁、无"每请求"原子
计数器（测试 release gate 为 `Arc<AtomicBool>`，既有同形用法）、无生产路径 runtime
创建、无热路径阻塞调用、无无界/全局队列、无跨核任务投递。冻结复用
`tests/common/probe.rs::busy_spin_poll`。涌现概念登记（MUST NOT #10）：**无新增
生产类型/通道/哨兵常量**；测试层新增 `assert_merged_total_is_the_shard_fold`（把原本
内联的折叠断言提成 helper 供三处共用）与"gate 驱动的切片冻结"这一既有原语的用法。
已知缺口：`tests/common/probe.rs` 的模块文档仍只列三个消费方二进制（本文件是第四个），
该文件不在本卡 `allowed_files`，留给拥有 `tests/common/**` 的卡片补一行。

**推翻条件：** 若发布改成逐计数 mid-turn 写，pin 的 `Some(0)` 会**故意**失败——那要
先把原子写带回请求路径的代价（MUST #6）重新裁定，不得放宽断言；若 worker 退出路径
不再无条件发布，`final_publication_fires_regardless_of_the_publication_interval` 会先
失败，正确响应是恢复无条件发布，而不是把精确断言挪回活体读；若有人把精确断言又挪回
ack 之后，这条 pin **不会**失败（竞态 fix 无法被"删掉就红"钉住），约束靠 findings
#67 修复记录与模块文档的规则条目，更强形态需 `CoreMetricsSlot` 暴露发布代际（`src/`
语义变更，另开卡）；若 ready 队列改成跨轮延迟调度，"drain 与 poll 同轮"前提失效，
pin 需按新机制重写。

## 2026-11-12 教学示例：从 Tokio 官方示例移植到 thread-per-core 形态（含许可证裁定）

**选择了什么：**

- 四个可独立运行、自行退出的教学示例（`allowed_files` 见
  `tasks/tokio-ported-examples.yaml`）：
  - `examples/tokio_echo.rs` — 移植 `tokio-rs/tokio` 的 `examples/echo.rs`
    （TCP 回声）。保留 Tokio 的「read → write_all 循环」；替换的是拓扑：
    `MultiCoreRuntime::new` 启动时创建一次，每个 shard 在 `start_on` 工厂里
    自己 `bind_reuse_port` 一条监听（内核 `SO_REUSEPORT` 分发，MUST #7），
    连接用 `spawn_local` 就地服务（`AsyncTcpStream` 是 `!Send`）。
  - `examples/tokio_chat.rs` — 移植 `examples/chat.rs`。Tokio 的
    `broadcast::channel(10)` 换成**每对端一条有界 `sync::mpsc`**（容量 16）+
    `Rc<RefCell<Vec<mpsc::Sender<String>>>>` 注册表；`socket.split()` 不保留，
    两个方向由同一任务的 `tokio::select!` 驱动；`tokio::spawn` 换 `spawn_local`。
    单 shard，跨 shard 聊天明确列为 out of scope。
  - `examples/grpc_echo_tutorial.rs` — **不是移植**（Tokio 仓无 gRPC 示例），
    复用 `MinissGrpcServer` + `MinissGrpcTransport` + 本仓 `echo.Echo` 服务，
    服务端与 Tonic 客户端同进程、全程无 Tokio runtime。
  - `examples/hello_world.rs` — 扩写为入门总览：runtime 只创建一次、
    `block_on` 是控制面工具、`start_on` 构造配方、`Rc<RefCell<u64>>` 计数器被
    4 个 `spawn_local` 任务共享（用有界 `sync::mpsc` 计数完成，不 sleep）。
- `docs/TUTORIAL.md`：入口文档 = 心智模型 + 每个示例的 **tokio-vs-miniss 差异表**
  （哪一行变了、为什么）+ 「write an HTTP service」（hyper_rt）+
  「write a gRPC service」+「shared state without locks」（`src/sync.rs` 三步
  选择顺序）+「what you cannot do」+ NOTICE 式许可证段。
- 每个示例都**有界自退出**：请求数/空闲窗口取自环境变量（默认值很小），
  收尾一律 `shutdown_with_timeout` + `join_with_timeout`（hello_world 亦然），
  CI 不会留下 worker/server 进程。
- **许可证裁定（本卡要求先验证仓库 LICENSE）：**
  1. 仓库**没有**顶层 `LICENSE`/`NOTICE` 文件（`find` 全树确认）；唯一的许可
     声明是 `Cargo.toml` 的 `license = "MIT OR Apache-2.0"`。
  2. 上游 Tokio 的真实许可证是 **MIT**（`Copyright (c) Tokio Contributors`），
     不是本卡写的 Apache-2.0。证据取自主信源而非记忆：本机 vendored
     crates.io 包 `tokio-1.47.1`（正是本仓 `Cargo.lock` 锁定的版本）的
     `LICENSE` 全文为 MIT，且其 `Cargo.toml` 为 `license = "MIT"`。
  3. 结论：MIT → 「MIT OR Apache-2.0」**兼容**（以 MIT 分支分发即可满足上游
     署名要求，且 MIT 与 Apache-2.0 选项不冲突，双许可声明仍然真实）。因此
     每个移植文件头按事实写 **MIT + Copyright (c) Tokio Contributors + 原始
     URL**，并注明哪些部分是派生、哪些是 miniss 专有；`docs/TUTORIAL.md`
     「License and attribution」节给出完整 NOTICE 与「本卡记的是 Apache-2.0、
     实际是 MIT」的更正记录。**不写假许可证。**

**拒绝了什么：**

- 逐字复制 Tokio 示例（那样既没有教学价值，也会把 work-stealing 前提带进来）。
- 用全局/跨核计数器统计「共服务 N 个请求」：那是热路径共享可变状态。改成
  **每 shard 自己的 `usize`**，退出时各 shard 把**自己的**计数发回控制面。
- 为聊天模拟 `broadcast` 的「滞后即丢消息」语义：改用有界队列 → 慢读者是
  背压信号而不是内存增长（MUST #4）。
- 跨 shard 聊天：需要把每条消息路由到 owner shard（`CoreMessage` 构造配方），
  属设计项，不在教学卡里发明。
- 无限 `accept().await` 循环 + 依赖关停收尾：实测（本机 kqueue）在 accept 仍
  处于 armed 状态时，`shutdown_with_timeout(5s)` 会**走满 5s 优雅窗口**才升级
  强制拆解（首版示例实测 5.004s）。改为 accept 循环自带空闲窗口先自行结束，
  优雅关停因此是真正的优雅关停；这条测量也写进了 TUTORIAL 的
  「what you cannot do」。
- 用 `#[allow(clippy::type_complexity)]` 压掉控制面结果通道的类型复杂度：
  改成 `type SessionResult = ...` 别名（不用 allow 换 GREEN）。
- 为了在示例里打印「当前 core id」而新增公开 API：`cpu::current_core_id` 是
  crate-private，示例只打印「在 worker shard 上」，不发明新公开面（MUST NOT #10）。
- 在示例里用 `.compat()` / `futures::io` 适配器：`tokio::io` 的
  `AsyncRead/AsyncWrite` 已原生实现在 `AsyncTcpStream` 上（`src/compat.rs`），
  示例直接用 `AsyncReadExt`/`AsyncWriteExt`。
- `tonic::transport::Endpoint`/`Channel`：与 `!Send` transport 结构冲突
  （沿用 2026-11-12 gRPC client 腿条目的裁定）。

**证据：**

- 示例实测（本机 macOS/kqueue，`timeout` 兜底，均为 rc=0）：
  `hello_world` 0.38s；`tokio_echo` 0.67s（`accepted per shard (core, connections): [(0, 1)]`）；
  `tokio_chat` 0.89s（bob 看到 3 行、alice 看到 2 行，扇出与自回显均正确）；
  `grpc_echo_tutorial` 0.49s（1 core）/ 0.05s（2 cores, 8 RPC）。
  `MINISS_EXAMPLE_CORES=2` 下 echo 与 gRPC 均通过（每核一条 `SO_REUSEPORT`
  监听，`accepted per shard (core, connections): [(0, 0), (1, 1)]` 显示内核把连接分给了其中一个 shard）。
- 静态门：本卡文件 `rustfmt --check` 干净；`cargo clippy --lib --examples --
  -D warnings` 干净；`cargo check --examples --all-features` 干净；
  `just arch-audit` **无 HARD FAIL**（`examples/` 零命中：无 `Arc<Mutex`、
  无 `unbounded`、无 `static mut`、无 `unsafe`）；`just docs-audit` 通过；
  `just diff-audit tasks/tokio-ported-examples.yaml` GREEN；
  `cargo test --lib` 225 passed / 0 failed；
  `cargo test --test runtime_safety_models` 6 passed / 0 failed。
- **未完成的整门（诚实记录，非本卡缺陷）**：`just fast` 与 `just check` 当前在
  共享工作树里被**并行 agent 的未跟踪文件**挡住——
  `cargo fmt --check` 报 `tests/chaos_harness_tcp.rs`、`tests/common/chaos.rs`
  未格式化；`cargo clippy --all-targets -D warnings` 报
  `tests/stateright_models.rs:24` 的 `unexpected cfg value: stateright-models`
  （该 agent 尚未把 feature 写进 `Cargo.toml`）；`just test-regular` 报
  `tests/chaos_harness_tcp` 4 个编译错误。这些文件都不在
  `tasks/tokio-ported-examples.yaml` 的 `allowed_files` 内，按合同不得改动，
  也不得靠 `cargo fmt --all` 去重排别人的在飞文件。本卡文件本身的全部门禁如上
  逐条通过；整门需等上述两张卡落地后重跑。

**推翻条件：**

- 若上游 `examples/echo.rs` / `examples/chat.rs` 的许可证或形状变化（例如
  Tokio 改许可、或示例改用新 API），文件头与差异表必须同步更新，而不是继续
  声称派生自旧版本。
- 若真实需求是跨 shard 聊天/广播（有具体用例为证据），那是设计项：需要把
  消息路由到 owner shard 的**有界**通道并给出背压语义，而不是在示例里加锁。
- 若 `AsyncTcpStream` 将来提供零成本 `split()`（不引入 `Arc`/原子），chat 示例
  应改回双任务形态并更新差异表。
- 若 accept 循环在关停时不再需要「先自行结束」就能优雅退出（即 armed accept
  能被关停路径直接取消并秒级收敛），TUTORIAL 里那条实测结论应删除。

**架构审计：** 示例只新增文档级代码，未引入共享可变状态、锁、原子计数器、
runtime 创建（除启动时唯一一次 `MultiCoreRuntime::new`）、热路径阻塞调用、
无界队列、全局队列或跨核流量。跨核只有两种既有形状：控制面的有界
`crossbeam` 启动/结果通道（容量 = cores 或 1，属控制面而非数据面）与
`start_on` 构造配方；数据面全部 `spawn_local`。涌现概念登记（MUST NOT #10）：
**无新生产概念**——新增的只有示例内部的 `Registry`/`SessionResult` 类型别名、
`MINISS_EXAMPLE_*` 环境变量与每 shard 连接上限常量，全部是示例私有、不进库。

## 2026-11-12 用户空间混沌工程套件（Tier 3）：对抗性使用者，而非又一套协议测试

**选择了什么。** 新增三个集成测试二进制 `tests/chaos_harness_{tcp,http,grpc}.rs`
与共享装配 `tests/common/chaos.rs` + `tests/common/chaos_h2.rs`，由
`just chaos` 串行运行、`MINISS_CHAOS=1` 门控（沿用
`chaos_shard_freeze`/`MINISS_CHAOS_FREEZE` 先例，故 `just test-regular`
编译但立即返回）。它们扮演**敌意使用者**：

- 自造 HTTP/2 客户端（preface/SETTINGS/HEADERS/DATA/RST_STREAM/GOAWAY +
  手写 literal HPACK，无 Huffman、无动态表），可以不发 preface、发半截
  preface、发撒谎的 length prefix、在任意时刻 RST；
- `SO_LINGER(0)` 让 `close()` 变成 RST 而不是 FIN（正常客户端表达不了这个）；
- 场景矩阵：连接洪水、慢速攻击/半开、流中途取消（unary + 三种 streaming +
  HTTP RST 风暴）、畸形流量、`ShardConcurrencyLimitLayer` 洪水与许可回收、
  关停风暴（含 handler 在飞、句柄 drop 与 shutdown 竞速）、listen/accept/close
  抖动、以及一个诚实的 perf smoke。

**拒绝了什么。** 拒绝用 `h2`/`hyper` 客户端做攻击侧：协议正确的客户端无法
表达"半截 preface"或"HEADERS 后立即 RST"，而且会给被测运行时再引入一个
async 引擎。拒绝给攻击侧起 Tokio runtime（同理）；拒绝把混沌套件放进
`just fast`（Tier 1 负清单：socket/thread/sleep 一律禁入）或 `just check`
的默认路径；拒绝"跑几次看绿"——发现的每个机制都写成单次确定性探针。
拒绝在语义不明时拔高断言（`shutdown_with_timeout` 的 10 s 观测第一版就是
把"graceful 窗口"误当"关机完成"，已按真实契约改写）。

**证据。** `just chaos` 三腿 27 个场景，串行、有界、每个用例都有 panic-safe
的 server guard（`Drop` 里做有界 shutdown+join）与终态 oracle
（`termination_snapshot().all_zero()` 的资源账本 + 进程 fd 增量）：

- `chaos_harness_tcp` 8/8（12.8 s），`chaos_harness_http` 8/8（6.4 s），
  `chaos_harness_grpc` 11/11（4.6 s）；热缓存整套约 25 s。
- 发现的真实缺陷/摩擦（机制 + 处置见 findings/ux 台账）：
  #68（shard-affine 许可跨线程 drop 仍静默跳过，S6 的用户层确定性 witness，
  观测 `current() == 1`）、#69（gRPC 客户端 connect 不验证 h2 握手 + 连接任务
  丢弃 hyper 错误，观测 `Code::Cancelled "operation was canceled"`、无对端地址）、
  #70（h2 服务端无握手/空闲截止时间，观测 16/16 半开握手 2.4 s 后仍被接受）；
  UX-1（`shutdown_with_timeout` 在 worker 尚未退出时返回 `Ok`，实测耗时等于
  10 s 窗口）、UX-2（#69 的用户视角）、UX-3（控制面 API 误用可编译、在 shard
  内 panic）、UX-4（#70 的用户视角）。
- perf smoke 只报"灾难地板"（TCP 5257 ops/s、http 2874 ops/s、grpc 1025–4337
  ops/s，同机跨轮波动已近 4 倍）：这是 ±40% 仪器（见本文件 2026-10-17
  bench-smoke 行），不支撑任何百分比回归结论；地板设成健康值的 1/10 以下，
  只回答"是否停滞"。
- `just fast` rc=0（混沌套件不在 Tier 1 路径里，`cargo test --lib` 与
  property models 不受影响）。

**推翻条件。**
- 若攻击侧客户端改由 `h2`/hyper 提供（例如需要测 HPACK 动态表/流量控制窗口的
  细节），本文件的手写 wire 层应整体删除而不是并存两套客户端——但现在它承担
  "发送协议不允许的字节"这一唯一职责，换掉就失去混沌能力。
- 若 `shutdown_with_timeout` 改为返回 `Err(Escalated)`，#68 之外的 UX-1 条目
  与其场景断言要一起改（该断言有意钉住"窗口内返回"，不是"关机完成"）。
- 若 `ShardConcurrencyLimit` 落地统一 affine-release，#68 witness 的
  `assert_eq!(current, 1)` 会失败——那是**预期信号**，正确做法是翻转为
  `0` 并更新台账，绝不放宽断言。
- 若混沌套件的稳定耗时超过 5 分钟（例如洪水规模被调大），必须从
  `just nightly` 移除并保持手动入口，而不是抬高 Tier 3 预算。

**架构审计。** 纯测试层 diff：`src/` 一行未动。没有共享可变状态、锁
（无 `Arc<Mutex>`/`Arc<RwLock>`/`tokio::sync::Mutex`）、运行期 runtime 创建、
热路径阻塞调用、无界队列、全局队列或跨核任务投递。被测服务端一律
`start_on`/`spawn_local`（与示例、`MinissGrpcServer` 同形）；攻击客户端跑在
普通测试线程上，且只通过 socket 与被测运行时交互——这正是"用户空间"的定义。
测试侧 `Arc<AtomicUsize>` 计数器是装配（既有同形用法），不在生产路径。
`skills`/`kqueue` 无影响：套件只用 loopback TCP，两个后端同一份代码。

**涌现概念登记（MUST NOT #10）。** 新增概念全部落在 `tests/common/chaos*.rs`
且在任务卡 `tasks/chaos-harness.yaml` 预先登记：
`ChaosGrpcServer`/`ChaosHttpServer`（guard + 有界 drop）、`H2Wire` +
`FrameReader` + `hpack_literal`（最小 h2 攻击者）、`PerfSmoke`（±40% 仪器
语义的唯一实现）、`chaos_enabled`（`MINISS_CHAOS=1` 门控）、
`InstrumentedEcho`/`InflightGuard`（许可并发观测）。没有新增生产类型、通道、
哨兵常量或协议；`tests/common/quiescent.rs` 只把既有的 `open_fd_count` 从
私有改为 `pub`（供 churn 场景在运行时存活期间采样），判定阈值与语义未动。

**验证证据（逐条，含未通过的整门说明）。** `just chaos` 连续两次全绿：三腿
11/11 + 8/8 + 8/8 = 27 场景，wall time 27 s（两次一致），硬预算 300 s；
不带 `MINISS_CHAOS=1` 时三条腿合计 0.31 s 全部 no-op（证明 Tier 2 不被污染）。
`cargo clippy --test chaos_harness_{tcp,http,grpc} -- -D warnings` 干净；
`cargo check --all-features` 干净；`rustfmt --check` 对我新增/修改的六个文件干净。
`just fast` 的五个步骤**逐一**通过（`check_no_ignored_tests` GREEN、
`check_tier1_negative_list` GREEN、`audit_architecture` rc=0 且混沌文件零命中、
`cargo test --lib` 225 passed、`runtime_safety_models` 6 passed）；但整条
`just fast` 当前被**并行 agent 的未跟踪在飞文件** `tests/stateright_models.rs`
挡住（`rustfmt` 报语法/格式错误，该文件不在本卡 `allowed_files` 内，按合同不得
改动）。该文件落地后整门即可重跑；本卡自身没有一个被 fmt/clippy/test 拦下的
文件。

## 2026-11-12 Makepad Relax（活体 Rust JIT）作为开发内循环工具：评估后不采纳，只留文档与复核条件

**选择了什么：**

- 按 Relax 官方文档的**真实安装路径**装好了 runner（不是 crates.io 包，也没有
  binary release）：
  `git clone https://github.com/makepad/relax` +
  `cargo build --release --manifest-path relax/Cargo.toml -p relax-runner --bin relax`
  （3 m 30 s）。文档 *Building* 表里的 `-p relax-compiler` 构建的是 workspace
  库、不是 `relax` 命令本身——`-p` 只构建 workspace 成员，这是文档自身的不一致。
- 在一份 `/tmp` 副本上完成实测（真实树上被两个上游缺陷挡住，见下）。副本只
  改了两处：`axum` 钉到 0.7.5、`src/signal.rs` 的 `signal as i32` 改写。结果：
  **`relax test --lib --cfg debug_assertions` 225/225 通过**；
  `relax run --example hello_world` 跑通（runtime 创建、shard 任务、`spawn_local`、
  `Rc<RefCell>` 全部正常）；`--test timer_residual_probe` 4/4、
  `--test integration_http` 11/11（真实 loopback socket，走 mio/kqueue）、
  `--test net_udp` 10/10、`--test tonic_grpc` 7/7、
  `--test runtime_safety_models` 6/6。**`unsafe`、线程、mio、TCP/UDP、hyper、
  tonic 都不是 JIT 的障碍**；macOS 上 `cfg(io_backend)` 无需 `--cfg`（
  `all(unix, not(linux))` 分支成立），Linux 上因 `build.rs` 不执行需要手工
  `--cfg io_backend="io_uring"`。
- 新增 `docs/DEVLOOP.md`：今天**推荐的内循环仍是 cargo**（编辑 `src/` 后
  `cargo test --lib` 4.6 s、无改动 0.4 s；`cargo run --example hello_world`
  4.8 s；`cargo test --test runtime_safety_models` 0.7 s），并记录 Relax 的
  实测数据、摩擦清单与复现命令。
- **不给 `justfile` 加 `watch` 配方（有意为之）**：一份今天在 `main` 上必然
  失败的配方比文档化的命令更糟；`bacon`/`cargo-watch` 也不落成配方（两者的
  可执行文件本机未安装，配方会把"缺前置"推迟到别人会话里才暴露）。配方应
  等下面第 1、2 条上游缺陷修好后，作为一次独立改动加入。

**拒绝了什么：**

- 拒绝把 Relax 当默认循环：在**真实树**上它根本到不了我们的代码——
  1. `axum 0.7.9`（`tonic 0.12 → axum` 的传递依赖）解析失败：
     `routing/mod.rs:356:9: expected ';' or '}' after expression (found Ident 'Router')`。
     最小复现（rustc 接受、Relax 拒绝）：`macro_rules!` 里
     `( $self_:ident, mut $inner:ident => { $($stmt:stmt)* } )` 配上无分号的
     尾表达式实参，`$($stmt:stmt)*` 之后还要继续记号。把 `axum` 钉到 0.7.5 可以
     绕过，但那是 `Cargo.toml`/lock 改动（本卡 `allowed_files` 之外），且任何
     `cargo update` 都会撤销它。
  2. `src/signal.rs:77` 的 `signal as i32`（`signal: nix::sys::signal::Signal`，
     由 nix 的 `libc_enum!` 生成）被判 `E0606: casting Signal as i32 is invalid`。
     纯源码形态的 `#[repr(i32)]` 枚举转换在 Relax 下正常（已单独验证），所以缺口
     在宏展开后的枚举元数据，而不是"枚举转整数"。
- 拒绝用"跑得快"作结论：编辑→判定的实测是 **5.1 s**（`relax test --live`，
  `patch` 本身 6.3 ms、`selected=affected skipped=223`），与 cargo 的 4.6 s
  **基本平手**；而为此付 3 m 30 s 工具链构建 + 本依赖图 **7.4 GB**
  `target/makepad-run` 缓存（官方数字是 hello 包 120–190 MB），本机
  `~/Library/Caches/mbx` 共享缓存已 47 GB（本卡之前就存在，未清理）。
  Relax 的真实优势是"一个热进程持续运行、状态不丢"（服务器、UI），不是
  0.12 s 就能跑完的单元测试二进制。
- 拒绝**静默漏测**的判定：`relax test` 不定义 `debug_assertions`，于是
  `src/io/mod.rs` 里 4 个 `#[cfg(all(test, debug_assertions))]` 账本测试
  **不运行**（221 vs 225），必须显式 `--cfg debug_assertions`。会悄悄少跑测试的
  循环比慢的循环更糟，这一点必须写进文档而不是留在"记得加参数"里。
- 拒绝把 `relax test <file.rs>`（单文件形态）当作 `tests/*.rs` 的入口：它解析
  不到被测 crate（`E0432: unresolved import rust_miniss::timer::SleepFuture`）。
  集成测试只能走 `relax test <package> --test <name>`。

**证据。** 详见 `docs/DEVLOOP.md`（安装命令、逐目标结果表、cargo vs Relax 计时表、
摩擦清单）。关键测量（同机、热缓存、单次量级）：

| 循环 | cargo | Relax |
|---|---|---|
| 编辑 `src/` → 225 个 lib 测试绿 | 4.6 s | 14.9 s |
| 编辑 → 一个示例的输出 | 4.8 s | 2.7–3.9 s（热）/ 47.6 s（冷缓存首跑） |
| 编辑 → 判定（活体会话） | 进程重启 | 5.1 s 判定，补丁本身 6.3 ms |
| 磁盘 | 复用既有 `target/` | +7.4 GB |

摩擦（全部可复现，已入 `docs/DEVLOOP.md`）：无 `Cargo.lock` 时报
`registry package 'syn': 2.0.119 (chosen for 2.0.1) does not satisfy '3'`
（版本号不是用户能行动的东西）；**未触达**的依赖（`icu_collections` 两个
`E0432`）在程序照常运行并通过时也照样打印诊断，而文档给的"等检查"开关
`--check-first` 被解析器拒绝（`flag '--check-first' is not supported by
makepad run's resolver`）；`relax test --live` 会被**自己生成的**
`target/makepad-run/build/*/out/private.rs` 变更再次触发，一次编辑产生三个
verdict（group 0/1/2，首个 `selected=all why="non-body edit"`）；
`--allow-c` 在这棵树上是必需的（`ring`/`aws-lc-rs` 要编 C），而缺参数时第一个
报错名字却是一个 dev-dependency（`generator`，来自 `loom`）。

**推翻条件。** 下列任一条成立即重新评估，并按需要加入 `watch` 配方：

1. 上游能解析 `axum 0.7.9`（上面那个 `stmt` 片段形态）——去掉硬停止 1。
2. 上游接受 `nix` 的 `Signal as i32`——去掉硬停止 2。
3. 上游为 `relax test` 定义 `debug_assertions`（或文档明写必须
   `--cfg debug_assertions`）——判定才可信。
4. 若这个仓库的主循环有一天变成"长驻热进程"（例如持续运行的 HTTP/2 服务器
   调优、或需要一个跨编辑保留状态的会话），那么即使计时打平，Relax 的
   6.3 ms 热补丁也应重估——那时的对比对象是"进程重启丢状态"，不是
   `cargo test --lib`。

**架构审计（MUST #8）。** 本卡是**纯文档**改动：`src/`、`tests/`、`Cargo.toml`
一行未动，`justfile` 也未改。没有共享可变状态、锁、原子、运行期 runtime 创建、
热路径阻塞调用、无界队列或跨核投递——Relax 只作为外部进程被调用（且未被接入
任何 gate）。`tasks/relax-eval.yaml` 记录了 `allowed_files`。

**涌现概念登记（MUST NOT #10）。** 无：没有新增类型、通道、哨兵常量或协议。
`docs/DEVLOOP.md` 里的命令串不是新机制，只是既有 cargo/just 入口的重述。

**验证。** `just fast` 在本卡落地时被并行 agent 的在飞未跟踪文件
`tests/stateright_models.rs` 挡住（`cargo fmt --check` 报格式 diff，该文件不在
本卡 `allowed_files` 内，按合同不得改动）；本卡自身要改的文件不含任何 Rust 源码。

## 2026-11-12 批次 4：stateright 生命周期协议模型（lease + shutdown）

**选择了什么：** 用 `stateright` 0.31 把两个反复出事的生命周期协议写成 Rust
状态机并穷举，作为**协议层活体 oracle**（`tests/stateright_models.rs`，
`stateright-models` feature 门控，`just model-check` 运行，Tier 3，永不进
`just fast`）：

1. **`LeaseModel`** — `src/lease.rs` + `src/io/readiness.rs` 的协议抽象：单一
   抽象资源、相位 `Idle/Armed/Quarantined{confirmed}/Released`、代际计数、
   容量 1 的 owner 有界 inbox、账本 `acquired/released`。不变量 = 2026-11-07
   lease 条目的四条 + MUST #9 的可观测性：I1 线性所有权、I2 放弃≠释放、
   I3 代际身份、I4 账本闭环、I5 路由失败必须响亮。设计开关即变异靶：
   `tag_terminal`、`confirm_before_release`、`route_on_foreign_drop`、
   `count_route_failure`。
2. **`ShutdownModel`** — finding #50 在协议层的形状：`Serving/ShuttingDown/
   Joined`，join 不得在 `pending_abandon || op_live` 时完成；S1 join implies
   quiescence、S2 quiescence reachable（liveness sanity）。设计开关即变异靶：
   `join_flushes_routes`、`foreign_drop_routes`。

**拒绝了什么：** TLA+/TLC（Java 依赖）与 Quint（TS 依赖）作为主方案——理由
已在 `docs/PLAN-tokio-compat-and-validation.md` 的形式化方法判断节记录；
不引入独立外部模型文件与第二套工具链。也拒绝把模型放进 `just fast`/`just gate`
（穷举是秒级但语义上是 Tier 3 兜底），以及给整个 runtime 建模（只建模协议）。

**证据：** `just model-check` rc=0，8 个测试全绿。设计配置：`LeaseModel` 29
unique states / max depth 9；`ShutdownModel` 9 unique states / max depth 5。
变异矩阵（每个开关被点名的性质抓住）：`tag_terminal=false` → I3（53 states）、
`confirm_before_release=false` → I2（47）、`count_route_failure=false` → I5
（20）、`route_on_foreign_drop=false` → I4（13）、`join_flushes_routes=false`
→ S1（11）、`foreign_drop_routes=false` → S1（10）。`just fast` rc=0，证明
feature 门控把模型挡在默认构建之外。

**推翻条件：** 若实现中 lease/shutdown 协议偏离本模型的相位/账本抽象（例如
引入新的 terminal 通道或第二条 abandon 路由），模型必须同步重写，否则其
GREEN 不再代表生产协议；若 Tier 3 预算证明 stateright BFS 在协议扩展后超过
分钟级，可拆分 `model-check-lease` / `model-check-shutdown` 两条配方，但不得
降级为仅默认构建内的快速运行。

**架构审计（MUST #8）。** 本批次是测试 + 文档 + feature 声明：`src/` 未动；
模型只在测试进程中构造纯值状态机，无共享可变状态、锁、原子、runtime 创建、
热路径阻塞调用、无界队列或跨核投递。`stateright` 是 dev-dependency，默认
构建不编译。

**涌现概念登记（MUST NOT #10）。** 新增且登记：`stateright-models` feature
（默认关闭，唯一消费者是本测试文件）；`just model-check` 配方（Tier 3）。
无新运行时类型/通道/哨兵常量。模型内的 `guard_live`、`stale_acted`、
`released_unconfirmed`、`route_attempt_failed`、`quiescence_violated` 是
测试局部 oracle 字段，不进入生产代码。

## 2026-11-12 混沌套件三缺陷 + 一个 UX 缺陷的修复：owner 路由释放、握手闸门、诚实的关停结果

**选择了什么。**

1. **#68（MUST #9 残留）**：`ShardConcurrencyLimit` 的许可在**跨线程 drop** 时不再
   静默跳过，而是走 owner 路由：取许可时捕获 owner（线程 id + 该 shard 的
   `CoreHandle`），drop 时三选一——owner 线程就地 `release_state_permit`；其他线程
   用**有界** `CoreMessage::OwnerRelease`（新增变体，`Send` 的释放配方，只在 owner
   的消息轮上执行）投回；无路由则 `unrouted_shard_permit_releases()` 计数 +
   `tracing::error!`，槽位留在 owner 上（可观测，不静默）。owner 侧把路由释放计入
   `routed_releases()`，于是"释放发生了"和"它走了跨线程路由"两半都可断言。
2. **#69（connect 语义 + 错误丢弃）**：`MinissGrpcTransport::connect_with_timeout`
   的 `Ok` 现在真的等于"TCP + HTTP/2 握手完成"。机制是 `src/hyper_rt.rs` 的
   **preface gate**：把交给 h2 状态机的字节流包一层，校验对端**必须首发的帧**
   （客户端角色：SETTINGS 帧头；服务端角色：24 字节 client preface + SETTINGS），
   判定通过 `HandshakeGate` 发布；`connect` 在 caller 的 timeout 内 await 该判定。
   非 h2 对端因此在 connect 处失败为 `MinissGrpcClientError::Handshake { addr, cause }`
   （带地址 + 具体原因），而不是第一次 RPC 的裸 `Cancelled`。连接驱动任务的
   hyper 错误不再被 `let _ =` 丢弃，改为带对端地址的 `tracing::warn!`。
3. **#70（服务端握手截止时间）**：同一个 gate 给服务端提供"握手是否完成"的信号，
   accept 任务多一个 select 臂 `handshake_deadline_expired(&gate,
   DEFAULT_HTTP2_HANDSHAKE_DEADLINE = 5s)`：**只在握手未完成时**触发，触发即关闭
   连接并 `tracing::warn!`；握手一旦完成该臂永久 pending，所以它**不是** idle
   timeout（已建立的空闲连接仍由 keep-alive 管）。
4. **UX-1（关停结果说谎）**：新增 `MultiCoreRuntime::begin_shutdown_with_timeout`
   返回 `ShutdownOutcome::{AllWorkersExited, Escalated}`——窗口内全部 worker 已退出
   才报前者，窗口到期（已置 force 标志并唤醒全部 worker、但**不等**它们退出）报后者。
   `shutdown_with_timeout` 保留签名与行为（124 处调用点，其中若干**故意**依赖
   graceful-window 契约），但文档明确 `Ok` 只表示"关停已发出/窗口已用尽"，绝不表示
   "worker 已退出"。

**拒绝了什么。**

- 拒绝给 `shutdown_with_timeout` 换返回类型（`Result<ShutdownOutcome>`）：会打断
  124 处调用点，其中 `tests/multicore_tests.rs` 等文件不在本卡 `allowed_files` 内，
  且部分用例**故意**用短窗口验证"窗口即上界"的契约。也拒绝让它"在预算内真的等
  join"：那会把 graceful 窗口变成"窗口 + 未定义长度的升级等待"，与 #53 的升级设计
  冲突，并让现有"graceful 阶段在窗口内"的 pin 变成不可写。
- 拒绝为 #68 另开一条与 core inbox 平行的通道（AGENTS.md 2026-11-08 审计已把
  `IoRetirementMailbox` 记为待并入项）：`OwnerRelease` 是既有两条 typed owner 路由
  （`CancelIoToken`/`CancelTimer`）的泛化形态，也是 2026-11-07 lease 条目"统一
  affine-release"方向的第一块。
- 拒绝把许可计数改成 `Arc<AtomicUsize>`（跨线程 drop 直接减）：那会把原子写带回
  取许可的热路径，违反 MUST #3/#6 的 shard-local 前提。
- 拒绝"只改文档"处理 #69（把承诺降级为"TCP + 建立 h2 客户端状态机"）：hyper 的
  `SendRequest::poll_ready` 只是"通道是否关闭"的检查，服务端 `Connection` 也没有
  握手完成钩子，所以**唯一**能观测对端首帧的位置就是交给 h2 的字节流；既然能观测，
  就应当兑现承诺而不是缩小它。
- 拒绝用"首个请求到达"当服务端握手截止时间：已建立但空闲的连接是合法形态
  （keep-alive 就是为它存在的），那会把正常长连接误杀。

**证据。**

- `just fast` rc=0（含 4 个新的纯 CPU gate 单测：字节透传、非 SETTINGS 首帧拒绝、
  server 角色需要 preface+SETTINGS、握手前 EOF 是拒绝而非静默通过）。
- `just chaos` rc=0，28/28（原 27 + 新增 UX-1 pin），墙钟 30s（预算 300s）。
- 变异证据（每个 pin 在修复被移除时**失败而非挂死**）：
  - #68：把 owner 路由改成永不投递 → `grpc_foreign_thread_permit_drop_witness`
    `left: 1, right: 0`（"the foreign-thread permit drop did not reach the owning
    shard"）。
  - #69：删掉 `handshake.completed().await` → `connect_to_a_non_h2_peer_fails_at_connect_with_the_address`
    "connect returned Ok for a peer that never spoke HTTP/2"。
  - #70：把 deadline 臂换成 `pending()` → `http_slow_loris_partial_preface_is_bounded`
    `left: 0, right: 16`。
  - UX-1：把 `Escalated` 改成 `AllWorkersExited` → `shutdown_with_timeout_reports_escalation_instead_of_ok`
    在 200ms 窗口后报 `AllWorkersExited` 并失败。
- 修复前的 witness 证据保留在 `docs/review/runtime-safety-findings.md` #68/#69/#70 与
  `docs/review/ux-findings.md` UX-1/UX-2/UX-4 的"证据"段（同一探针的修复前输出）。

**推翻条件。**

- 若 `CoreMessage::OwnerRelease` 被用来投递**任意**代码（例如把请求路径的工作塞进
  它），本条目失效：它的契约是"一次跨线程 drop 对应一条有界释放消息"，不是通用
  任务通道（那正是 `StartTask` 的职责）。
- 若 h2 上游给 hyper 补上握手完成钩子（`SendRequest`/server `Connection`），preface
  gate 应退化为该钩子的薄封装；届时 `handshake_gate_forwards_bytes_verbatim` 与
  `connect_to_a_non_h2_peer_fails_at_connect_with_the_address` 必须仍然 GREEN，
  否则说明换实现时丢了语义。
- 若将来允许"未完成握手的连接"由部署层兜底（例如明确要求 L4 代理负责），
  `DEFAULT_HTTP2_HANDSHAKE_DEADLINE` 可以变成配置项，但**不得**变成"无截止时间"：
  `http_slow_loris_partial_preface_is_bounded` 会先失败。
- 若 `shutdown_with_timeout` 的调用点全部迁移到 `begin_shutdown_with_timeout`，
  可以删除前者；在那之前删除它属于破坏性变更，需要单独裁定。

**架构审计（MUST #8）。** 无共享可变状态、无锁、无原子（许可计数是 shard-local
`Cell`，unrouted 计数是 thread-local `Cell`）、无 runtime 创建、无阻塞调用、无无界
队列。跨核流量只有"每次**跨线程许可 drop** 一条有界 `OwnerRelease`"（清理路径，
不在请求热路径上）；热路径（`poll_ready`/`call`/owner 线程 drop）与修复前逐字节
相同。preface gate 每连接多一次 ≤33 字节的缓冲拷贝，判定后是纯委托。

**涌现概念登记（MUST NOT #10）。** 新增且登记：`CoreMessage::OwnerRelease` +
`OwnerReleaseRecipe`（必要性：shard-local 注册表槽位没有 token 身份，两条既有 typed
路由都表达不了；复用既有有界 inbox 而非新通道）；`HandshakeGate`/`GatedStream`/
`HandshakeRole`/`HandshakeRejected`/`DEFAULT_HTTP2_HANDSHAKE_DEADLINE`（必要性：
hyper 没有握手完成信号，字节流是唯一观测点，一个 seam 同时服务 #69 与 #70）；
`ShutdownOutcome`/`begin_shutdown_with_timeout`（必要性：`Result<()>` 无法区分两种
结局，而换返回类型会打断 124 处调用点）；`routed_releases()`/
`unrouted_shard_permit_releases()`（必要性：MUST #9 要求路由可观测，形状对齐既有
`unrouted_readiness_arm_releases`）。测试侧新增 `H2Wire::peer_closed`（必要性：
`next_frame` 把"对端关闭"和"暂时没数据"都报成 `Ok(None)`，而 #70 的 pin 必须区分
这两者）。
| 2026-12-13 | File fallocate and ranged writeback join both backends | Add `Op::Fallocate`/`Op::SyncFileRange` mirroring `Fsync` (shard-local `PendingOp` + descriptor lease, `FileTarget` fixed-file support), epoll thread-pool `fallocate(2)`/`sync_file_range(2)` jobs, and `AsyncFile::{allocate,punch_hole,sync_file_range}` with semantics-mapping docs; backlog and deferred-NIC classification in `docs/IO_URING_COMPLETION.md`. | `WriteVectored` revival (deleted 2026-10-17, zero callers); kernel `Timeout` duplication of the timer wheel; claiming perf wins from `bench-smoke` (a ±40%-class instrument). | VM (kernel 7.2) both legs: `test_async_file_fallocate_allocate_and_punch_hole` + `test_async_file_sync_file_range_completes` pass on io_uring and epoll; zero-length fallocate returns kernel `EINVAL` on both and the pin asserts it; host `cargo test --test test_io` 62/62 and `just fast` green. One pre-existing VM failure (`accept_transient_client_rst_does_not_break_listener`) reproduces on stashed baseline and is untouched by this change. | Revisit if a caller needs `OpenAt2`/`Statx` path ops (next P1 in the backlog) or if same-host interleaved A/B promotes an opt-in knob default. |
| 2026-12-13 | Positioned vectored file write joins both backends | Add `Op::WriteVectored`/`CompletionKind::WriteVectored`, shard-local `PendingOp::WriteVectored` with boxed iovec storage, `FileTarget::writev`, thread-pool `pwritev`, and `AsyncFile::write_vectored_at` with `IOV_MAX=1024`, empty-list and `i32::MAX` total rejection before submit. Deterministic 64-step byte-image model pins shard order, counts, and zero-total behavior. | TCP queued `WriteVectored` revival; sequential cursor fallback writes; treating empty shard list as a successful zero write; claiming a throughput win without same-host evidence. | Measured: host filtered pins pass, host `cargo test --test test_io` 64/64, VM kernel 7.2 both io_uring and epoll legs pass the two pins, host `just fast` and architecture audit pass. Inferred: one `WRITEV` replaces several positioned writes for callers holding sharded payloads; no performance claim is made from this evidence. | Revisit if a caller needs partial-write continuation helpers or if same-host file microbench evidence supports optimizing shard copying. |
| 2026-12-13 | File metadata snapshot joins both backends | Add `Op::Statx`/`CompletionKind::Statx(FileMetadata)`, boxed shard-local snapshot storage on io_uring (empty path + `AT_EMPTY_PATH`, descriptor is the subject), thread-pool `statx(2)` on epoll, `Unsupported` on macOS, plus `STATX_*` masks and `AsyncFile::metadata` with semantics-mapping docs. A 32-step LCG size/inode model pins freshness against the write path. | Exposing `libc::statx` across the public API; path-based statx (no path storage lifetime); fixed-file `Statx` SQEs (io-uring 0.7 builder accepts `Fd` only); claiming a perf win without same-host evidence. | Measured: host filtered pins pass (Unsupported branch), VM kernel 7.2 both io_uring and epoll legs pass both pins, host `cargo test --test test_io` and `just fast` green, architecture audit clean. The VM compile caught the `Fixed: UseFd` gap that the host build cannot see. | Revisit if a caller needs path-based statx or async open (P1 path ops) or if a future io-uring release wires `Fixed` for `Statx`. |
| 2026-12-13 | File resize and access advice join both backends | Add `Op::Ftruncate`/`Op::Fadvise` with `AsyncFile::set_len`/`advise`; same shard-local pending-op/lease shape as `Fallocate`; epoll helpers run on the thread pool (macOS `Unsupported`); `posix_fadvise` returns errno directly, so its helper maps `rc` (not `-rc`) through `from_raw_os_error`. A 48-step LCG truncate model pins the image and statx size after every step. | Swallowing invalid advice as a silent no-op; claiming `MADVISE` in this batch; a perf claim without same-host evidence. | Measured: host filtered pins pass, VM kernel 7.2 both io_uring and epoll legs pass both pins, host `cargo test --test test_io` and `just fast` green, architecture audit clean. The VM legs caught the Fadvise builder shape, a zero-length-write model bug, and the positive-errno return. | Revisit after a caller needs `MADVISE` (needs a `!Send` memory range on the owner shard) or `FADVISE` gains a safe enum wrapper. |
| 2026-12-13 | Memory advice joins both backends without a descriptor | Add `Op::Madvise`/`CompletionKind::Madvise` and the free function `fs::advise_memory` (never an `AsyncFile` method): no fd, no lease on either backend; io_uring builds the SQE directly with `descriptor_fd == None`, mio joins the existing no-lease gate (`Nop`/`Close`) and skips fd deregistration for it. `MADV_*` constants in `src/fs.rs` with a semantics-mapping table. | Piggy-backing madvise onto a file fd; making the range `Send`/`Sync`-shared; claiming the pin on an unaligned heap address (`EINVAL`). | Measured: host pin passes (Unsupported branch), VM kernel 7.2 both io_uring and epoll legs pass the pin, host `cargo test --test test_io` and `just fast` green, architecture audit clean. The VM legs caught the unaligned-address `EINVAL` that the host build cannot see. | Revisit if a caller needs advice tied to a registered buffer's lifetime (then ride the existing fixed-buffer lease) or if macOS gains an advice path. |
| 2026-12-13 | Path operations open the namespace (unlink/mkdir) | Add `Op::UnlinkAt`/`Op::MkdirAt` with owned `CString` path bytes riding the pending op (io_uring slab) or the thread-pool job (epoll); free functions `fs::remove_file_at`/`remove_dir_at`/`create_dir_at` at `AT_FDCWD` with interior-NUL rejection at the API boundary; no descriptor lease on either backend (anchor proof mirrors `Madvise`). A 32-step LCG name-set model pins the on-disk tree after every step. | Path-anchor leases (no registered descriptor to lease); path-based statx/open in this batch; a perf claim without same-host evidence. | Measured: host pins pass (Unsupported branch), VM kernel 7.2 both io_uring and epoll legs pass both pins, host `cargo test --test test_io` and `just fast` green, architecture audit clean. The uring leg caught the `dead_code`-hard-fail on keep-alive-only path fields (`#[allow(dead_code)]` with the lifetime comment). | Revisit for `RENAMEAT`/`LINKAT`/`SYMLINKAT` (two-path ownership) and for async open (path lifetime now proven, API decision remains). |
| 2026-12-13 | Two-path namespace ops join both backends | Add `Op::RenameAt`/`Op::LinkAt`/`Op::SymlinkAt` with two owned `CString` paths riding the pending op (io_uring slab) or the thread-pool job (epoll); free functions `fs::rename_at`/`hard_link_at`/`sym_link_at` at `AT_FDCWD`, flags 0 (no `AT_SYMLINK_FOLLOW`), symlink target bytes verbatim; no descriptor lease on either backend. A 40-step LCG name/group model pins the inode-sharing grouping after every step. | `RENAME_NOREPLACE` exposure (no caller yet; flags field exists in the opcode); following a final symlink in hard links; a perf claim without same-host evidence. | Measured: host pins pass (Unsupported branch), VM kernel 7.2 both io_uring and epoll legs pass both pins, host `cargo test --test test_io` and `just fast` green, architecture audit clean. The VM legs caught the fd-first `SymlinkAt` builder order and a missed mio lease-gate arm (host `AsRawFd` exhaustiveness cannot see either). | Revisit for async open (path lifetime proven, API decision remains) and for `RENAME_NOREPLACE` when a caller needs atomic no-replace. |
| 2026-12-13 | Async open joins both backends | Add `Op::OpenAt` (owned path; `O_NONBLOCK` force-added; `OPEN_MODE_DEFAULT` 0o666 subject to umask) and `CompletionKind::OpenAt{fd: OwnedFd}`; `AsyncFile::open_at` wraps the freshly opened descriptor directly — the descriptor is born inside the completion value, so no backend registry is needed. A fixed-seed LCG create/write/reopen model pins size, first byte, and the full disk image after every step. | `OPENAT2` with its `open_how` struct (hoist only when a caller needs resolve flags); exposing a raw `mode` choice; macOS `open` via thread pool (keeps the Linux-only posture consistent with the sibling file ops). | Measured: host `cargo test --test test_io` 75/75 and `just fast` green; VM kernel 7.2 both io_uring and epoll legs pass both open pins. The VM legs caught the mio `as_raw_fd` arm, a missed uring `descriptor_fd` arm (by-value `flags`/`mode` in the match), and a Rust 1.96 `str_as_str` compile error in the tests that the host toolchain accepted. | Revisit for `OPENAT2` when a caller needs `O_RESOLVE_*` semantics; revisit mode exposure if a create-permissions caller appears. |
| 2026-12-13 | Socket shutdown joins both backends; `poll_close` parks on it | Add `Op::Shutdown{fd, how}`/`CompletionKind::Shutdown` with shard-local `PendingOp::Shutdown` (io-uring 0.7.15 verified: `how` rides `sqe.len`, both `Fd` and `Fixed` construct `Shutdown` directly, no `Statx`-style fallback), thread-pool `shutdown(2)` on epoll (all Unix, not Linux-only), and `TcpStream::{shutdown_read,shutdown_write,shutdown_both}` over a private `run_shutdown` template mirroring `fs::run`; `BorrowedWrite` gains a dedicated `shutdown_wait` slot so `poll_close` parks on the op and submits inline `libc::shutdown(SHUT_WR)` only when the backend refuses admission. | An inherent `shutdown(how)` (shadows `AsyncWriteExt::shutdown`, which has a live pin); sharing the write `wait` slot for the shutdown future (would alias an in-flight write); Linux-only gating of the mio helper (shutdown(2) is universal Unix); claiming co-reaped buffering semantics that differ by platform. | Measured: host filtered pins 4/4, VM kernel 7.2 both io_uring and epoll legs 4/4, host `test_io` 75/75, `just fast` and arch-audit exit 0. The VM legs caught an `E0614` (by-value match binding, double deref) and a real `SHUT_RD` platform split (Linux: buffered bytes stay readable after `SHUT_RD`, EOF after drain; macOS: buffer discarded, immediate EOF) — the pin now asserts the portable contract and gates the buffered-bytes assertion to Linux. QUIC props failures seen in one full parallel run were registered as a pre-existing parallel-sensitive finding (see `runtime-safety-findings.md`), not hidden. | Revisit if a caller needs `SHUT_WR` close without half-close semantics, or if a future io-uring release changes the `Shutdown` builder shape. |
| 2026-12-13 | Async listener construction joins both backends (staged trio) | Add fd-less `Op::SocketBindListener{addr, backlog, reuse_port}`/`CompletionKind::SocketBindListener{fd: OwnedFd}`: on io_uring the three kernel stages share one slab slot (Socket CQE carries the new fd into the pending op, handler pushes Bind then Listen SQEs under the same packed identity, terminal CQE delivers once; any mid-stage failure closes the half-built descriptor). Sockopt configuration between stages mirrors `bind_tcp_listener` exactly (order + 256KiB buffers + conditional `SO_REUSEPORT`); epoll builds via thread-pool `socket2` in the same order. Public API: `AsyncTcpListener::{bind_async,bind_reuse_port_async}` with semantics-mapping doc. | Three separate public ops (`Socket`/`Bind`/`Listen` as caller-visible steps — no caller composes stages manually today; one combined op keeps the API surface at one promise); an inherent async `UdpSocket::bind_async` (UDP needs no listen stage and the combined shape is TCP-specific — deferred until a caller appears); claiming a construction-latency win without evidence. | Measured: host pin passes, host `test_io` 75/75, `just fast` and arch-audit exit 0; VM kernel 7.2 both io_uring and epoll legs pass `native_tcp_listener_bind_async_serves_echo`. VM legs caught a missing `decode_completion` arm (the staged handler consumes CQEs before the ordinary decoder; the arm exists for exhaustive matching and closes on failure). | Revisit for separate stage ops when a caller needs socket-without-listen (e.g. client socket pre-configuration), or for `bind_async` on UDP when a datagram caller needs nonblocking construction. |
| 2026-12-13 | SPLICE dual-lease | `Op::Splice` carries no lease field; `splice_to` submits under the primary lease for `fd_in`, each backend dup's `fd_out` at submit into a parallel extra-lease table keyed by the same slot and releases both together (ledger-counted both ways; SQE names the dup'ed number). Offsets are `i64` with `-1` = stream position. | Lease inside `Op` (custom Drop invades pending-op lifetime); a `submit_with_two_descriptors` trait method (interface growth without a second caller); `u64` offsets (cannot express the NULL offset pipe/socket ends require). | Measured probe: file->file `splice(2)` is `EINVAL` on this VM kernel (7.2 orbstack), file->pipe succeeds; pin shaped accordingly. VM both legs pass, host `test_io` 76/76, `just fast` 0, arch-audit 0. | Generalize the extra table into a multi-lease table when TEE or a third descriptor shape arrives, instead of adding another parallel table. |
| 2026-12-13 | TEE reuses SPLICE dual-lease | `Op::Tee{fd_in, fd_out, len, flags}` + `CompletionKind::Tee{bytes_transferred}`; both backends acquired the second lease through the same extra-table path the SPLICE batch built, so no new lifetime machinery. | A separate tee-specific lease path (the SPLICE shape already covers two-descriptor ops; duplicating it would fork the audit surface). | VM probe measured: pipe->pipe `tee` succeeds and leaves the source readable, file->pipe is `EINVAL`; pin shaped pipe->pipe and asserts non-consumption. VM both legs pass, host `test_io` 77/77, `just fast` 0, audit 0. | If a third dual-descriptor op arrives, generalize the extra table rather than adding a third parallel table. |
| 2026-12-13 | WAITID pidfd wait | `Op::WaitId{fd, options}` + `CompletionKind::WaitId{signo, code, status, pid}`; uring pending op owns a boxed zeroed `siginfo_t` named by the SQE `addr2`; SQE `id` is the lease dup'ed pidfd number via the target Normal value (WAITID id is not a fixed-file slot). mio runs `waitid(P_PIDFD)` on the thread pool. | Fixed index as id (waits the wrong object; measured status=0 on VM); exposing raw `siginfo_t` across the API (copied fields instead). | VM both legs pass pin `test_async_file_wait_pidfd_reports_exit_status` (status 42, pid match); host `test_io` 78/78, `just fast` 0, audit 0. Epoll leg needed the pin to poll pidfd-readable first: `O_NONBLOCK` from `from_std` makes waitid return EAGAIN pre-exit. | Revisit if a caller needs non-PIDFD idtypes (P_PID/P_PGID) — the op shape gains an idtype field then. |
| 2026-12-13 | FUTEX wait/wake | `Op::FutexWait`/`Op::FutexWake` (fd-less) + `fs::futex_wait`/`futex_wake` free functions with futex2 flags; epoll bridges to v1 BITSET ops (U32 only). | Putting futex in `sync.rs` (that module is shard-local `!Send`/`!Sync` by design; futex is cross-thread shared memory, so it belongs with the fd-less free functions next to `advise_memory`); WAITV in this batch (needs a `futex_waitv` array owner in the pending op — deferred). | VM both legs pass pin `test_async_file_futex_wait_wake_roundtrip`; bare-builder probe measured res=0 on the same kernel, which pinned the pin's own EINVAL to `u64::MAX` mask on a U32 futex. Host `test_io` 79/79, `just fast` 0, audit 0. | Revisit WAITV when a caller needs multi-futex waits; the pending op then owns a boxed `[futex_waitv]` array. |
| 2026-12-13 | FUTEX_WAITV | `Op::FutexWaitV{entries: Vec<FutexWaitVEntry>}` (backend-neutral triples) + `fs::futex_waitv`; uring pending op owns a boxed transcoded `types::FutexWaitV` array; mio transcodes to `libc::futex_waitv` + `SYS_futex_waitv`. | Degrading to per-entry v1 waits (loses the atomic multi-futex wake index); retaining the caller's slice (kernel must not read caller memory after submit returns). | VM both legs pass pin `test_async_file_futex_waitv_reports_woken_index` (index 1); bare-builder probe measured res=1. Host `test_io` 80/80, `just fast` 0, audit 0. | Revisit timeout operand if a caller needs bounded vectored waits. |
| 2026-12-13 | xattr fd ops | `AsyncFile::{set_xattr,get_xattr,remove_xattr}` on the primary lease; `buf_len==0` size probe returns a required-length zero-filled vector on both backends. | Path-form xattrs (the fd form matches `metadata`/`statx` and needs no path lifetime); a removexattr opcode on the ring backend (none exists in io-uring 0.7/kernel 7.2 — submit refuses with `Unsupported` instead of faking removal). | VM both legs pass pin `test_async_file_xattr_roundtrip`; C probes measured tmpfs xattr support, ENODATA=61 on absent keys, and NULL-probe size reporting. Host `test_io` 81/81, `just fast` 0, audit 0. | Revisit removexattr on the ring when the kernel gains `IORING_OP_FREMOVEXATTR`; listxattr waits for a caller. |
| 2026-12-13 | openat2 resolver opens | `AsyncFile::open_at2(path, OpenHow)` with `RESOLVE_*` constants; `OpaqueHow` mirrors ride the pending op (boxed `types::OpenHow` on the ring, zeroed `libc::open_how` transcode on the thread pool). | A flags-plus-resolve integer API (loses the mode/resolve distinction); reusing `Op::OpenAt` with a widened flags field (openat2's flags are validated differently: unknown bits are `EINVAL`, and `resolve` changes path-walk semantics entirely). | VM C probes: syscall 437, `RESOLVE_NO_SYMLINKS` on a symlink exits `ELOOP(40)`, plain resolve-0 opens succeed; VM both legs pass pin `test_async_file_open_at2_resolve_guards` (ELOOP + read-through). Host `test_io` 82/82, `just fast` 0, audit 0. (One `just fast` run failed at `--lib` under concurrent-compile contention and passed on immediate rerun — no test named, recorded here rather than silently.) | A dirfd-relative `open_at2_from` form when a caller-owned anchor descriptor API lands. |
| 2026-12-13 | async pipe creation + PollRemove rejection | `AsyncFile::pipe()` via `Op::Pipe` (pending-op-owned two-fd array; forced `O_NONBLOCK|O_CLOEXEC`). PollRemove gets no public op: existing `cancel(token)` already retires PollAdd on both backends. | Stream-shaped pipe ends on AsyncFile (the type is positioned-I/O; a stream API is a separate design); a PollRemove public op (packed user_data is slab-internal identity, and AsyncCancel already reaches the same terminal-reclaim path). | VM probes measured: `IORING_OP_PIPE res=0` with both fds written; PollRemove res 0 / absent `-2 ENOENT` / cancelled poll `-125 ECANCELED`. VM both legs pass `test_async_file_pipe_round_trip` (splice-chain verification). Host `test_io` 83/83, `just fast` 0, audit 0. | Stream pipe ends when a stream-file API is designed; PollRemove revisit if a backend-internal cancel fast path measurably beats AsyncCancel for multishot polls. |
| 2026-12-13 | listxattr enumeration | `AsyncFile::list_xattr(buf_len)` on `Op::ListXattr`; ring refuses at submit `Unsupported` (no listxattr opcode), epoll performs real `flistxattr`; `buf_len == 0` size probe returns zero-filled required-length vector. | A path-based `llistxattr` variant (no caller); lsxattr-style permission semantics beyond raw errno passthrough. | VM probe measured probe=21, names enumerated, small buffer `ERANGE=34`. VM both legs pass `test_async_file_list_xattr_enumerates_names`; host `test_io` 84/84, `just fast` 0, audit 0. | Path-based listxattr if a caller appears; ring-side listxattr when a kernel opcode exists. |
| 2026-12-13 | path-form xattrs | `fs::set_xattr_at`/`get_xattr_at` via `Op::SetXattrAt`/`GetXattrAt`, reusing the fd-form terminals (`SetXattr`/`GetXattr`); fd-less pending-op-owned path bytes (UnlinkAt rule). | `lsetxattr`/`lgetxattr` no-follow variants (no caller); a path `listxattr` (no caller; would follow on the link name). | VM C probe (kernel 7.2.12-orbstack): set rc=0, get n=3 val=abc, probe0 n=3, missing attr errno=61 ENODATA, missing path errno=2 ENOENT, small buf errno=34 ERANGE, set-through-symlink lands on target (lgetxattr on link=61). io-uring 0.7.15 builder measured: `SetXattr::new(name,value,path,len).flags(i32)` writes addr=name, off=value, addr3=path, len=len, xattr_flags=flags (opcode.rs:1540); `GetXattr::new(name,value,path,len)` xattr_flags=0 (:1514) — matches /usr/include/linux/io_uring.h sqe layout. VM both legs pass `test_async_file_path_xattr_round_trip`; host `test_io` 85/85, `just fast` 0, audit 0. | No-follow (`l*`) variants if a caller appears; path listxattr with the same follow rule. |
| 2026-12-13 | kernel timeout (plain only) + linked/remove rejection | `fs::kernel_timeout(duration)` via `Op::KernelTimeout`/`CompletionKind::KernelTimeout`: fd-less, boxed `Timespec` in the pending op, expiry surfaces as the `ETIME` error arm on both backends (epoll sleeps on the thread pool). `LINK_TIMEOUT` and `TIMEOUT_REMOVE` deliberately get no public op. | A chained-submit linked op (the submit path is one-SQE-per-op today) and a packed-user_data remove op (slab-internal identity) — both would duplicate the existing `timer::timeout` + `cancel(token)` timed-cancel contract. | VM C probes (kernel 7.2.12-orbstack): plain 50ms timeout `-ETIME` at t=53ms; multishot 30ms ticked 8x in 200ms (all `-ETIME`, MORE set); `TIMEOUT_REMOVE` remover res 0 / removed `-ECANCELED`; linked read+link-timeout first-wins (timeout-first: read `-ECANCELED` at 80ms; read-first: read res=3 at 103ms, timeout `-ECANCELED`). VM both legs pass `test_async_file_kernel_timeout_fires_and_linked_read_cancels`; host `test_io` 86/86, `just fast` 0, audit 0. | `LINK_TIMEOUT` if a chained-submit shape lands; `TIMEOUT_REMOVE` if a public long-lived timeout arm ever needs removal. |
| 2026-12-13 | EPOLL_CTL rejection (no public op) + SENDMSG_ZC/READ_MULTISHOT coverage audit | `IORING_OP_EPOLL_CTL` gets no public op: `Op::PollAdd` + `arm_readiness`/`ReadinessArm` already provide the readiness-registration promise on both backends, and an epfd-owning surface would require a new shard-affine ownership model with no caller. Coverage audit: `SENDMSG_ZC` is already plumbed (`Op::SendZc`, probe-gated 6.0+, TCP write path branch) and `READ_MULTISHOT` already rides as the `IORING_RECV_MULTISHOT` flag on `Op::RecvMultishot` with the provided-buffer ring — both 'missing' bullets were stale, now corrected to their real status (offload-shaped wins remain design-only per the NIC section). | An epfd-owning `EpollCtl` op (duplicates PollAdd; invents epfd ownership); standalone READ_MULTISHOT/SENDMSG_ZC opcode rows (already covered; would be duplicate surface). | Code audit: `PollAdd` + `arm_readiness` present on both backends (mio `registry().register` :2977, ring `poll_add` uring.rs:653); `Op::SendZc` + probe gate present (:865, :3289); `Op::RecvMultishot` + buf-ring present (:908-1062). No new code. | EpollCtl revisit if an external epfd-owning caller appears; SENDMSG_ZC/READ_MULTISHOT perf promotion stays gated on same-host metal A/B. |
| 2026-12-13 | Formal-model batches + VM bench baseline (no prod change) | TimerWheel virtual-time differential (Tier-1, mutation-verified) and Timeout poll-precedence exhaustive model (Tier-3, mutations caught by name T1/T2) committed test-only. VM same-host bench baseline generated at 9b02d1f (306,980 req/s, p99 204µs); immediate rerun drifted (262,105 req/s, p99 16ms) and the compare verdict correctly failed — recorded as-is, no rerun-until-green (MUST NOT #9). | Treating VM p99 as a ±10% gate signal (instrument is ±40%-class in this environment); any perf claim from VM data. | Measured runs above (summary.csv + compare JSON outputs); model mutation exit 101 → revert green; stateright 11/11. | Metal same-host A/B for any throughput claim; bench-smoke stays gated on an explicit same-host baseline per contract. |
| 2026-12-14 | Fixed-fd install gets its public surface; the fixed-file table gets a production-linked differential and a formal model; stale code/docs pruned | Add `AsyncFile::install_fd(no_cloexec)` over the existing `Op::FixedFdInstall` (opt-in `MINISS_URING_FIXED_FILES` + Linux 6.8+, `Unsupported` otherwise). Correct the mio refusal kind from `Other` to `Unsupported` so the documented mapping table is true. Add the Tier-1 differential `fixed_file_table_matches_slot_oracle` (64 sequences, real `FixedFileTable` vs an independent slot oracle) and the Tier-3 Stateright `ResourceTableModel` (mutations R1/R2/R3 caught by name). Delete unused `IoToken::next_from`, drop the stale `dead_code` allowance on `IoToken::generation`, and correct the backlog's “setup flags not wired” / FIXED_FD_INSTALL rows. | Mass-deleting contract pins or unit tests to shorten the loop (measured: `cargo test --lib` is a ~4.6 s rebuild with ~0.4 s in-test, so deletion buys little and MUST #10 requires a named pin per public promise); a portable reimplementation of the Linux ring/buf-ring as “simulation” (independent model, not production evidence — the `just loom` rule); a `dup`-based fallback that hides the capability gap; any perf claim from a Forge backend or from `bench-smoke`. | Host: `cargo test --lib fixed_file` 8/8 (0.04 s), filtered `test_io` public pin green after the mio kind fix, Stateright 15/15 (new model + three mutations), `just fast` green (231 lib + 16 models), `cargo clippy --lib -- -D warnings` clean, `cargo fmt` clean. VM (kernel 7.2.12-orbstack, io_uring): fixed-file filter 9/9 incl. the registered-table read, `fixed_fd_install_delivers_a_readable_fresh_descriptor` 1/1, public refusal pin 1/1. | A caller needs the installed fd on readiness backends (then `dup` becomes a first-class method, not a doc note); the ring gains direct descriptors (`IORING_FILE_INDEX_ALLOC`), which changes the completion value from `OwnedFd` to an index; or the differential model's oracle needs a fourth operation shape (e.g. rollback-with-live-refs) added to the action set. |
| 2026-12-14 | Signal-driven graceful shutdown reaches the runtime and drains before stopping workers | Replace the `sigwait` handler (signals blocked only in its own thread, so the kernel handed `SIGTERM` to an unblocked thread and the default action won) with a process-wide `sigaction` that does one async-signal-safe `write` into a close-on-exec wake pipe; a `miniss-signal` thread runs (1) the embedder drain hook on its own thread, bounded by the caller's window, (2) the runtime's existing `begin_shutdown_with_timeout` stop, (3) disposition restore + pipe close. New `MultiCoreRuntime::install_graceful_signal_handler(Arc<Self>, drain_timeout, drain)`, `wait_for_shutdown`/`wait_for_shutdown_with_timeout` (control-plane `parking_lot` condvar notified by `CoreExitGuard`); the uncalled, unreachable `install_signal_handler` is deleted. | Blocking the three signals process-wide and keeping `sigwait` (it silently disables Ctrl-C for embedders that never install a handler); reimplementing the worker stop inside the signal path (flags without escalation let a never-finishing shard task ignore `SIGTERM`); a second shutdown grace constant (`SHUTDOWN_JOIN_TIMEOUT` already bounds the escalation); polling the exit flags in `wait_for_shutdown` instead of a condvar wake. | Probe before the fix: `kill(getpid(), SIGTERM)` after `install_signal_handler()` exited 143 for 1 and 2 cores (default action, handler never ran). After: `tests/signal_shutdown.rs` sends a real `SIGTERM`, sees shard tickers advance inside the drain hook, and observes the workers stop inside the bound; the wedged-hook phase terminates without waiting for the hook. Mutation (stop before drain) fails the pin by name. Architecture audit (MUST #8): new state is control-plane only — one `parking_lot::Mutex`+`Condvar` pair per runtime, one atomic write-fd, one flag per install; no lock, atomic, runtime creation, blocking call or cross-core send was added to any shard hot path (the stop reuses the existing bounded shutdown path). | Revisit if embedders must coexist with their own signal handlers, or if a shutdown grace distinct from `SHUTDOWN_JOIN_TIMEOUT` is proven necessary. |
| 2026-12-25 | Readiness-backend parking ops get their own thread pool | `Op::FutexWait`/`FutexWaitV`, `Op::WaitId` and `Op::KernelTimeout` run on a new shard-local `parking_pool` (`MioBackend`, constructed in `new()`, sized `max(2, cpus)`), separate from the short file-I/O `thread_pool` (`max(2, cpus/4)`). Those four ops may block indefinitely (a futex wait can never return on its own; `kernel_timeout` lasts its whole duration; `waitid` until the child exits), so parking them on the file pool let a few waits starve every file op on that shard. | Making the file pool bigger (starves again at a larger N, still head-of-line blocking); spawning a thread per parking op (unbounded threads, thread creation in request handling — MUST #2); a backend timer wheel for `kernel_timeout` (real but a much larger mechanism, and it fixes only 1 of the 4 ops). | Pin `test_epoll_parking_ops_do_not_starve_file_io` (VM epoll): `max(16, 4*cpus)` blocked futex waits, then a file write+read inside a 2 s bound — green with the split pool, FAILS by name at 2.02 s (`probe missed its 2 s bound`) when `FutexWait` is moved back to `thread_pool` (mutation run 2026-12-25); same test green on the io_uring leg (the ring parks no thread). Architecture audit (MUST #8): construction-time pool only (`MioBackend::new`), shard-local like `thread_pool`, no locks/atomics/channels/cross-core traffic added to any path; clippy+fmt clean, full regular suite green on macOS and on both VM backends. | Revisit if parking-pool threads must become lazily sized per workload, or if `kernel_timeout` moves to a backend timer (then only the futex/waitid ops keep a parking pool). |
| 2026-12-25 | Branch review fixes: `HttpServer` is a public promise, so it gets an export and a pin; the WIP branch is made gate-clean | Export `HttpServer`/`HttpServerHandle` from `lib.rs` (they were documented with a pin name but unreachable), add `http_server_serves_and_drains_inflight_requests` (`test_net::integration_http::hyper_compat`, 2 shards, `!Send` `Rc<Cell<_>>` factory, port-0 resolution, and a drain lower bound so a non-waiting `shutdown_with_timeout` fails it), and rewrite `examples/http_kv_service.rs` on the facade (it hand-rolled the accept loop and created its KV map per **connection**, so `/kv` writes were invisible to other connections; its `env_usize` was dead code). Also fixed the branch's gate blockers: `unused_mut` at `src/http.rs:968` (a hard error under `#![deny(warnings)]` on the 1.99 stable Forge compiles with), `cargo fmt`, the never-looping `#[cfg]`-in-loop models in `tests/async_file_tests.rs` (Linux-only bodies moved out of the loop), 7 `manual_async_fn` pins, and the `sigterm_drains_before_workers_stop` doc references that named no real test. | Leaving the facade unexported and its pin name dangling (MUST #10 rejects a promise that cannot be pinned); keeping the example's per-connection state (it documents the wrong ownership model); `#[allow]`-ing the clippy findings instead of reshaping the tests. | Mutation: with `drain_started_cores` replaced by `true`, the new pin FAILS at `waited 4µs` with the message "returned before the in-flight request finished"; restored, green. Example smoke: `PUT`/`GET`/`/stats`, then `SIGTERM` mid-`/slow` → slow request completes, `drained in-flight connections`, exit 0. `cargo fmt --check`, `cargo clippy --all-targets -D warnings`, `cargo test --doc` (20/20 incl. the new `HttpServer` doctest), macOS regular suite 25/25 targets, VM io_uring+epoll 25/25 targets each. | Revisit if `HttpServer` grows an HTTP/2 (h2c) mode — then the pin must cover both protocols; or if the drain-bound assertion needs to become backend-specific. |
| 2026-12-25 | epoll `kernel_timeout` becomes a backend deadline, not a sleeping thread | `Op::KernelTimeout` on the readiness backend (`src/io/mio_poll.rs`) records `(deadline, slot, token)` in a shard-local `io_timers` list and occupies its pending-op slot; the shard's own `park` wait is shortened to the nearest deadline and `deliver_expired_io_timers` (run from `park`/`drain_completions`) delivers the `ETIME` error completion and recycles the slot; `cancel` removes the timer entry with the slot. The parking-pool sleep bridge is deleted for Linux (non-Linux still completes `Unsupported`). | Keeping `thread::sleep` on the parking pool (each timeout holds a thread for its whole duration; a handful of long timeouts exhausts the pool); a separate timer thread or wheel in the backend (new thread + waker, and the shard already parks on a poll timeout); mapping the op onto `timer::sleep` (different promise: the op is the kernel completion shape). | New pin `test_async_file_kernel_timeout_does_not_need_a_parking_thread` (VM, both backends): every parking thread blocked on a futex word, `kernel_timeout(50ms)` still resolves `ETIME` in <1 s; with the sleep bridge restored the pin FAILS at 1.12 s (mutation run 2026-12-25). Existing pin `test_async_file_kernel_timeout_fires_and_linked_read_cancels` still green (VM epoll+io_uring). Architecture audit (MUST #8): shard-local `UnsafeCell<Vec<..>>` + `Cell` only (same discipline as the existing pending-op tables), no new threads/locks/atomics/channels/cross-core traffic; the op is now counted in the pending-op ledger instead of `blocking_operations`. | Revisit if the deadline list needs ordering (currently a linear min-scan at park; fine while timer-op counts are small) or if a multishot timeout arm ever lands. |
| 2026-12-25 | `HttpServer` gains h2c (`http2()`) and TLS (`tls()`), both through one `HttpIo` transport | `HttpServer::http2()` serves HTTP/2 cleartext with prior knowledge using the gRPC server's `configured_grpc_builder` (now generic over the executor) plus a new `MinissLocalHyperExecutor::scoped` (the `!Send` twin of `MinissHyperExecutor::scoped`, so a shard-local `Rc<Cell<_>>` service works over h2), `gate_http2_handshake` + handshake deadline (findings #70). `#[cfg(feature = "tls")] HttpServer::tls(Arc<rustls::ServerConfig>)` wraps each accepted stream in the new `tls::TlsServerStream` inside the connection task, bounded by a 5 s handshake window (never on the accept loop). `HttpIo` (Plain/TLS enum) implements futures AsyncRead/Write + hyper::rt::Read/Write once so both protocols share one accept loop. | Auto-detecting h2c by peeking the preface (needs a sniffing wrapper and a second decision point); a tokio-rustls adapter dependency in the HTTP layer (the crate's own `TlsStream` twin does it with the existing `tokio_rustls` + `tokio_util::compat` seam); requiring `Send` services for h2 (would break the facade's shard-local-state promise). | Pins `http_server_http2_serves_and_drains_inflight_requests` and `http_server_tls_serves_and_drains_inflight_requests` (`test_net::integration_http::hyper_compat`, feature `tls` for the second): `!Send` `Rc<Cell<_>>` service, 200 ms slow handler, drain lower bound (`waited >= 150ms`). Mutations (2026-12-25): `http2()` made a no-op → h2 pin FAILS at handshake (0.02 s); `tls()` made a no-op → TLS pin FAILS (`InvalidContentType`, 0.04 s). Architecture audit (MUST #8): per-connection work stays on the accepting shard via `spawn_local`; the scoped executor adds only a `watch` pair per connection (same shape as the gRPC server); no new shared state, locks, atomics, runtime creation, blocking calls or cross-core traffic; TLS handshake is async on the shard. | Revisit if HTTP/2 needs ALPN/auto-detection (then a sniffing `HttpIo` variant and a multi-protocol dispatcher), or if TLS needs per-shard hot reload (`Arc<ServerConfig>` swap). |
| 2026-12-25 | Per-shard HTTP-server and kernel-timeout counters ride the existing SPMR slot | New shard-local thread-local counter modules: `http::stats` (`connections_accepted`, `connections_drained`, `connections_active`, written by the accept-loop connection tasks on the owning shard) and `io::stats` (`kernel_timeouts_fired`, written by the epoll deadline queue and the io_uring TIMEOUT decode arm). Folded into `CoreMetricsSnapshot` at the existing publication boundary like `quic::stats`; exposed as Prometheus series `miniss_http_connections_accepted_total`, `miniss_http_connections_drained_total`, `miniss_http_connections_active` (gauge, merge max), `miniss_io_kernel_timeouts_fired_total`, with the `SERIES`/snapshot sync test extended exhaustively. | Global atomics incremented per request/accept (MUST #6 forbids); scraping the accept loop from the control plane (would need control messages per scrape); counting requests in the runtime (the handler is user code; runtime only sees connections). | Pin `http_server_and_kernel_timeout_counters_reach_the_metrics_slot` (`test_runtime`): keep-alive request, graceful shutdown closes it, probe task per shard proves the publication turn, then `metrics_view()` shows accepted=1, drained=1, active=0 and (Linux) `io_kernel_timeouts_fired=1` for a 10 ms `kernel_timeout` on shard 0; macOS leg passes too (connection counters). `metrics::tests::snapshot_fields_and_series_stay_in_sync` still exhaustive (11 → 15 series). Architecture audit (MUST #8): shard-local `Cell` thread-locals only (MUST #3 pattern), folded on the owner thread at the loop boundary (MUST #6), no locks, atomics, or cross-core traffic added. | Revisit if HTTP request-level metrics (status, latency) are needed — that requires a service wrapper, not a runtime counter; or if per-shard counters must survive across runtimes (currently fresh worker threads, like quic). |
| 2026-12-25 | Promote `DEFER_TASKRUN` + `SINGLE_ISSUER` to the io_uring `auto` defaults | `UringFeature::default_on` = `DeferTaskrun \| SingleIssuer`; `COOP_TASKRUN` (the exclusive alternative) returns to opt-in. Resolver `Requires` rule: an auto-enabled dependant yields (recorded) to an explicit `off` on its prerequisite, so `MINISS_URING_SINGLE_ISSUER=off` stays a valid request; explicit on+off still errors. `UringBackend`'s plain-ring retry ladder keys on "no taskrun knob was explicit `on`" instead of the old COOP-only guard. `do_flush` submits with GETEVENTS (`min_complete = 0`) when DEFER_TASKRUN is resolved: a busy shard that never parks would otherwise never run the kernel's deferred local work (poll-cancel completions, multishot retries) — found by `readiness_guard_cross_thread` under the new default and closed in the 2026-12-25 busy-shard finding. Two multishot tests fixed while landing this: loops now accumulate `queued_results` (which pops) across drain rounds with a bounded wait, and ring-exhaustion writes 64-byte chunks (= buffer size) so exhaustion is timing-independent (eBPF evidence: finding 2026-12-25, fixed). | Promoting `MULTISHOT_RECV` on a neutral delta (+0.3% rps); changing tests to hide the DEFER path (the original hang was the test's discarded pop, not a kernel fault). | Same-boot VM interleaved A/B (kernel 7.2.12-orbstack, 2 workers, 64 conn, 5 s × 3 order-swapped rounds, `bench/results/uring-flags-2026-12-25/summary.csv`): default 391.0k rps mean / p50 0.097 ms vs `MINISS_URING_DEFER_TASKRUN=1 MINISS_URING_SINGLE_ISSUER=1` 440.6k rps (**+12.7%**) / p50 0.080 ms, every paired round ahead; `MULTISHOT_RECV` 392.1k (+0.3%). Root cause of the initial "hang" settled with eBPF kprobe timeline (`scripts/ebpf/io_uring_completion_timeline.bt`; logs `bench/results/uring-flags-2026-12-25/ebpf-*.log`): kernel posts both CQEs (aux via `io_fill_cqe_aux`, terminal via `io_run_local_work → io_poll_task_func → io_req_task_complete`); old test loops lost the first round's popped result. VM lib suite 258/258 under the promoted default; new pins `defer_taskrun_multishot_recv_delivers_both_cqes_across_drain_rounds` (fails by name when the EOF marker is dropped, mutation 2026-12-25) and `defer_taskrun_flush_runs_deferred_local_work_without_park` (fails at 2.01 s bounded when the flush loses GETEVENTS, mutation 2026-12-25; `readiness_guard_cross_thread` fails the same way). Architecture audit (MUST #8): default flag + construction-only resolver/fallback change; no state, threads, locks, atomics, or cross-core traffic added. | Demote if a same-host metal A/B shows a regression or a workload regresses on the 6.12 build floor; revisit `MULTISHOT_RECV`/fixed files/buffers only with a quieter tail-latency instrument. |
| 2026-12-26 | Clear the 2026-11-08 emergent-audit list (3 closed, 1 retained) and verify the promoted io_uring defaults' idle/tail behaviour | `CoreMessage::CancelIoToken` closed (already wired: `ArmOwner::release` posts it in `src/io/readiness.rs`, consumed in `multicore.rs`, pinned by `readiness_guard_cross_thread`); `ShardConcurrencyLimitLayer::unlimited()` closed (`max: Option<usize>`, `None` = unlimited, `usize::MAX` sentinel gone); per-core triple wake registered as one concept: `CoreHandle::wake()` is the single call (message push → `thread::unpark()` → gated `CoreWakeup::notify()`: `WorkerSleepGate` + eventfd on Linux, interrupt closure elsewhere), `MultiCoreRuntime::notify_core` is the runtime-handle entry of the same concept, `CoreWakeup`'s docs register the three signals and their order; `IoRetirementMailbox` retained (open) per the 2026-11-07 row until a unified OwnerMailbox exists. AGENTS.md audit list rewritten with these dispositions. | Merging `IoRetirementMailbox` into a new OwnerMailbox now (no unified mechanism exists yet; larger than this cleanup); removing the `thread::unpark()` half (not proven removable; kept inside the one registered wake call); touching any wake ordering (behaviour is unchanged — `post`/`retire_io_token` call the extracted helper). | `grep` shows the CancelIoToken producer at `src/io/readiness.rs:271` and tests `readiness_guard_cross_thread::*` passing; `ShardConcurrencyLimitLayer::unlimited()` constructs `max: None`; `CoreHandle::wake` is byte-identical in effect to the two inline call sites; full gates green (see verification row below). Idle/tail re-check of the DEFER_TASKRUN + SINGLE_ISSUER defaults (Kimi-K3 advisor follow-up): VM `http_echo --cores 2`, 0 traffic → idle CPU 2.0% of one core over 2 s (COOP baseline 2.5%) — no GETEVENTS busy-loop; interleaved 3×5 s wrk A/B (64 conn, 2 threads, `bench/results/defer-verify-2026-12-26/summary.csv`): new default mean 283.3k rps / p50 95–101 µs vs COOP baseline 248.2k (+14.1%) / p50 108–136 µs; p99 default 3.49/4.62/8.15 ms vs COOP 5.00/40.5/230 ms (VM tail noisy, no regression in 2/3 rounds). Architecture audit (MUST #8): helper extraction + docs only; no new state, locks, atomics, threads or cross-core traffic. | Re-open `IoRetirementMailbox` when the unified OwnerMailbox lands; revisit the idle CPU floor if a 2% idle cost matters on an idle box; tail claims stay VM-only until a metal A/B. |
| 2026-12-26 | Close the last two open findings (#41, `drop_with_accept_in_flight`), pin HTTP/2-over-TLS, and finish the opt-in io_uring knob A/B | `tests/quic_tests.rs::dropping_owner_socket_drains_pending_receive` now gives the task the socket's sole `Arc` (the libtest `clone` + outer `drop` that raced the worker's drop is gone), so the last drop is always on the owner shard and the owner-drop path is pinned deterministically; `tasks/epoll-pending-op-not-drained.yaml` residual paragraph closed per its overturn condition. `quic_shutdown_props::drop_with_accept_in_flight_publishes_timed_out` gets its disposition: the deterministic probe (client `DropInboundRuntime` discards all inbound so the accept stays in flight by construction; close only after the tracked receipt) passes on both VM legs (io_uring 4.08 s, epoll 4.07 s, both publish `TimedOut`). `HttpServer::http2().tls(config)` combination pinned by `http_server_tls_http2_serves_and_drains_inflight_requests` (h2 over TLS, ALPN `h2`; slow in-flight stream + drain lower bound) and added to the `tls()` semantics table. Remaining opt-in knobs measured (VM interleaved 3×5 s, 64 conn): `FIXED_FILES` −17.0% mean rps, `FIXED_BUFFERS` −11.1% vs default 311.8k — neither promoted. | Per-shard cancel mailbox in the epoll drain (test construction was the race; the task card already rejected the design for a test-only assumption); promoting fixed files/buffers on a regression; a separate h2-over-TLS pin test that reuses the http2/TLS helpers instead of duplicating the facade logic. | VM runs: `quic_tests::dropping_owner_socket_drains_pending_receive` ok 0.01 s on io_uring and epoll; `drop_with_accept_in_flight_publishes_timed_out` ok 4.08 s / 4.07 s; `http_server_tls_http2_…` ok with `--features tls`; knob A/B in `bench/results/fixed-knobs-2026-12-26/summary.csv` (r1 default 319.9k, fixed_files 197.5k, fixed_buffers 252.1k; r2 299.4k/269.6k/262.6k; r3 316.2k/309.7k/316.4k; no server errors/fallbacks). Architecture audit (MUST #8): test/doc changes and one pinned combination only; no runtime state, locks, atomics, threads or cross-core traffic added. | Revisit the remaining knobs only with a quieter tail instrument; `quinn_and_h3_quinn_run_on_miniss` stays open pending a deterministic probe. |
| 2026-12-27 | `poll_writable` samples write readiness synchronously on the non-macOS poller; the quinn_h3 flake is a handshake-flight/rebind race (findings 2026-12-13) | `MinissUdpPoller::poll_writable`'s non-macOS branch runs a zero-timeout `poll(POLLOUT)` before arming its `ReadinessArm`: a writable UDP socket returns `Ready(Ok(()))` immediately and only a genuinely blocked socket arms the arm (arm path unchanged). Mechanism isolated per MUST NOT #9: a freshly armed `ReadinessArm` cannot complete inside the same call (its CQE is only delivered by the event loop's next drain), so the first `poll_writable` of a fresh poller returned `Pending`, quinn's `drive_transmit` buffered the client's handshake-completing flight (`buffered_transmit`) while `forward_app_events` in the same poll woke `connect()`, and the test's immediate `Endpoint::rebind` (new local port, `ConnectionEvent::Rebind`) flushed that flight from the new source port; the still-handshaking peer discards packets from an unexpected remote address (quinn-proto `handle_packet`) so the server's `incoming.await` and the client's `recv_response` hang to the 4.5 s bound. New pin `tests/quic_tests.rs::first_poll_writable_on_a_writable_socket_is_ready`. | Waiting for the server handshake in the test before `rebind` (papers over the runtime window instead of closing it); returning `Ready` unconditionally (a WouldBlock send makes quinn re-poll in a loop -> spin); a per-send userspace 'assume writable until WouldBlock' flag (hot-path state for the same result); raising the stage/timeout bound (MUST NOT #9 forbids). | Mutation: deleting the sync sample makes the new pin fail by name in a single 0.02 s run (measured); end-to-end the previously flaky test is 300/300 on VM io_uring (default DEFER_TASKRUN+SINGLE_ISSUER), 100/100 on VM epoll and passes on macOS/kqueue, against 3/50 and 1/117 single-run loops before the fix (stage probe named `client h3 recv_response` / `server handshake`); gdb showed both runtime threads parked with no pending CQE (logical deadlock, not a lost wakeup); a `try_send`-instrumented failing run shows the 1200-byte client Finished leaving from the rebound port (passing runs: old port, rebind after). `quic_tests::` 4/4 on both VM legs and macOS. Architecture audit (MUST #8): one non-blocking `poll(2)` on the send-readiness path, replacing an arming round trip in the common case; no state, lock, atomic, thread, runtime or cross-core traffic added; no new concepts (the macOS branch already used the same zero-timeout poll shape). | Revisit if a same-host QUIC benchmark shows the extra `poll(2)` per transmit (then sample only after a WouldBlock and cache 'writable' per poller); if quinn later exposes a handshake-confirmed signal the test could also order `rebind` after it, but the poller fast path stays (a latency win on its own). |
| 2026-12-27 | Deterministic simulator lands (VOPR-style virtual-time kernel, fault injection, journal replay/shrink) | New `rust_miniss::sim` (`src/sim/{mod,kernel,rng}.rs`) drives the production single-shard event loop (`CpuCore::run_one_turn`: task arena, ready/owner queues, wakers, `IoFuture`/`ReadinessArm`, timer wheel, `ResourceLedger`) on a microsecond virtual clock against a simulated kernel: synthetic bounded pipes with FIFO waiters (EOF/`EPIPE`, backpressure, partial I/O), ops `Nop`/`Close`/`KernelTimeout`/`ReadRent`/`WriteRent`/`WriteStatic`/`PollAdd`, both backend protocols (`Completion` publishes terminal `ECANCELED`; `Readiness` retires synchronously), faults (`latency_us`, `max_io_chunk`, `reject_submit_pct`, `io_error_pct`, `short_io_pct`, `shuffle_ready`), and a self-contained xoshiro256**/splitmix64 `DecisionSource` that records/replays every draw (no `rand`, no new dependency). Production seams: `src/clock.rs` (`clock::now()` in `SleepFuture`/`Interval`/`TimerWheel`, identical to `Instant::now()` without a guard; `VirtualClockGuard` installed per simulated turn and around core construction so the wheel anchors to the virtual origin) and three `pub(crate)` simulator-only `CpuCore` methods (`new_for_sim`, `sim_spawn_local`, `sim_termination_snapshot`). Oracles at every turn boundary: workload `SimContext::fail(tag)` → `SimFailure::Oracle`; kernel accounting (`submitted == terminal_delivered + live_ops`, completion/readiness accounting, ledger live/acquire/release, pipe byte accounting) → `Invariant`; no tasks but non-zero production `CoreTerminationSnapshot` → `Residue`; tasks remain with no ready work/timer/timed event/inbox message → `Stuck` (lost wakeup, never a hang); step budget → `BudgetExhausted`. `SimReport::decisions` replays exactly; `Simulator::shrink` deletes journal chunks while the same `SimFailure` reproduces (bounded 512 replays; shortened journals may complete from the seeded stream and replay idempotently). `just sim` + Tier-2 mapping leg; `docs/SIMULATOR.md`; task card `tasks/deterministic-simulator.yaml`; README/README_CN links. | Reusing `SimulatedLoopDriver` (it is a synthetic completion-count stub for loop unit tests, not a kernel model); `rand::StdRng` (seed→stream stability is part of the determinism contract); a new dependency; building a database-style state-machine simulator or replacing `tests/common/quic_sim` (separate layers); adding threads/atomics/locks to production (`CpuCore` stays single-threaded, workload state is `Rc<RefCell>`); panics as oracle failures (production `CpuCore` isolates task panics, so oracle failures are `'static` tags delivered as values for shrink comparison). | `cargo test --test deterministic_sim -- --test-threads=1`: 11/11 green (~1.1 s) — golden trace digest `0x49526f7afecf06cd` stable across processes for seed 7 + adversarial faults, 16 seeds × both protocols quiescent with exact/prefix-safe byte integrity and rejection/error/short faults all firing, cancel pins on both protocols, readiness-arm completion/drop, virtual timer/`KernelTimeout` deadlines, stuck and residue oracles, shrink reduction + replay idempotence, 100% fault counter pins; `cargo test --lib sim::rng` 3/3 in Tier 1; `cargo test --doc -- sim` 1/1; `just fast` green; `just check` green (fmt, clippy default, all-features check, backend compile matrix, full regular suite, docs-audit); clippy `--all-features` clean; unsafe-audit CLEAN; arch-audit rc=0 (no new locks/atomics/runtime creation; unsafe blocks documented); VM Linux (kernel 7.2.12-orbstack-00394-gbecdd6130068) `cargo test --test deterministic_sim -- --test-threads=1` 11/11 on the io_uring leg (fused `drain_completions_fused` path, 1.31 s) and 11/11 on the epoll leg (`MINISS_IO_BACKEND=epoll`, non-fused path, 2.02 s), golden digest identical to macOS (cross-platform determinism). Architecture audit (MUST #8): timer-path clock indirection (`Option<Instant>` thread-local; no behaviour change without a guard), three crate-private simulator seams, and a single-threaded test-only module; no production shared state, locks, atomics, runtime creation, blocking calls, or cross-core traffic added. | Revisit when multi-shard/cross-core simulation is needed (add the explicit shard dispatcher model), when more ops are modelled (files, accept/connect, multishot, fixed buffers), or if a protocol layer wants to sit on top (compose with the QUIC `AsyncUdpSocket` seam); golden digest updates are deliberate only. |
| 2026-12-27 | Fatal accept now has a public seam and a failing pin: `AsyncTcpListener::from_std` + `MinissGrpcServer::serve_with_listeners` close findings #61 | Add `AsyncTcpListener::from_std(std::net::TcpListener)` (adopts a caller-bound listening socket; sets `O_NONBLOCK`; issues no bind/listen) and `MinissGrpcServer::serve_with_listeners(listeners, factory)` (one caller-provided listener per core; `serve` refactored onto the shared `serve_inner`, not copied). The pin injects the fatal error through the OS: a socket that is `bind(2)`-ed but never `listen(2)`-ed makes `accept(2)` return `EINVAL` (observed 22 on Linux and macOS), which the gRPC accept loop treats as fatal. Pin `tests/grpc_engine_matrix.rs::fatal_accept_error_on_one_shard_stops_the_siblings`: 2 cores, shard 1 fails every accept, shard 0 healthy and idle, no shutdown signal — `handle.wait_stopped()` must complete inside a 5 s bound (the done watch closes only when every DoneGuard drops), then `shutdown_with_timeout(1 s)` returns true. Both new APIs carry semantics mapping tables; the from_std row is pinned by `tests/tokio_io_native.rs::tcp_listener_from_std_adopts_a_bound_socket`. | A `#[cfg(test)]`-style backdoor or a fault-injection hook on `MinissGrpcServer` (sneaky test-only concept); a trait abstraction over listeners with boxed futures (more API than needed for the seam); only documenting the sibling-stop as best-effort and leaving it unpinned; treating EINVAL as transient (would busy-loop). | Mutation: making `stop_tx_core.send(())` a no-op fails the new pin by name at the 5 s bound (measured 5.02 s); restored, green. Verified on macOS/kqueue, VM io_uring and VM epoll (both pins green on all three legs); VM io_uring `test_protocols` 95/95 and `clippy --all-targets -D warnings` clean; host clippy default + all-features clean, `cargo fmt --check` clean. Architecture audit (MUST #8): no state, lock, atomic, thread, runtime creation or cross-core traffic added — `serve_with_listeners` reuses the existing startup handshake/drain/watch machinery; `from_std` only sets `O_NONBLOCK` and wraps the fd in the existing `RegisteredDescriptor`. Emergent concepts (MUST NOT #10): `AsyncTcpListener::from_std` and `MinissGrpcServer::serve_with_listeners` are the sanctioned seam (no new types/channels/constants). | Revisit if an embedder needs richer listener adoption (e.g. `from_raw_fd` or per-connection options) — extend `from_std` rather than adding a parallel constructor; if `HttpServer` grows the same seam, share `serve_with_listeners`'s shape, not a second abstraction. |
| 2026-12-27 | HTTP/2 handshake-deadline evictions get a per-shard counter and Prometheus series (UX-4 residue of findings #70) | Add `http::stats::handshake_deadline_evictions` (shard-local `Cell` thread-local, incremented by `handshake_deadline_evicted()` in `HttpServer::http2()`'s deadline arm), folded at the existing SPMR publication boundary into `CoreMetricsSnapshot::http_handshake_deadline_evictions` and exported as `miniss_http_handshake_deadline_evictions_total` (Counter, merge Sum; SERIES 42 -> 43). Pin `tests/metrics_aggregation.rs::http2_handshake_deadline_evictions_reach_the_metrics_slot`: 1-core `HttpServer::http2()`, client sends 16 preface bytes (gate stays pending), reads until EOF after the deadline, probe task proves the publication boundary, scrape shows the counter and the series = 1. | A log-scraping operator path (no metric); counting in the gRPC accept loop too (separate facade, no caller asking); request-level HTTP metrics (needs a service wrapper, not a runtime counter); a control-plane scrape of the accept loop (needs control messages). | Mutation: making `handshake_deadline_evicted()` a no-op fails the new pin by name (`left: 0, right: 1`, 5.0 s); restored, green. macOS `metrics_aggregation::` 9/9 (5.7 s), lib `metrics::` 5/5 including the exhaustive `snapshot_fields_and_series_stay_in_sync` (42 -> 43) and the fold coverage count; clippy default + all-features and `cargo fmt --check` clean. Architecture audit (MUST #8): one shard-local `Cell` field on the existing `HttpShardStats` thread-local (MUST #3), folded on the owner thread at the loop boundary and published through the existing single-writer slot (MUST #6); no locks, atomics on the request path, threads, runtime creation or cross-core traffic added. Emergent concepts (MUST NOT #10): one counter + one series name, both requested by the UX-4 residue entry. | Revisit if the gRPC server's own handshake deadline needs the same counter (then share the series rather than adding a parallel one), or if per-status/per-latency HTTP metrics are wanted (service wrapper, not a runtime counter). |
| 2026-12-27 | lib test fd-table oracle becomes descriptor-number-free; findings #54 and #65 close | Replace `fcntl(raw, F_GETFD) == -1` probes with a socketpair EOF oracle (`src/io/mod.rs` test-only `test_support::{socket_pair, peer_is_closed}`): one end rides inside `CompletionKind::Accept`, and after its drop `recv(peer, MSG_DONTWAIT) == 0` proves the accepted descriptor closed. The same helper replaces the two `io::uring::tests` overflow/discard fd assertions, the only other lib tests in this class. #65 is resolved as an instance of #54: the recurring macOS `cargo test --lib` single failure was reproducibly `accepted_descriptor_closes_when_completion_is_dropped` (`left: 0, right: -1`) at 5/300 plus two 1/35 observations, caused by sibling threads recycling the fd number between drop and fcntl. | A shared fd-table mutex across fd-probing tests (cannot cover fd use outside the tests, e.g. the harness); probing a high fd number (still a number, just less likely to collide); changing the test to look the fd up via `/dev/fd` or dup tricks (platform surface); touching #63's publication hypothesis (no evidence it was involved). | Mutation: swapping `drop` for `std::mem::forget` fails the pin by name in 0.00 s (`dropping an Accept completion must close the accepted descriptor`); restored, green. macOS full parallel lib test binary 1000/1000 runs clean after the fix (before: 5/300 failed, same test name); VM io_uring `multishot_accept_cancel_discards_late_success_cqe`, `accept_burst_is_bounded_to_listener_backlog_and_overflow_closes_fd`, `accept_ownership_tests` pass, VM epoll `accept_ownership_tests` passes; `cargo fmt --check`, clippy `--all-targets -D warnings` clean. Architecture audit (MUST #8): test-only helper and documentation; no runtime state, locks, atomics, threads, runtime creation or cross-core traffic added. | Revisit if a lib test needs a descriptor-identity oracle beyond close detection (then extend `test_support` rather than reintroducing fd-number probes); #65 stays closed unless a distinct mechanism reproduces. |
| 2026-12-27 | `IoRetirementMailbox` merges into the single bounded `OwnerMailbox`; the 2026-11-08 emergent-audit list closes | Replace the shard's second channel (`IoRetirementMailbox`: `ArrayQueue<IoToken>` + reservation counter) with `OwnerMailbox`: one bounded crossbeam channel (`CROSS_CPU_CHANNEL_CAPACITY = 4096`) carrying every owner-routed `CoreMessage` — `StartTask`, `Shutdown`, `CancelTimer`, `OwnerRelease`, and I/O token retirement. `CoreMessage::CancelIoToken` gains `reserved: bool`; the pre-reserved route (`RetirementReservation` + `arm_readiness_reserved`, QUIC) claims one slot credit of the same budget before submit, `retire_io_token` enqueues `{ reserved: true }` using that credit, and the owner releases the reservation after the terminal reclaim. Ordinary posts (`CoreHandle::post`, `start_on`, `spawn_detached`, timer outbox) take one slot credit (CAS) and stop one short of capacity while a reservation is held, so the reserved post cannot fail for capacity; the `TrySendError::{Full, Disconnected}` contract and `core_load_score`'s depth read are unchanged. `io_retirement_counts()` keeps its `(queued_retirements, reservations)` shape for the existing pins, and `has_queued_retirement()` keeps the reserved-retirement message-poll bypass while reserved tokens now share the FIFO channel with ordinary messages. | Keeping a separate reserved lane inside a renamed wrapper (would not absorb the second channel the 2026-11-07 and 2026-11-12 entries asked to merge); a second capacity constant or reservations counted outside admission (a reserved post could still hit Full); redefining `io_retirement_counts` or renaming the existing pins; adding a lock or blocking enqueue on the worker path; making `arm_readiness` reserve per arm (default route stays best-effort, only already-reserved call sites pay the reservation CAS). | Mutation (`reserve_io_retirement` loses its slot credit): new lib pin `multicore::tests::unified_owner_mailbox_reserves_a_retirement_slot_against_ordinary_pressure` fails by name at `ordinary admission must stop at the reserved slot` (0.00 s), and `quic_tests::cross_shard_socket_drop_retires_while_owner_inbox_is_saturated_with_recipes` fails by name at `reserved QUIC retirement slot was unavailable`; restored green. macOS: `cargo test --lib` 235/235, `test_protocols quic_tests::` 4/4, `test_io readiness_guard_` 7/7, `test_runtime` 60/60, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --all -- --check` clean. VM io_uring: lib 263/263, `quic_tests` 4/4, `readiness_guard` 7/7, `deterministic_sim` 11/11 (`--test-threads=1`); VM epoll: lib 236/236, `quic_tests` 4/4, `readiness_guard` 7/7. | Architecture audit (MUST #8): one bounded channel per shard remains (now the only one); the retired `ArrayQueue` lane is gone. New state is `OwnerMailbox`'s slot-credit accounting (three atomics per shard) replacing the old reservations counter; every post takes one CAS on the shard's own mailbox slot counter (control/cleanup paths, including `spawn_detached` per connection — not the task-poll or request I/O path); no lock, runtime creation, blocking call on the worker path, or new cross-core traffic. Emergent concepts (MUST NOT #10): registered `OwnerMailbox` (the unified mailbox named in the 2026-11-07 entry), the `reserved` field on `CoreMessage::CancelIoToken`, and slot-credit accounting; removed `IoRetirementMailbox` and `IO_RETIREMENT_QUEUE_CAPACITY`. | If stress shows the shared single-channel budget or FIFO queueing becomes a bottleneck for timer/IO abandonment (or reservations held by QUIC sockets starve `start_on`), restore an independent reserved lane per the 2026-11-07 overturn condition but inside the same `OwnerMailbox` accounting and contract; revisit `CROSS_CPU_CHANNEL_CAPACITY` only with measurements. No throughput claim is made from this change. |
| 2026-12-27 | Simulated persistent filesystem (disk) and task-panic oracle for the deterministic simulator | New `src/sim/fs.rs` models a POSIX-shaped in-memory disk (inodes for regular files/directories/symlinks, name table, symlink resolution with 40-hop `ELOOP` and `RESOLVE_NO_SYMLINKS`/`RESOLVE_BENEATH`, access modes/`O_CREAT|O_EXCL|O_TRUNC|O_APPEND|O_DIRECTORY`, positioned read/write, vectored write, `ftruncate`, `fallocate` allocate/punch-hole, `statx` metadata from virtual time, `fadvise` validation, `unlink`/`mkdir`/`rename`/`link`/`symlink`, xattrs with Linux flags and probe/`ERANGE`/`ENODATA` shape, structural invariants; data persists across close/reopen). `src/sim/kernel.rs` routes 27 new file/path/xattr `Op`s through the existing virtual-time op machine, supports `ReadFile`/`WriteFile` on simulated pipes created by `Op::Pipe`, returns `/dev/null` placeholder `OwnedFd` tokens for `OpenAt`/`OpenAt2`/`Pipe`/`FixedFdInstall` (canonical creation-order fd ids in the trace digest keep runs host-independent), retains production `DescriptorLease`s per in-flight op and drives the production descriptor-lease `ResourceLedger`; aligned read buffers are filled via `as_mut_ptr` + `publish_read_len`. Production `AsyncFile` (`open_at`/`open_at2`/`pipe`/`read_at`/`write_*`/`set_len`/`allocate`/`punch_hole`/`sync_*`/`advise`/`metadata`/xattr/`install_fd`) and `fs::*_at` namespace free functions run unmodified on the simulator. Production `CpuCore`'s three panic-isolation arms now call `sim::note_task_panic()` (TLS read, no-op outside a simulated run); `SimFailure::TaskPanic` reports a panicking simulated task instead of a clean completion. | Real tempdirs for simulator filesystem tests (the disk is part of the deterministic world); a production `CompletionKind`/descriptor abstraction to avoid `OwnedFd` tokens (placeholder `/dev/null` fd is a token only; simulated I/O never touches the host); simulating the sync `AsyncFile::open`/`create` constructors (tests use `open_at`/`pipe` and `fs::*_at`); letting task panics stay swallowed (found during this batch: an aligned-buffer offset panic looked like a clean completion); `HashMap`-ordered state; new dependencies. | `cargo test --test deterministic_sim -- --test-threads=1`: 18/18 green (~1.4–1.9 s) with the existing pipe golden digest unchanged (`0x49526f7afecf06cd`); 7 new pins cover production `AsyncFile` round-trip + persistence, extended ops (allocate/punch-hole/truncate/vectored/sync/advise/xattr/install_fd), namespace/symlink/`open_at2` error model, `AsyncFile::pipe` with short transfers, 6 seeds × both protocols under rejection/error/short faults with balanced descriptor leases, seed determinism + journal replay, and `SimFailure::TaskPanic`. VM Linux 7.2.12-orbstack-00394-gbecdd6130068: io_uring 18/18 (1.46 s) and epoll 18/18 (1.60 s). `just fast` and `just check` green; clippy `--all-features` clean; `unsafe-audit` CLEAN (also fixed a pre-existing undocumented `unsafe` in `src/io/mod.rs::test_support::socket_pair` surfaced by a cold lint cache); `arch-audit` rc=0; `docs-audit` clean. Also fixed the shared tree's unified-owner-mailbox regression (concurrent commit 871e64a): a reserved QUIC retirement posted after the owner shard exited (`try_send` → `Disconnected`) now consumes its reservation and returns true (the old dedicated queue also accepted a late push), so `quic_shutdown_props::guard_drains_bounded_and_visible` passes. Architecture audit (MUST #8): 3 cold-path panic-hook calls + 2-line lint fix + the disconnected-receiver branch in `OwnerMailbox::retire_io_token` in production (no new state, channels, locks, or atomics); no shared state, locks, atomics, runtime creation, blocking calls, or cross-core traffic added; simulator-only placeholder fds and in-memory disk. | Revisit if a production descriptor abstraction removes the `/dev/null` placeholder token; revisit when crash/restart durability simulation is wanted (disk image currently persists for the run only); next external layers are TCP/UDP network simulation + production net facades and multi-shard scheduling. |
| 2026-12-27 | Simulated TCP/UDP network and production socket facades run on the deterministic simulator | Extend `src/sim/kernel.rs` with a simulated network world (`SimNetwork`): deterministic listeners/stream endpoints with 256 KiB per-direction receive windows and ordered TCP byte delivery, UDP sockets with datagram queues and sender addresses, deterministic ephemeral ports (`40000..=60000`), `BIND` conflict/`reuse_port` rules, connect/accept backlog and `ECONNREFUSED`/`ENETUNREACH`/`EISCONN`, half-close (`SHUT_RD`/`SHUT_WR`) + peer EOF/`EPIPE` teardown, and timed packets ordered by `(at_us, seq)`. New `SimNetworkFaults` in `SimFaults` shapes one-way latency, UDP loss/duplication (TCP loss becomes ordered retransmit delay), and `SimContext::set_partitioned` holds TCP data in order while dropping UDP. New ops: `SocketBindListener`, `Connect`, `Accept`, `Shutdown`, `ReadVectored`, `SendZc`, `SendMsgZc`, `UdpRecv`/`UdpSend`/`UdpRecvVectored`/`UdpSendVectored`; data ops dispatch by fd kind across pipes/files/streams/UDP, with `PollAdd` readiness on sockets. Production `src/net.rs` gains a `sim::is_active()` seam: `AsyncTcpListener`/`AsyncTcpStream`/`AsyncUdpSocket` constructors use kernel-registered placeholder `OwnedFd` endpoints, skip host syscalls/fast paths (`try_read`/`try_write`/`try_*_vectored`, `set_nonblocking`/`set_nodelay`/`SO_NOSIGPIPE`, sync `accept`, `local_addr`, libc `connect`), and `Drop` releases the endpoint (closing the connection/listener and waking the peer). `AsyncUdpSocket` wraps its descriptor in `Option` so `Drop` can release it while `into_raw_fd` still transfers it. New oracles in `check_invariants`: stream peer symmetry, `scheduled + partition-held == in_flight`, listener/packet/fd references live. Fixed EOF on initialized buffers: `ReadEof` now publishes a zero-length read (`fill_read_buffer(buffer, &[])`) instead of returning a pre-sized buffer as data. | Real sockets or loopback traffic inside the simulator; making `AsyncTcpListener::from_std`/`AsyncTcpStream::new(host stream)`/`into_raw_fd` part of the simulated network (documented host-only); modelling TCP RST/fragmentation/MSS/congestion control or DNS; faking packet loss as a lost completion (the sending op completes and the receiver observes loss/duplication/delay); letting a task panic hide inside a network workload; adding a new dependency. | `cargo test --test deterministic_sim -- --test-threads=1`: 27/27 green (~3.2 s) with the existing pipe golden digest unchanged (`0x49526f7afecf06cd`); 9 new pins cover production TCP echo across 2 seeds × both protocols with short/chunk faults, half-close + peer EOF/`EPIPE`, refused/partition/bind-conflict errors, async `bind_async`/`bind_reuse_port_async`, production UDP send/recv, UDP latency/loss/dup faults across 6 seeds × both protocols with exact replay/seed divergence, TCP/UDP partition hold-and-drop, TCP echo network-fault determinism/replay, and `ReadVectored`/`SendZc`/`SendMsgZc`/`UdpSendVectored`/`UdpRecvVectored`/`PollAdd`/client `send_zerocopy`. Host gates (`just fast`, `just check`, clippy `--all-targets --all-features -D warnings`, unsafe-audit, arch-audit, docs-audit) green; see the task card for VM leg results. Architecture audit (MUST #8): production changes are `sim::is_active()` branches in `src/net.rs` (thread-local read; host path unchanged, empty-write fast path returns `Ok(0)` as `write(2)` did), bridged constructors, `Drop` endpoint release, and `Option<RegisteredDescriptor>` on `AsyncUdpSocket` (no shared state, locks, atomics, threads, runtime creation, or cross-core traffic added); simulator code stays single-threaded with kernel-owned placeholder fds. | Revisit when multi-shard/process simulation lands (the network world must become shareable across simulated cores/packet routing), when TLS/HTTP/gRPC/QUIC facades run on the simulator (they need multi-core/scheduler support and the remaining facades' host-clock seams), or if a test needs TCP RST/backpressure/partition per-link routing. |
| 2026-12-27 | Multi-shard deterministic simulator: shared kernel world, seeded shard scheduler, cross-shard mailbox/timer/readiness routing | Extend `src/sim` with `SimConfig::with_cores(n)` (`Simulator` now owns `n` production `CpuCore` shards on one thread over one shared `SimKernel` world). Operations carry `OpEntry.owner_core`; each shard's `SimIoProvider` submits/drains only its owner id and `SimDriver` in multi-shard mode reports ready completions without advancing time. The scheduler in `Simulator::run_multi` processes due kernel events, treats a shard as runnable for ready/queued work, a due timer (`CpuCore::sim_next_timer_deadline` via `TimerWheel::next_deadline`/`Entry.due_at`), a due completion or a mailbox message, chooses among runnable shards from the journaled decision stream, and advances virtual time once by the park timeout/next kernel event only when no shard is runnable. `Simulator` gains `spawn_on`, `spawn_recipe_on` (production `CoreMessage::StartTask` recipe through a live bounded `OwnerMailbox`), and `core_handle(core)` for posting `OwnerRelease`/cancels/shutdown; `SimReport::core_snapshots` reports every shard's quiescence snapshot (`snapshot` mirrors shard 0). `CpuCore::new_for_sim_cluster` builds each shard with a real owner mailbox handle, timer-cancel outbox and simulator wakeup transport; `sim_enter_core_handle` scopes `CORE_HANDLE` around each shard turn. `SleepFuture` and `ReadinessArm`'s `ArmOwner` now capture the owning shard's `current_core_id` (when named) in addition to thread id so a same-thread drop on another simulated shard routes `CancelTimer`/`CancelIoToken` to the owner mailbox instead of cancelling against the wrong wheel/backend; production one-shard-per-thread routing is unchanged. Single-shard (`cores == 1`) keeps the original run loop/park contract and golden digest. | True parallel shard execution/instruction-level races on one thread (shards interleave at event-loop turn boundaries); wiring the production `MultiCoreRuntime` OS-thread startup/join/shutdown control plane or `HttpServer`/`MinissGrpcServer`/QUIC facades onto the simulated scheduler (next step); letting one shard's driver advance time while another has ready work (multi-shard scheduler owns time); creating one `SimKernel` per shard (would lose the shared disk/network world); new dependencies. | `cargo test --test deterministic_sim -- --test-threads=1`: 34/34 green with the existing pipe golden digest unchanged (`0x49526f7afecf06cd`); 7 new pins cover 2-shard TCP echo (both protocols, 2 seeds), 3-shard seeded scheduler determinism/replay/divergence, shared filesystem across shards, `StartTask` recipe + `OwnerRelease` through the bounded mailbox, timer cancel routed to the owning shard, readiness arm foreign-shard drop retirement, and multi-shard `Stuck`/`Residue` oracles. Host gates (`just fast`, `just check`, clippy `--all-targets --all-features -D warnings`, unsafe-audit, arch-audit, docs-audit) and VM io_uring/epoll legs green; see the task card for details. Architecture audit (MUST #8): production changes are simulator seams only — `TimerWheel::Entry.due_at` + `next_deadline`, `SleepFuture.origin_core`/`is_owned_here`, `ArmOwner.core`/`on_owner_shard`, `CpuCore::new_for_sim_cluster`/`CoreHandleGuard`/`sim_next_timer_deadline`, `CoreWakeup::new_for_sim`; `Simulator` drives each shard's single-threaded `run_one_turn` sequentially, the per-shard owner mailbox is the existing bounded `OwnerMailbox`, and no locks, atomics, runtime creation, blocking calls or additional cross-core traffic were added to production hot paths. | Revisit when wiring `MultiCoreRuntime`/HTTP/gRPC/QUIC facades and when the QUIC UDP poller gets a simulated backend; revisit timers/recovery scheduling if long virtual deadlines need jumping beyond the 1 ms idle step; revisit `SimReport` fields if multi-shard failure diagnostics need per-shard detail beyond `core_snapshots`. |
| 2026-12-27 | Simulator coupling inverted onto internal environment interfaces (`system::net::SocketSystem`, `system::task_panic`) | Move the production↔simulator attachments out of direct `crate::sim` calls into `src/system.rs`: `system::net::SocketSystem` defines the socket construction/query/release seam plus a simulated fast-path predicate, installed per thread by the simulator's `ActiveSimGuard` and consulted by `src/net.rs` (host paths unchanged); `system::task_panic::note_task_panic` is the panic-isolation observer hook called by `src/multicore.rs`, installed by the simulator as a closure setting its task-panic flag. `Simulator`'s `ActiveSimGuard` owns both RAII guards (nesting-safe) and grows `SimSocketSystem` implementing the trait over the shared `SimKernel`. `src/net.rs` and `src/multicore.rs` no longer reference `crate::sim`; `src/sim` no longer exposes `net_*` free bridges or `note_task_panic`/`is_active` to production. | Keeping direct `crate::sim::*` calls in production wrappers (the previous shape, where removing or replacing the simulator breaks `net.rs`/`multicore.rs` compilation); compile-time `#[cfg]`-only swapping (two binaries/feature matrix and cannot nest an active simulator per thread); introducing a broad `System` trait over all OS calls (only the actual seams are abstracted). | `cargo test --test deterministic_sim -- --test-threads=1`: 34/34 green, golden digest unchanged; `just fast` and `just check` green; clippy `--all-targets --all-features -D warnings` clean; unsafe-audit/arch-audit/docs-audit green; VM io_uring and epoll legs 34/34. Architecture audit (MUST #8): new thread-local `Rc<dyn SocketSystem>` and `Rc<dyn Fn()>` slots plus RAII guards in `src/system.rs`, installed only while a simulator is active and empty (production no-op) otherwise; no locks, atomics, runtime creation, blocking calls, or cross-core traffic added; production host network paths unchanged. | Revisit if a third socket implementation (e.g. fault-injection host proxy) needs the seam; keep simulator-only shard harness methods on `CpuCore` unless a second shard implementation appears; revisit `Op`-level coverage only when a production facade requires it. |
