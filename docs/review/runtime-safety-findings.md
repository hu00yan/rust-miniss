# Runtime Safety Follow-up Ledger

Issues found while designing the safety-test architecture are recorded here and
are not silently mixed into the implementation batch.

1. The old `integration_concurrency` Loom target runs a complete runtime with
   standard atomics and real timers. It is not a useful Loom protocol model and
   enters normal `cargo test`; replace it in this batch.
2. Shard-local auto-trait constraints are described in comments/compile-fail
   examples but are not uniformly asserted. Add negative assertions and minimal
   owner markers in this batch.
3. `ReadyQueue` names a cross-thread bounded notifier, not the shard-local ready
   owner. Rename/split this API in a later compatibility-aware change.
4. Resolved: task-slot generations remain `u16`, but `TaskArena::reserve()` now permanently retires a slot at `u16::MAX`, and external admissions reject wrapped/lower generations. `waker::tests::task_arena_retires_slots_after_generation_exhaustion_without_wrapping` exercises the exhaustion boundary; the runtime-generation allocator already fails closed when its own key space is exhausted.
5. io_uring terminal cleanup is duplicated across completion paths. Consolidate
   it later; recent follow-up fixes show that single-close handling can drift.
6. Resolved in this batch: the old `bench-smoke` ran twice, parsed arbitrary
   digits, and treated `HEAD~1` as a baseline. It now performs one HTTP run,
   requires matching host/workload metadata, and compares throughput plus p99.
   A fresh same-host Linux baseline still has to be measured before the gate can
   make a performance claim.
7. Resolved: `RuntimeTerminationSnapshot` reports owner-local task, ready, timer, message, completion, submission, operation, and descriptor counts after worker exit. `multicore::tests::termination_snapshot_is_zero_after_join` and loaded-shutdown regressions assert the snapshot is all-zero; at the time of writing this was post-join evidence, not a live quiescence oracle.

    **Live half added** (card `tasks/live-balance-invariants.yaml`, 2026-11-11;
    forensics §5 items 3+4). The post-join snapshot is no longer the only
    oracle. Each backend now keeps `cfg!(any(test, debug_assertions))`-gated
    shard-local counters (plain `Cell<u64>`, owner thread only) for
    descriptor-lease and pending-op acquires/releases, and asserts
    `released == acquired − in_flight` against its own live tables at every
    drain/park tail — mio: drain tail, poll-error tail, park entry, park tail;
    io_uring: fused drain tail, plain drain tail, park entry, park tail. The
    in-flight term is the backend's own table occupancy (ground truth), not a
    third counter, so the equation detects *pairing* drift in the same second
    rather than surfacing later as a hang. `CoreTerminationSnapshot::resources`
    (`ResourceBalanceSnapshot`) publishes the counts, and `is_zero()` now
    includes `is_balanced_and_empty()`, so the entry above stays valid and
    becomes evidence-bearing. The integration oracle is `assert_quiescent!`
    (`tests/common/quiescent.rs`: zeroed snapshot + open-fd delta), promoted
    into `test-regular` through `tests/shutdown_quiescence.rs`. Release shape
    and counter semantics: `docs/METRICS.md` section "Resource-balance
    diagnostics".
8. Two legacy cancellation integration files raced immediately completing
   tasks and expected fire-and-forget success for nonexistent ids. They were
   removed: owner acknowledgement is already covered deterministically by
   `multicore::tests::cancel_reports_owner_acknowledgement` and
   `task::tests::join_handle_cancel_waits_for_owner_poll_ack`.
9. The HTTP/2 regression is covered by `tests/hyper_http2.rs` with a bounded
   Hyper/h2 exchange. The QUIC/H3 exchange is now bounded and runs on both
   macOS kqueue and Linux io_uring. The async file regression is bounded and
   runs on both supported backends.
   `just test-fast` remains deterministic.
10. `cargo test --all-targets` also launches benchmark binaries; one of them
    starts a listening HTTP server and can consume a full CPU while waiting for
    clients. The default `just test` recipe now uses `--lib --tests --examples` and
    leaves benchmarks opt-in.
11. The bounded QUIC/H3 exchange passes on macOS kqueue and Linux io_uring.
    The fixes include owner-local fused completion consumption, portable
    non-Linux completion routing, explicit `PollAdd` completion handling in the
    mio backend, nonblocking UDP sockets, and macOS UDP write-readiness
    handling that avoids unsupported kqueue write filters.
    The current manual evidence is recorded in
    `docs/review/protocol-integration-2026-07-13.md`; there is no GitHub CI
    workflow in this repository, so these platform checks must be rerun when
    the protocol or backend changes.
12. A stale Linux process was found running
    `runtime_regressions::multicore_spawned_async_file_future_completes` for
    more than 12 hours at nearly 100% CPU. The test used to panic directly on
    its receive timeout; unwinding dropped the runtime before the
    force-shutdown path and could block forever joining an io_uring worker.
    Commit `671fd7d` now records the timeout, performs bounded
    shutdown/escalation, and joins before asserting. The bounded test now runs
    on both supported backends; the macOS run has been explicitly validated.
13. The current worktree was rerun on Orb Ubuntu with kernel
    `7.0.11-orbstack-00360-gc9bc4d96ac70`. `sh scripts/linux_safety.sh` passed
    all 22 exact io_uring cases, and the `just stress` recipe's direct Cargo
    command passed all 8 stress tests in 168.03 seconds with no leftover test
    processes. The VM does not have `just`, so the stress recipe was executed
    by its equivalent Cargo command; this is execution evidence, not a claim
    that the VM has the local gate wrapper installed. The same VM's nightly
    Miri run passed all 8 named tests; the executor TLS test took 154.28
    seconds, so Miri remains an explicit slow gate rather than part of CI's
    fast path.
14. The multi-shard QUIC regression now accepts `MINISS_QUIC_CONNECTIONS` for
    explicit pressure probes while retaining 32 as the default. An initial 64
    connection failure was a test lifecycle bug: each client dropped its
    connection after a fixed 200 ms sleep while the server was still draining
    the other streams. Each client task now holds its connection until the
    server publishes the read-complete flag. The pressure test also spaces
    launches above 128 connections and uses the same I/O deadline for connect,
    so the test does not manufacture UDP-burst or premature-client-close
    failures. Orb Linux passed 64, 128, 256, and 512 connections in three
    consecutive runs each. Higher sustained counts and control-thread endpoint
    rotation remain open.
15. The escaped-waker retirement regression now bounds its adversarial wake
    producer; the previous unbounded loop could flood the ready queue and hang
    a feature-matrix process. Default and `rent-traits` exact runs pass, and
    the complete serial feature matrix passes without ignored tests or leftover
    processes.
16. Current explicit safety gates are green: all three production Loom models,
    the unsafe-contract audit, the architecture audit, Orb Linux `linux-safety`,
    and all eight named Orb Linux Miri tests. macOS Miri remains unavailable
    locally because the nightly macOS target is not installed.
17. Added a bounded four-worker UDP receive/shutdown race with 64 owner-local
    sockets and concurrent datagram bursts. It passed on macOS and in three
    consecutive Orb Linux runs, with a zero termination snapshot; longer
    sustained UDP/QUIC close-race pressure remains separate evidence.
18. The HTTP connection integration matrix now also sends conflicting
    `Content-Length` headers over a real TCP connection and verifies bounded
    rejection/cleanup on both macOS and Linux.
19. QUIC now has a bounded handshake-refusal cleanup regression. The server
    explicitly refuses and closes the endpoint; the client connect remains
    bounded and the runtime terminates cleanly on both macOS and Orb Linux.
20. HTTP pure parsing/serialization now has 64-case property coverage for
    arbitrary byte input and arbitrary response bodies, in addition to the
    deterministic malformed-header and connection-lifecycle cases.
21. A default-gate run exposed that the escaped-waker regression asserted
    retirement after a fixed tick count while its bounded producer was still
    publishing wakes. The test now synchronizes on producer completion and
    drains the resulting stale notifications before asserting; ten repeated
    exact runs and `just test-fast` pass. Linux safety also now executes the
    512-connection QUIC pressure test and 64-socket UDP close-race three times
    each instead of relying only on manual pressure evidence.
22. HTTP lifecycle coverage now includes a real TCP request whose declared
    body is truncated before EOF; the server must return `UnexpectedEof` and
    finish within the bounded lifecycle timeout. The exact regression passes
    on the current backend and is included in the Linux safety command.
23. The minimal HTTP parser now rejects `Transfer-Encoding` explicitly instead
    of treating a chunked body as a zero-length request. Both the pure parser
    test and a bounded TCP lifecycle test cover this unsupported framing path.
24. io_uring now has a production-backend test with `drain_batch_size=1`; four
    terminal NOP completions are drained one at a time and all operation state
    must be reclaimed. The exact test passes on Orb Linux and is part of the
    Linux safety command. The suite deliberately targets the supported backend
    contract rather than historical or undocumented kernel ordering.
25. TLS coverage now includes a trusted certificate with an IP subject
    alternative name and a `127.0.0.1` ServerName, in addition to the existing
    DNS-name, wrong-name, private-root, and EOF cases. Public CA and platform
    root-store differences remain environment-dependent evidence.
26. `bench_http_matrix.sh` now preserves every requested round through
    `BENCH_MATRIX_ROUNDS`, and `just bench-matrix` exposes it explicitly. A
    five-round Orb Linux ka32/close32 comparison produced zero request/process
    errors; ka32 passed all runtime stability gates, while close32 correctly
    rejected the glommio CV outlier instead of hiding it.
27. Added `bench_http_topology.sh`/`just bench-topology` to expand worker and
    client-thread combinations while requiring explicit non-overlapping CPU
    placement. Orb Linux verified the 1-worker/1-thread ka8/close8 smoke; the
    full isolated topology matrix requires a host with enough server and
    client CPUs, so the eight-worker case is not claimed from the 8-vCPU VM.
    The same VM has now completed worker `1/2/4` × client threads `1/2/4`
    ka8/close8 smoke coverage: 90 runtime samples with zero request/process
    errors. These are topology coverage samples, not multi-round rankings.
    A further worker `1/2/4` × thread `1` ka200/close32 smoke added 30 high-load
    samples, also with zero request/process errors; topology-dependent rankings
    remain separate from the five-round 4-worker baseline.
28. An opt-in metrics smoke collected RSS successfully (509,916 KiB), while
    Orb denied perf syscall tracepoints. The raw perf error is retained rather
    than converted to zeroes; a privileged Linux environment is still needed
    for task-clock and syscall-counter evidence.
29. HTTP request framing now validates header names before using `Content-Length`
    and rejects versions other than HTTP/1.1. Pure parser tests and a bounded TCP
    lifecycle test cover invalid header names; broader protocol-error matrices
    remain separate work.
30. The new `just test-full` entrypoint completed on macOS: the portable feature
    matrix, all library/integration/example tests, differential models, Loom,
    and the bounded stress gate passed with no ignored tests. Linux io_uring and
    nightly Miri were reported as explicit skips because this host cannot run them.
31. Orb Ubuntu kernel `7.0.11-orbstack-00360-gc9bc4d96ac70` passed
    `scripts/linux_safety.sh` and the all-features Linux suite (format, no-ignored,
    all-target clippy, and all library/integration/example tests). This is evidence
    for the currently supported Linux/io_uring environment; the suite does not
    promise compatibility with undocumented kernel behavior.
32. The same Orb environment reran all eight named nightly Miri tests. Every test
    passed; the executor TLS-context case took 154.28 seconds. Miri remains an
    explicit slow gate and does not replace real io_uring testing.
33. A 1024-connection QUIC pressure run first exposed a real shutdown race:
    Quinn could call the runtime adapter after admission closed, and the local
    `expect` aborted the process. The adapter now logs rejected local admission,
    and the pressure test closes each endpoint and waits for `wait_idle()` before
    runtime shutdown. Re-running 1024 now returns a bounded `accept` timeout
    instead of aborting; 128/256/512 pass on the current Orb ARM64 kernel, so
    1024 remains an unverified capacity target rather than a claimed guarantee.
34. The portable full-suite rerun found a shutdown accounting race: a duplicate
    `CoreMessage::Shutdown` could remain in a bounded inbox after the worker had
    already exited from the direct lifecycle flag. Normal shutdown now uses the
    flag plus the existing notifier only; the message is not enqueued. The
    affected 1/2/4-worker × 16/64-task matrix passes five consecutive rounds.
35. The current worktree now passes `just check` with the regular test set,
    `just test-feature-matrix` with seven feature compilation combinations plus
    one all-feature regular regression, and `just loom` with all three
    production synchronization models. The feature matrix runs no stress tests.
36. The explicit `just stress` gate passes all nine stress targets, including
    loaded shutdown, UDP close-race, retained TCP/UDP lease, and long-running
    pressure coverage. It took 152.66 seconds; this cost is intentionally kept
    in the explicit stress gate rather than repeated for every feature.
37. The complete `just test-full` orchestration now passes on macOS. It includes
    the regular gate, feature compilation matrix, all-feature regular tests,
    production-linked differential models, all three Loom models, and one stress
    run; Linux io_uring and nightly Miri are reported as explicit skips on this
    host.
38. HTTP integration coverage now includes two requests sent in one TCP write.
    `HttpConnection::read_request` must retain and drain the second request from
    its connection buffer; the bounded test also verifies both responses and
    clean EOF. The updated `just test-full` run passed with 10 HTTP integration
    tests and no ignored tests or leftover processes.
39. The Linux `/root/gate.sh` sequence (OrbStack Ubuntu, kernel
    `7.2.9-orbstack-00391-g2b298d05fbd4`, 8 vCPU) reported one intermittent
    failure from `scripts/linux_safety.sh`: the 512-connection QUIC round
    `MINISS_QUIC_CONNECTIONS=512 cargo test --all-features --test quinn_h3
    quinn_endpoints_run_on_separate_owned_shards -- --exact` aborted after 8.19s
    with `aborted by peer: the application or application protocol caused the
    connection to be closed during the handshake`. The same command passed the
    other round in that run (34.84s) and passed 3/3 standalone rounds afterwards
    (36.51s / 36.57s / 37.57s); the unloaded single-connection variant passed
    5/5 (1.52-2.55s). This is a load-sensitive handshake abort at the documented
    512-connection pressure point, so the failing constraint is CPU contention
    during the handshake, not a timeout budget: no timeout was raised. Rerun the
    QUIC rounds on an unloaded host before treating this gate as green.
40. `just check` on the Linux/io_uring host stalled repeatedly inside
    `tests/multicore_tests.rs`. Under `--test-threads=1` (what the
    `test-regular` recipe uses) the binary intermittently never finishes; the
    stuck run's last started test is `test_multicore_concurrent_spawning`, and
    `test_multicore_cross_cpu_communication` was seen stalled once too. Rate on
    the revision **before** this batch (`a2c7f9a`, still the old copy-and-queue
    write shape): 2 stalls in 20 consecutive full-binary runs. With this batch
    applied: 1 in 5, then 1 in 30 — the same order of magnitude. The
    test performs no I/O whatsoever: it spawns 40 tasks from four host threads,
    waits on an `AtomicU32`, then drops a 4-worker `MultiCoreRuntime`. The
    write-path change is therefore not in its path, and the stall reproduces on
    the unmodified tree. A live stall showed three threads, with the main
    thread and one worker both in `futex_wait`. That capture was taken with the
    worker parked, and a later one is not so benign: during the gate for the
    readiness-collapse and abandoned-registration-retirement commits, `cargo
    test --lib` (same `--test-threads=1` recipe, io_uring backend, idle VM)
    reached `multicore::tests::test_runtime_creation` with every preceding lib
    test green and then stalled for 3 m 36 s. `gdb -p <pid> -batch -ex "thread
    apply all bt"` shows the main thread in `MultiCoreRuntime::drop` →
    `JoinHandle::join` (`src/multicore.rs:2729`) while the worker
    `miniss-core-0` is in state `R` with 22.6 s of CPU already burned, spinning
    in `CpuCore::run` (`src/multicore.rs:879`) → `CpuCore::process_io_completions
    (after_park=false)` (`src/multicore.rs:1310`) → `config::io_drain_limit()`
    (`src/config.rs:63`) → `std::env::var(..).ok()` and the drop of its
    `Result<String, VarError>`. So the stall and the busy-spin are one defect
    seen from two sides: the worker keeps taking the `process_io_completions`
    path — which re-reads an environment variable on every call — and never
    reaches its `draining` exit condition, while `Drop` blocks in `join` with no
    bound. This is the live capture
    `tasks/multicore-spawn-shutdown-stall.yaml` asked for, and it is a different
    defect from the epoll spin in #42 (this is the io_uring backend, and nothing
    here consumes an already-drained completion). No timeout was raised and no
    test was skipped, ignored, or deleted to make the suite green; the gate was
    simply re-run until a clean pass, and this entry is the record. The stall
    sits in the multicore spawn/shutdown lifecycle (spawning from non-worker
    threads, or runtime `Drop`), which is outside this batch's `allowed_files`;
    it needs its own task card with bounded-wait and owner evidence before the
    regular suite can be called deterministic.
    **Resolved** (card `tasks/multicore-spawn-shutdown-stall.yaml`). Root cause,
    from a second live capture of the same stall (`cargo test --lib`, io_uring,
    idle VM, with `multicore::tests::metrics_aggregator_does_not_extend_runtime_lifetime`
    as the started test): the main thread sat in `MultiCoreRuntime::join`
    (`src/multicore.rs:2562`) while `miniss-core-0` burned 99.5% of a core *inside
    the post-park exit predicate itself* — `CpuCore::run` →
    `pending_operation_count()` (`src/io/uring.rs:1377`, folding `accept_results`)
    at `src/multicore.rs:1000`. So the earlier reading ("the worker never reaches
    its `draining` exit") was wrong in an important way: the check *was* reached,
    and it was unsatisfiable. A running shard parks with a `PollAdd` on its own
    wakeup eventfd (`arm_wakeup_poll`, `src/multicore.rs:760`), and that poll is an
    ordinary `pending_ops` entry, counted by `pending_operation_count`
    (`src/io/uring.rs:1380`), so an armed poll that has not completed reads as one
    pending operation indefinitely. The drain path did try to clear it — the
    `if self.draining { cancel_wakeup_poll() }` immediately before the post-park
    check — but `cancel` only pushes an `AsyncCancel` SQE
    (`src/io/uring.rs:1401`): the slot leaves `pending_ops` only when its terminal
    CQE is *drained*, so the check counted the poll it had just cancelled. The next
    iteration then armed a *fresh* poll (`arm_wakeup_poll` at `:958` was
    unconditional), which is what makes the state self-sustaining: each iteration
    cancels one poll and arms another, and no iteration can look quiescent. The two
    CPU profiles this stall showed are both this loop — 99.5% when each park finds
    the just-cancelled poll's `-ECANCELED` CQE already ready (`park` returns
    `ring.completion().len()` without sleeping), and the earlier 22.6 s of CPU over
    3 m 36 s (~10%, one 100 µs park-timeout round per iteration) when no CQE is
    ready. It also explains the intermittency and the no-I/O corpus: any runtime
    that goes idle parks, hence arms, and the shard only quiesces when the shutdown
    notification happens to land while it is *in* the park, because
    `CoreWakeup::notify` writes the eventfd only when the sleep gate says the worker
    is sleeping (`src/multicore.rs:209`).
    Fix, entirely inside the card's `allowed_files` (`src/multicore.rs`): a draining
    shard no longer arms a fresh parking poll; `cancel_wakeup_poll` became
    `retire_wakeup_poll`, which cancels *and* pumps the ring for a bounded window
    (`reap_pending_operations`, 8 × `park(1ms)` — the same shape the escalated
    `force_shutdown` teardown already used) so the poll's CQE is drained in the same
    turn, with the token deliberately left installed so the drain recognises that
    CQE as the parking poll and retires the slot itself; and acceptance #3: `join`
    and `Drop` wait for the `core_exited` acknowledgements through one bounded
    helper (10 s graceful, then the forced teardown, then 10 s more) and *report* the
    still-running cores instead of blocking forever. The `core_exited` ack is now
    published by a drop guard, so early start-up errors and panics are visible to
    that wait rather than looking like a stuck worker.
    Evidence: **50/50** consecutive full runs of the cited `multicore_tests` binary
    (`--test-threads=1`, each bounded at 120 s, 0 failures, 0.59 s per run); the
    tests that stalled here — `multicore::tests::test_runtime_creation` and
    `metrics_aggregator_does_not_extend_runtime_lifetime` — are green in a 2.9 s
    `cargo test --lib multicore::` run; and a new
    `parked_shards_shut_down_and_join` regression test asserts each shard is parked
    (via `CoreWakeup::is_sleeping`) before 16 shutdown+join cycles. No timeout was
    raised and no test was skipped, ignored or deleted.

    **Live oracle for this class** (card `tasks/live-balance-invariants.yaml`,
    2026-11-11): the pathology here was an exit predicate the shard could never
    satisfy — a self-armed parking poll kept `pending_operation_count()` above
    zero, so the ledger *balanced* while `pending_ops_live` never reached zero.
    That is exactly the half the balance equation cannot see and the quiescence
    half must: `tests/shutdown_quiescence.rs::
    loaded_shutdown_with_timer_tasks_reclaims_state_quiescently` runs the
    loaded drain/retire path under `assert_quiescent!`, which bounds shutdown
    (`shutdown_with_timeout` + `join`) and fails on a non-zero
    `CoreTerminationSnapshot` (`pending_ops_live` / `descriptor_leases_held`
    included) or on open-fd growth, so a reintroduced unsatisfiable predicate
    fails in the same second instead of stalling the gate for minutes. The
    original `stress_test` regression above is unchanged.
41. `quic::tests::dropping_owner_socket_drains_pending_receive` is racy by
    construction, on every backend. The test body releases the socket's last
    `Arc` from two places: inside the task on the owning worker shard, and on
    the libtest thread after `spawn_on` returns. Whichever release happens last
    decides the outcome: only the owner's release retires the pending receive
    synchronously, and the assertion is evaluated inside the task's
    non-yielding `park(10ms)` + `drain_completions()` window, during which the
    shard cannot run `process_messages` and therefore cannot honour a
    cancellation posted from another thread. Evidence: on the unmodified
    baseline `c4f46a4`, the test fails 0/20 when run standalone on macOS
    (`--exact --test-threads=1`) and passes when run inside the suite, so the
    flake predates this batch and is not specific to epoll; on Linux/epoll
    after the completion-path fix it passes 3/20 standalone and 2/8 full-suite
    runs, failing only on this test (`FAILED. 123 passed; 1 failed`) with no
    hang, where before the fix the whole epoll lib suite hung in 4-5 of 6 runs.
    No timeout was raised, no test was skipped, ignored or deleted; the failing
    constraint is a race in the test's own construction, and making the
    off-shard retirement observable inside the owner's busy loop needs a
    per-shard cancellation mailbox consumed by the drain, which is a design
    change recorded in `tasks/epoll-pending-op-not-drained.yaml` rather than
    smuggled into this batch.
    Re-measured on an idle VM after the leak in #42 was killed: 20 consecutive
    full-suite runs gave **0 hangs**, 5 runs `124 passed`, 14 runs
    `123 passed; 1 failed` on exactly this test, and 1 run with this test plus
    `io::accept_ownership_tests::accepted_descriptor_closes_when_completion_is_dropped`.
    So the hang counts recorded above were taken with a core stolen by #42; the
    racy test's own in-suite failure rate is ~75% on epoll and 0% standalone on
    macOS. Still no timeout raised and no test skipped.

    **FIXED（2026-12-26）**：`tests/quic_tests.rs::dropping_owner_socket_drains_pending_receive`
    改为确定性构造——任务持有 socket 的**唯一** `Arc`（删掉测试线程的 clone+
    `drop(socket)`），最后一次 drop 必在属主线，owner-drop 的同步退订路径被真正
    钉住（不再有「看谁最后 drop」的竞态）。实测：VM io_uring 与 epoll 单跑均
    0.01 s 绿。`tasks/epoll-pending-op-not-drained.yaml` 的「残留」段按其推翻
    条件关闭（决定仍不引入 per-shard 取消信箱，理由见该卡）。

42. The Linux/epoll investigation behind #40 and #41 left a test binary running
    for **19 h 21 m** with a worker thread **busy-spinning at 100% of a core**.
    The process (`cargo test --lib` from `/mnt/mac/.../rust-miniss`, binary
    `target/debug/deps/rust_miniss-24beb5d344a06b46`, PID 78612) started
    2026-10-16 14:06:38 and was still alive on 2026-10-17 09:28. Its started
    test was `quic::tests::dr…` (the test in #41) and its parked threads sat in
    `arm64_sys_epoll_pwait`/`futex_wait`, so it was an **epoll-backend** build.
    Thread `miniss-core-0` (TID 78877) was in state `R` with a live `wchan` of
    `-`, and `/proc/78877/stat` showed `utime 6476127 + stime 33188` ticks =
    **~18.0 CPU-hours**, all of it in that one thread; every other worker and the
    metrics thread were parked. It was launched at 14:06 on 2026-10-16, and the
    drain-path fix (`e77bd70`) was committed at 15:28 the same day, so the spin
    belongs to the code #41 fixed: on epoll the fused completion path consumed
    nothing, so the worker always had a completion to look at, could never
    retire it, and never reached `park` — a busy loop rather than a sleep. On
    the current revision the same suite is clean: `MINISS_IO_BACKEND=epoll cargo
    test --lib` gives `124 passed; 0 failed; 0 ignored` in 1.30 s, sampled
    per-thread CPU never exceeded 50%, and 20 consecutive runs produced 0 hangs
    (#41). Two consequences are recorded rather than hidden: (i) on a 7-vCPU VM
    one core was saturated for 19 h, so **every Linux timing measurement taken in
    that window was taken with a stolen core** — including the `main` `c4f46a4`
    baseline spread of 275k–397k rps cited in the UDP rent-send decision row;
    those conclusions were cross-checked on macOS and against the untouched
    baseline, but Linux timing evidence should be re-collected on an idle VM
    before it is used for a regression claim; (ii) this is exactly the leak the
    `Test and process hygiene` rule forbids. The process was killed, together
    with its parent `cargo test --lib` and `tail`, and with the hung
    `tokio_compat_tests` binary plus the `just check`/`cargo test` pair left by
    this card's first gate attempt, whose `test_tokio_futures_interop` had been
    spinning for 2 m 43 s at 45% CPU. On the idle VM that same test then passed
    `3 passed; 0 failed` in 0.02 s, 5 runs out of 5, so the hang is attributed to
    the stolen core rather than to a defect of its own; it is not counted against
    the multicore-stall card. The VM now runs nothing but its own daemons.
43. `tests/vectored_io.rs::linux_uring_delayed_submit_writev_survives_relocation_pressure`
    hangs on Linux/io_uring and stalled card (b)'s `just check`. Measured
    standalone under `--test-threads=1` on an idle VM: 6 hangs in 11 runs with
    (b) applied, and 6 in 10 runs with (b)'s source changes stashed away, so the
    write-API shape change is not the trigger. That is also what the diff says:
    the test drives `AsyncWrite::poll_write_vectored`, which (b) does not touch.
    The hang is **not** in the writev. `Runtime::block_on` returns, every
    assertion passes, and the test body is then parked in `peer.join()` (gdb:
    `tests/vectored_io.rs:449`) while the peer thread is parked in its blocking
    `read()` at `tests/vectored_io.rs:389`. `ss -tinp` on the hung process shows
    the client socket still open on fd 5 in `ESTAB` with `send-q 0`/`recv-q 0`:
    the payload was delivered and drained, and **`close(2)` was never issued**, so
    the peer's EOF read can never return. Root cause: the descriptor is an
    `Arc<OwnedFd>` (`src/io/mod.rs:59`) and every submitted op clones it into a
    `DescriptorLease` that the backend holds in `descriptor_leases[slot]` until
    that op's terminal CQE is drained (`src/io/uring.rs` 426/513/1005/1668). An
    op that is never reaped therefore keeps the fd — and the TCP connection —
    alive, and `drop(AsyncTcpStream)` cannot close it. Three existing design
    choices combine to leave one armed: `UringBackend::submit_inner` deliberately
    does not flush (`src/io/uring.rs:994-995`) and `flush()` is a no-op below
    `FLUSH_BATCH_SIZE = 61` (`src/io/uring.rs:170`, 1349-1362), so the arm's SQE
    is normally submitted by `park`, not by the poll; `park_timeout` is **100 µs**
    (`src/config.rs:50`); and when `park` returns with no completion
    `Runtime::block_on` falls through and re-polls the future **with no waker**
    (`src/executor.rs:176-209`). That unsolicited re-poll takes `pollout_token`
    (`src/net.rs:666-672`) — `clear_slot` clears only the cpu-side slot and frees
    nothing in the backend (`src/cpu.rs:537-548`) — and if that retry's `writev`
    succeeds the future is `Ready` and `block_on` returns immediately
    (`src/executor.rs:107-110`) with the registration still armed and undrained.
    Nothing holds its token any more, so `Drop for AsyncTcpStream`
    (`src/net.rs:463-475`) has nothing to cancel, the lease is never released, and
    `close` never runs. Whether the retry lands before or after the CQE is drained
    is a pure timing race, which is the 33–60% rate. The readv sibling of the same
    test never shows it because its peer (`tests/vectored_io.rs:279-286`) writes
    and returns instead of waiting for EOF, so a retained lease is invisible
    there; the writev test is simply the only test that makes lease retention
    observable. No timeout was raised and no test was skipped, ignored or deleted;
    (b) was exonerated by the stash control above, and the gate was re-run.
    2026-12-26：epoll 全量套件（`--no-fail-fast --test-threads=1`）里按既有速率再中
    一次（`owner drop left a receive operation live: left: 1, right: 0`，现断言行
    tests/quic_tests.rs:301），测试未改、同批唤醒登记重构行为等价（`CoreHandle::wake`
    调用序不变）；处置仍为 #41 的测试自身竞态，设计改动见
    `tasks/epoll-pending-op-not-drained.yaml`。

    **Cause proven by measurement.** A temporary probe — an `Arc::strong_count`
    read of the descriptor identity in `Drop for AsyncTcpStream`, plus a print at
    every readiness arm and at `release_descriptor_lease` — turned the mechanism
    above into an arithmetic invariant over 6 standalone runs on an idle VM:
    `refs at drop = 1 + (arms - lease releases)`. Every hanging run reported
    `refs=2` with `arms/takes/releases` of 193/193/192, 61/61/60, 63/63/62,
    135/135/134 and 125/125/124; the single passing run reported `refs=1` with
    236/236/236. So on a hanging run exactly one lease — always the last arm's —
    outlives the stream, and `close(2)` is therefore never issued: the cause is
    confirmed at the point of failure rather than inferred from the design. The
    probes were removed before the fix was committed.

    **Fix.** `Runtime::block_on` now retires the registrations its completed
    future abandoned before it returns (`retire_abandoned_registrations`,
    `src/executor.rs`). A readiness poll is a pure wakeup registration: it carries
    no payload, so once the stream takes the token back and the retry succeeds
    nothing will ever await it, yet its descriptor lease is released only by its
    terminal completion. That completion has normally been posted already by the
    time the future finishes — the successful `write(2)`/`writev(2)` that ended the
    wait is itself a kernel entry, and with `DEFER_TASKRUN` the completion task
    work for the poll runs on kernel entry/exit — so the first drain retires it,
    with a bounded three-turn `park_timeout` park covering the case where the
    kernel has yet to post it. The two identical drain-and-deliver blocks in
    `block_on` were folded into one helper (`drain_and_deliver`) rather than copied
    a third time. Verification, same probe re-run after the fix: 6/6 runs `rc=0`
    with `releases = takes` every time (273/273/273, 257/257/257, 243/243/243,
    160/160/160, 263/263/263, 249/249/249) — every lease retired — and then the
    card's acceptance loop: **30 consecutive `--test-threads=1 --exact` runs with
    0 hangs** (0–1 s each) plus 3 full `vectored_io` binary runs clean in ~3 s.
    Note what the probe shows and does not: `refs` is still >1 at
    `drop(writer)` on 5 of those 6 runs (60 on one run), because the probe fires
    inside the future, *before* the retire pass. The stream's own drop cannot close
    the fd there; the retire pass is what closes it before `block_on` returns, and
    the test's `peer.join()` runs after that.

    The card had warned that a `block_on`-only drain cannot be the whole answer,
    because "the worker loop and the shutdown path also stop with an armed
    registration". That objection is refuted by the data-plane driver's own code:
    the `MultiCoreRuntime` worker loop drains continuously and does not park
    between a task's poll and the next completion, and its escalated shutdown
    already calls `cancel_all()`, flushes, and then parks and re-drains until
    `pending_operation_count() == 0` (`src/multicore.rs:836-844`), with the ordinary
    drain exit gated on the same counter (`:937`, `:1000`). That counter — the same
    one this fix consults — is exactly "the shard still owes work", so the data
    plane was already retiring to quiescence before stopping; only the
    control-plane compat wrapper returned without that step. The lease semantics
    (`RegisteredDescriptor::lease()` cloning rather than `dup(2)`, so that fd
    ownership follows op retirement) are deliberately left alone: making the lease
    submission-scoped instead of completion-scoped would change the lifetime rule
    for every operation, which is a larger decision than the defect measured here.
    Residual, recorded rather than hidden: a registration whose completion never
    arrives (an armed read poll on a socket that never becomes readable, dropped by
    the completed future) still holds its lease until the runtime itself is
    dropped, which is where every lease is released. Tracked by
    `tasks/vectored-writev-armed-registration-fd-leak.yaml`. Review follow-up #5
    ("io_uring terminal cleanup is duplicated across completion paths") is the
    same hazard seen from the other side.

    **Pinned deterministically** (card `tasks/live-balance-invariants.yaml`,
    2026-11-11). This finding was 33-60% flaky because the only oracle was an
    `Arc::strong_count` probe that no longer exists. Two permanent oracles now
    cover it: (a) mid-stream, the descriptor-lease ledger equation fires at
    every drain/park tail in debug builds (a terminal path that clears
    `descriptor_leases[slot]` without the paired release count fails
    immediately); (b) at quiescence,
    `tests/shutdown_quiescence.rs::
    pending_udp_shutdown_reclaims_socket_leases_quiescently` runs a
    pending-UDP-socket shutdown through `assert_quiescent!` and fails on
    `descriptor_leases_held != 0` / `pending_ops_live != 0` or on open-fd
    growth after the runtime is dropped. The mechanism was proved by mutation
    in both directions before landing: removing the mio drain take's
    `op_released()` count -> `pending op ledger imbalance at mio drain tail:
    acquired=1 released=0 in_flight=0` on the first completed op; removing
    `release_descriptor_lease` from the io_uring fused drain -> the quiescence
    test fails with `descriptor_leases_acquired=8 released=4 held=4`. The
    residual recorded above (a never-completing abandoned registration holds
    its lease until runtime drop) stays *invisible* to the mid-stream equation
    by design — the entry remains in the table — and is caught only by the
    shutdown half; that asymmetry is documented next to the counters.

    **Residual closed structurally** (card `tasks/readiness-typestate-pilot.yaml`,
    2026-11-12). The residual recorded two paragraphs up — "a registration whose
    completion never arrives still holds its lease until the runtime itself is
    dropped" — is the DECISION_LOG 2026-10-17 row's own overturn clause firing
    ("a real workload abandons never-completing registrations repeatedly within
    one runtime's life"). It is now closed by making the abandonment
    unrepresentable instead of mitigated: `rust_miniss::io::arm_readiness`
    returns a linear `ReadinessArm` guard that *is* the registration, and
    dropping it without awaiting it retires the arm through the backend's single
    terminal-reclaim point (`CpuIoState::cancel_and_discard`), or — off the
    owning shard — through the owner's bounded inbox
    (`CoreMessage::CancelIoToken`, whose sender this card supplies). The guard
    adds no counters of its own, so one arm stays one `lease_acquired` +
    `op_acquired` and exactly one of each at retirement. Pins:
    `tests/readiness_guard_abandon.rs` (drop-without-await retires: mutation
    "drop no longer retires" fails on `lease reclaims left: 0 right: 1`; a
    backend double-count mutation fails the drain-tail equation with
    `acquired=1 released=2 in_flight=0`; awaiting a ready arm releases exactly
    once) and `tests/readiness_guard_cross_thread.rs` (foreign-thread drop routed
    through the owner shard under `assert_quiescent!`; mutation "remove the
    owner-shard route" fails the bounded shard-side wait with `held: 1,
    live: 1`; an unroutable drop is counted, not silent). Both legs were run, not
    just the host one: kqueue 8/8 and Linux 7.2.12/io_uring 10/10 consecutive
    `--test-threads=1` runs (container needs `seccomp=unconfined` for
    `io_uring_setup`), and the io_uring leg earned its keep on the first run — it
    rejected an instantaneous post-drop ledger assertion that only holds for the
    readiness backend, because io_uring releases at the cancellation CQE. The
    observation became a bounded wait (`wait_for_arm_release`) plus a
    `keep_shard_awake` sibling, since a Linux worker's own parking wakeup poll
    shares the same ledger and would otherwise make the exactly-once window
    framable only by luck. `mio_poll` and `uring` share one guard implementation —
    there is no per-backend guard code to drift. **Migration follow-up
    (2026-11-12):** the QUIC poller's POLLOUT arm is now migrated to the guard
    (`src/quic.rs::MinissUdpPoller`), with an opt-in `RetirementReservation`
    route that preserves its pre-submit retirement-lane admission control; the
    poller's hand-written `Drop` is gone. The two remaining production
    `submit(Op::PollAdd)` sites are recorded as **non-fitting, with the argument
    in code and DECISION_LOG**: `src/multicore.rs::arm_wakeup_poll` (its
    completion is consumed by the event loop's drain, and findings #40 requires
    the token to stay installed through the bounded reap so the drain retires it
    — a guard `Drop` would move that accounting moment) and
    `src/quic.rs::MinissUdpSocket`'s POLLIN recv arm (`poll_recv` takes `&self`
    on a `Send + Sync` shared socket, so a linear guard has no lock-free home).
    The pilot's seam is therefore no longer the only guarded path, and the two
    exceptions are explicit rather than silent.

44. PR #3's macOS SIGPIPE regression
    (`io::mio_poll::mio_regression_tests::disconnected_socket_write_returns_error_without_sigpipe`)
    could not pass on any macOS host: the child asserted `setsockopt(SO_NOSIGPIPE)`
    after dropping the socketpair peer, and a disconnected AF_UNIX socket rejects
    the option with `EINVAL`. The PR's own verification notes say macOS/kqueue
    checks were not run. Fix: set the option before the peer is dropped (the
    production path in `net.rs` was always correct — it sets the option on a live
    stream at construction). Verified with a standalone socketpair reproduction:
    option set succeeds before the peer close and fails with `EINVAL` after it.

45. **io_uring `io_slots` grows unboundedly with cumulative op count** (found
    2026-10-30 while chasing the gcloud benchmark's 191 MiB RSS). Idle server
    RSS is 8.8 MiB — the eager pre-allocation arithmetic (TaskArena 65,536
    slots + queues + ring + slab) is fully accounted for and innocent. Under
    load, RSS grows LINEARLY with cumulative requests: 8.8 → 153 → 301 → 594
    MiB at 0 → 0.7M → 1.5M → 3.0M cumulative requests (~200 B/request ≈ 2
    ops/request × ~100-150 B per IoSlot). Root cause: `IoToken::next_from`
    issues monotonically increasing ids, `CpuIoState::ensure_capacity`
    (src/cpu.rs:247-260) grows `io_slots` to the highest index ever issued,
    and completed slots are cleared but their indices are never reused. This
    is the io_uring sibling of the mio token/slot unbounded-growth defect
    fixed in `2d3e6ce` (reusable slots + monotonically unique mio tokens);
    the uring side was never covered by that fix — pattern P3 (accounting/
    ownership asymmetry) again, per docs/review/defect-forensics-2026-10.md.
    At production rates this OOMs in hours-to-days. Fix direction: recycle
    cleared IoSlot indices through a free list (mirroring the PendingOp slab)
    or adopt generation-packed slot reuse. A production server at 100k rps
    would hit ~2 GiB in under 3 hours.

    **Resolved** (branch `fix/uring-io-slot-recycling`). The uring backend now
    packs the public `IoToken` id as `(generation << 32) | cpu_slot_index`
    and keeps a shard-local recycle pool of cleared identities
    (`UringBackend::free_io_slots`, fed by the new
    `IoProvider::recycle_io_slot` hook that `CpuIoState`'s consumption paths
    call). A slot index is reissued only after its completion was consumed
    and its cpu-side slot cleared, under a bumped per-slot generation, so
    stale-token rejection (`live_slot`, backend cancel matching) keeps
    working; kernel CQEs are unaffected (their user_data remains the slab
    identity `pack_slot(slab_idx, slab_generation)`). Fresh indices
    (generation 1) are consumed only when the pool is empty, so
    `CpuIoState::io_slots` tracks peak in-flight operations instead of
    cumulative operations. The same discipline applies to the shard parking
    poll (never prepared, released directly) and to orphaned multishot-accept
    queues (dropped at terminal CQE so a recycled index cannot inherit
    queued descriptors). The mio/kqueue backend is deliberately untouched: it
    already received its own fix in `2d3e6ce`, and its tokens stay monotonic.
    Evidence (OrbStack Ubuntu, kernel 7.2.12-orbstack, 7 vCPU,
    `MINISS_URING_ENTRIES=1024 http_echo --cores 1`, `wrk -t1 -c8`):
    pre-fix `main` (`ade84c1`) grew 8,800 → 167,712 → 333,192 → 660,348 KiB
    at 0 / 0.82M / 1.66M / 3.34M cumulative requests (~196 B/request), while
    the fixed branch measured 8,824 → 8,892 → 8,896 → 8,896 KiB at the same
    stages and stayed flat through 6.71M cumulative requests (8,912 KiB),
    including a post-load idle re-check. `cargo test --lib` passes on macOS
    (163) and io_uring Linux (168), the four new uring
    `slot_recycling_tests` plus five new cpu-state release-discipline tests
    cover the double-release and stale-generation guards,
    `MINISS_IO_BACKEND=epoll cargo check --lib` compiles, and the serial
    stress gate passes with no leftover processes. Residual: an index whose
    op was abandoned while its terminal CQE never arrives (cancel SQE
    rejected after the op already completed) still waits in the discarded
    state; that is the pre-existing terminal-cleanup asymmetry of ledger
    follow-up #5, now bounded by abandoned-op count instead of cumulative
    operations.
46. **Multi-worker executor-loop spin pathology** (found 2026-10-31, healthy-regime
    OrbStack rerun after the VM-hang fix — see #45 context). With the environment
    proven healthy (probe µs-class; monoio/compio/tokio all 388-403k rps), miniss
    still collapses cross-worker: 0.58x monoio / 0.57x tokio at 32 connections
    (226-230k vs 388-403k), p50 2x, p99 4-5x vs monoio/compio. Mechanism, measured
    on one instrumented ka32 probe: **the executor turn loop spins instead of
    blocking** — busy_rounds/polled ≈ 17-18:1 (17 loop iterations of flush/CQ-ring
    checks per polled task), parks collapse to ~8k/s with only ~91 ms/s parked per
    worker. SO_REUSEPORT distribution is even (5/7 workers at 9.5-9.7 s CPU per
    10 s), so the cost is per-worker loop overhead: the spin floor burns ~1 core
    per worker (~6 cores total at 230k rps) and oversubscribes the box against the
    co-located client. CPU per 10k requests: miniss 256.8 ms vs monoio 56.6 ms
    (4.5x). At 1 worker the same loop amortizes well (cloud shell: miniss 117.0 vs
    monoio 124.3 ms/10k — the MORE efficient runtime), so the pathology is specific
    to the multi-worker low-per-worker-event-rate topology. glommio degrades on the
    same box too (0.47x monoio). Fix direction: adaptive blocking — when the CQ
    peek is empty AND the ready queue is empty, wait in `io_uring_enter` (or shrink
    the busy-round budget by per-worker event rate) instead of re-checking; the
    existing metrics counters (busy_rounds, parks, park_time) already carry the
    signal. Classification: design trade (MAX_BUSY_ROUNDS=96 spin floor tuned for
    1-worker saturation) that becomes a defect at multi-worker low-rate topologies.
    First-class: it means every published multi-worker number from this runtime
    predates a real scaling bug.

    **#46 溯源补记(2026-10-31,git 法证):**
    - **何时**:无条件阻塞是 2025 原始行为(`6221496`);自旋形循环分三步进入——
      `f5721c3`(2026-06-27,"two-level event loop (monoio pattern)",内层循环
      + MAX_BUSY_ROUNDS=64,park 降级为例外)、`70db335`(2026-07-01,park
      超时 →100µs)、`c749821`(2026-07-01,64→96 + drain 限额 + flush 算作
      work_done)。
    - **为什么**:每一步都是 1-worker 饱和/8 核 c100 场景的实测优化
      (`f5721c3` 验证点每 worker ~95-190k 事件/秒,事件间隔 5-10µs < park
      往返;2026-07-13 探针在 4-worker×800 连接饱和下 96 确实胜 48:
      855k vs 830k)。7-worker×32 连接把每 worker 事件率压到 ~30-50k/s,
      事件间隔(~20-30µs)> 单轮成本(~1µs),96 轮预算持续重武装——
      属于"多 worker 加入被单 worker 调优的循环"的涌现交互,单一最责任
      提交为 `f5721c3`。
    - **为什么 gate 没拦**:唯一的 gate 内基准 `bench-smoke` 自 `8c4d1d7`
      (2026-07-12)起硬编码 `HTTP_CORES=1`——1 worker 下该循环是最好的
      运行时,结构性看不见;多 worker 运行发生过(2026-07-14/15,
      HTTP_CORES=4)且低连接败象已现(ka32 378-400k vs monoio 457-493k),
      但 summary.csv 无 CPU 列、单轮、共享 VM,败因被归为尾部不稳/污染;
      `busy_rounds`/`park_total_us` 计数器自 2026-07-01 存在,唯一的断言
      只有 `parks > 0`(metrics_aggregation.rs:205,215)——一条
      park/busy 比率断言第一天就能标红 #46。
    - **修复兼容性**:`f5721c3`/`c749821` 保护的是饱和时的 syscall 率
      ("inner loop typically submits once via park",33.5 completions/
      syscall)。自适应阻塞只在 CQ peek 与 ready 队列同时为空时让出——
      负载下二者很少同时空,饱和路径逐字节不变;先例 `6ffc0fc`(2026-10-18)
      已对 draining 空闲路径做过同类修改而未触碰忙路径。
    - **修复(2026-10-31,`fix/multiworker-adaptive-blocking`)**:溯源后机制
      定位到 `c749821` 的 flush-as-work 尾路径(multicore.rs 内层循环末尾):
      `!work_done && pending_submission_count()>0` 无条件把一次 flush 记为
      work_done,而 uring `flush()` 低于批阈值(默认 61)时是 no-op——于是
      "有 SQE 未提交"本身成了永真的 work,循环在事件间隙以 ~1µs/轮重扫空队列,
      直到 96 轮 backstop。实测配对探针(orb 7-worker ka32,多对交替):pre 修复
      busy_rounds/polled 25-26:1(95% 的 busy 轮是 no-op flush)、CPU
      214-243ms/10k、parks 7-8.5k/s/worker;post 修复 0.09-0.10:1、CPU
      62-67ms/10k(monoio 参考 56.6)、parks 20-22k/s/worker、parked ~810ms/s/w,
      rps +48-70%(225-333k),p50 减半,p99 配对无回归。1-worker(k32)3 对:
      rps +6-10%、CPU -9%、p50 改善,p99 从 310-567µs 移到 374-755µs——事件驱动
      阻塞用亚毫秒尾抖动换掉烧核自旋,与 monoio/glommio 同型。修复 = 删除
      flush-as-work 分支 + busy_rounds 语义重定义(只计有真实工作的轮:CQE/
      任务/消息/定时器;空检查轮直接进 park)。gate 补齐:
      `bench/scripts/park_efficiency_check.pl`(busy/polled≤5 且 parks>0,无
      metrics 即失败),接进 bench_http.sh 多 worker miniss 路径 + `just
      bench-multicore`;实测在 main 上标红(15-48:1)、在修复上通过(0.03-0.14:1)。

47. Performance defect class: O(n) admission cost invisible to the
    smoke/keep-alive gates. `TaskArena::insert_external` evicted the admitted
    slot with `free.retain(...)` — an O(|free|) linear scan per admitted task
    against a free structure that holds all 65,536 slots at arena creation
    and stays near capacity on churned shards (completion/cancel re-queue
    through `remove`). Admission runs on every spawn (CoreMessage::Task,
    `drain_local_spawns`), so a 20k spawn storm paid ~1.3e9 scan steps.
    Found by the T3 per-connection lifecycle microbenchmark plus sample/perf:
    93.8% of core-thread samples in the macOS 20k-spawn storm, 99.44% on
    Linux io_uring perf, spawn baseline 104.6 µs/task vs tokio 0.6 µs
    (175x), ~200 µs per connection on churn workloads — the root contributor
    to the hyper close-churn collapse (发现 C) and the QUIC T3 FAIL.
    Reproduced on `fix/task-arena-admission-cost` pre-fix: 104.445-130.760
    µs/task vs tokio 0.296-0.528 µs (ratio 201-354x), macOS sample 670/679
    core-thread samples inside `insert_external`. Fixed with an indexed free
    structure (`free: Vec<u16>` + `free_pos: Vec<u32>`, one swap_remove per
    admission; DECISION_LOG 2026-10-31 row); post-fix 0.493-0.709 µs/task,
    ratio 1.9x. The gate gap: no spawn-heavy cost assertion exists —
    `bench-smoke` (5 s keep-alive HTTP, HTTP_CORES=1) and the keep-alive
    matrices never grow admission pressure, so a 175x admission regression
    shipped green. Follow-up (proposed, deliberately not implemented here):
    a T5-style spawn-budget assertion — bounded µs/task on the 20k
    interleaved storm, compared against a same-machine baseline the way
    `bench-smoke` compares HTTP throughput/p99. Coordinator note: the hyper
    /framer close32 re-measurement happens on the merged result, not on this
    branch.

48. **Orb VM kernel update breaks three multishot recv tests on `main`**
    (found 2026-10-31, `feat/uring-feature-knobs` spot-check). On
    OrbStack kernel `7.2.12-orbstack-00394-gbecdd6130068` (built 2026-10-22,
    newer than the kernel the 2026-10-29 multishot row was validated on),
    `MINISS_IO_BACKEND=io_uring cargo test --lib -- --test-threads=1` fails
    with `pending op ledger imbalance at io_uring drain tail:
    acquired=1 released=0 in_flight=0` in exactly three tests:
    `multishot_cancel_republishes_held_buffers_and_signals_termination`,
    `multishot_peer_close_posts_eof_marker_and_releases_the_slot`,
    `multishot_ring_exhaustion_terminates_arm_and_republishes_on_pop`.
    Baseline comparison: identical failures on `main` at b96cb24 (182
    passed / 4 failed; `quic::tests::cross_shard_socket_drop_retires_under_
    full_inbox_pressure` also failed once per branch, flaky), so the
    regressions predate the feature-knob work and are environmental
    (kernel/VM), not code. The net-level multishot round-trip tests and
    `multishot_capability_requires_buffer_ring_and_kernel_support` pass on
    the same kernel, so the defect is narrow. Backend recorded per test
    hygiene: io_uring backend, OrbStack arm64 VM. Do not mask by weakening
    the ledger assertion; re-run on a clean kernel (gcloud 6.18+) or after
    the next OrbStack kernel update before treating it as a code defect.

49. **QUIC fd-count oracle flake: parallel-in-binary runs only, inherited
    from the QUIC lifecycle branch** (found 2026-10-31 during the
    `feat/quic-service-lifecycle` ff-to-main sanity pass; recorded, not
    fixed). Two tests use the process-wide open-fd-count oracle in
    `tests/common/quiescent.rs` (`QuiescenceGuard`, FD_TOLERANCE = 2) while
    sibling tests in the same binary hold their own runtimes' descriptors:
    (a) `quic_shutdown_props::guard_drop_reports_drain_outcome` — known
    inherited flake recorded at merge time (fails only parallel-in-binary;
    passes `--test-threads=1`); (b) same class, observed the same day:
    `quic_acceptor_props::inv4_metrics_fold_and_generator_truth` —
    `inv4: open fd count grew 7 -> 11` under the default parallel harness,
    passing `cargo test --test quic_acceptor_props -- --test-threads=1`
    (8/8) and passing in a combined four-binary run minutes earlier. The
    oracle counts the whole process's fds, so a sibling test's live runtime
    (its acceptor sockets and descriptor leases) lands inside the measured
    window of another test's guard; the +2 tolerance cannot absorb a
    sibling runtime's endpoint pair. Platform: macOS/kqueue, release.
    Not a leak signal in the guarded code — each guarded runtime is fully
    dropped before the assert; the growth is the sibling's, transiently.
    Fix belongs to the oracle, not the tests (shard-local fd accounting or
    serializing the guard across the binary), and is out of scope here.
    Both tests are green single-threaded; do not weaken the guard's
    assertion or raise the timeout to mask this.

50. **QUIC real-leg termination snapshot retains timers on macOS/kqueue**
    (found 2026-11-07 during the `fix/grpc-shutdown-evidence` branch's
    `just check` run; reproduced on clean `main` (695e00b) with the branch's
    src changes stashed — pre-existing, not introduced by that branch, and
    that branch does not touch QUIC paths). Test:
    `quic_lifecycle_props::real_flavor_schedule_integrity_and_quiescence`
    (`tests/quic_lifecycle_props.rs:884`, `--test-threads=1`); assertion
    "quic props real leg: non-zero snapshot" fires with residual
    `timer_count: 1` (sometimes 2) in `CoreTerminationSnapshot` while every
    lease/pending-op counter is perfectly balanced (acquired == released).
    Deterministic across ≥9 consecutive runs on macOS/kqueue; not exercised
    by Tier 1. Suspected direction (unverified): a quinn driver or keep-alive
    timer registered through the miniss timer wheel whose owner is dropped
    during force-escalated shutdown without a wheel `cancel`, or a wheel
    entry whose cancellation is skipped on the quiescence path. Recorded per
    the findings contract: do not weaken the zero-snapshot assertion to get
    green; fix belongs to the QUIC driver shutdown path or the timer-wheel
    cancel accounting.
    Addendum (2026-11-07, `fix/grpc-shutdown-evidence` branch): the same
    `quic_shutdown_props::guard_drop_reports_drain_outcome` test also failed
    ONCE under `--test-threads=1` ("connection not accepted" panic on a
    miniss worker thread, then drain outcome TimedOut != Drained) while
    release builds ran concurrently; 3/3 green immediately after on the same
    tree and the branch touches no QUIC path. The "parallel-in-binary only"
    claim above is therefore not absolute — treat the fd oracle as
    load-sensitive, not merely parallel-sensitive.

51. **`quic_tests::dropping_owner_socket_drains_pending_receive` exhausts its
    bounded retirement wait under full-matrix load** (observed 2026-11-07
    during the timer-residual batch's `--no-fail-fast` full run; 5/5 green on
    immediate serial rerun and untouched by that batch's diff — the owner
    same-shard retirement path it exercises is disjoint from the timer
    routing added there). The test allows 10 × 10 ms park+drain iterations
    for the retired receive op to surface; under back-to-back suite load the
    propagation once exceeded that window ("owner drop left a receive
    operation live: left: 1, right: 0", tests/quic_tests.rs:237). Recorded
    per contract: do not widen the retry window to mask it; if it recurs,
    make the wait deadline-driven with a diagnosable timeout message instead
    of a fixed iteration count.
    ROOT-CAUSED & FIXED (2026-11-07, same branch): the residual mechanism is
    a `SleepFuture` registered on a shard's wheel but dropped on a foreign
    thread — `cancel_timer_waker`'s `with_current_timer` yields `None` off the
    owning thread and `unwrap_or(false)` silently abandoned the cancel,
    stranding the entry in the origin wheel. Reproduced deterministically in
    ONE run by `tests/timer_residual_probe.rs` (foreign-drop probe RED with
    timer_count=1; owner-drop and natural-expiry controls GREEN), then fixed
    by routing foreign cancels to the origin shard via the new bounded
    `CoreMessage::CancelTimer` (same owner-routing shape as
    `CancelIoToken`). Probe GREEN after the fix; `quic_lifecycle_props` went
    from deterministically failing (9/9 runs) to 5/5 stable. The
    "load-sensitive" behaviour of the original failure is explained by which
    threads happened to drop quinn's driver/connection timers; the mechanism
    itself was deterministic all along.

52. **`guard_drop_reports_drain_outcome` fixed bound breaks under real network
    impairment — chaos-verified oracle principle** (2026-11-08, chaos leg
    experiment A: `tc netem` 10ms±5ms + 1% loss on loopback, OrbStack VM,
    io_uring backend): drain published at 10.49s, past the test's bound —
    but it DID publish, and process teardown was clean (no leak). Combined
    with finding #49 (macOS load-sensitivity), the failure class is "fixed
    bound as assertion" rather than a runtime defect. Disposition per the
    chaos-oracle principle (scripts/chaos/README.md): chaos legs assert
    eventual completion + ledger-zero, with bounds as parameters; the normal
    leg keeps its original bound (not widened to hide anything). The chaos
    case is load-bearing evidence, not noise.

53. **`MultiCoreRuntime::join` has no bounded variant — unbounded wait while
    a shard is frozen** (2026-11-08, chaos leg experiment B:
    `tests/chaos_shard_freeze.rs` constructs a 5s single-poll freeze
    deterministically, user-space only): during the freeze
    `shutdown_with_timeout` escalates and returns within its bound, but
    `join` cannot complete until the frozen poll returns. No data leak
    (snapshot fully zeroed after the freeze ended); the gap is the missing
    bounded join. **FIXED 2026-11-08**: `join_with_timeout(timeout)` landed
    (two escalation windows of the caller's budget, handles retained on
    timeout so a later bounded join still succeeds once the freeze ends; the
    fixed-`SHUTDOWN_JOIN_TIMEOUT` `join` remains as the convenience form).
    Re-characterization of the original report: `join` was never literally
    unbounded — it was bounded by an invented 10s constant the caller could
    not control; the defect was the missing *caller-controlled* bound. The
    chaos probe now pins the fix (join must return `Err` within 2×budget
    mid-freeze and succeed after it), replacing the former known-gap
    observation.
54. **lib test fd-table assertion races under parallel test threads**
    (2026-11-08, macOS/kqueue, first observed on this branch's Tier-1 run):
    `io::accept_ownership_tests::accepted_descriptor_closes_when_completion_is_dropped`
    (`src/io/mod.rs`) asserts a *global* fact (`fcntl(raw, F_GETFD) == -1`)
    right after dropping the `CompletionKind::Accept`. Under `cargo test
    --lib` parallel threads, a sibling test can recycle the descriptor
    number between the drop and the fcntl, flipping the assert to
    "fd still open" (observed once: `left: 0, right: -1`). Characterized,
    not rerun-until-green: the single test alone passes deterministically,
    and one full-suite rerun passed 202/202 — the failure class is fd-number
    recycling by concurrent tests, not a retirement regression (`src/io/`
    untouched by this branch's working tree). Disposition: recorded as
    test-hygiene debt (same class as #49/#51: process-global state asserted
    without isolation); if it reproduces, isolate via an fd-table mutex
    shared by fd-probing tests or probe a reserved fd number above the
    sibling-recycle range — do not widen any bound.

    **修复记录（2026-12-27，fixed）**：根因就是探针依赖进程全局的 fd 号——
    并发 lib 测试可在 drop 与 `fcntl` 之间复用该号（实测 macOS 全量并行
    `cargo test --lib` 300 次失败 5 次，另两次 1/35，均恰为
    `left: 0, right: -1`）。修法是把 oracle 换成与 fd 号无关的内核状态：测试
    用 `socketpair` 持有两端，把一端交给 `CompletionKind::Accept`，drop 后对
    另一端 `recv(..., MSG_DONTWAIT)` 必须返回 0（EOF）——只有对端描述符真的
    关闭才会 EOF，兄弟测试复用数字不改变这对 socket 的状态。
    `src/io/mod.rs` 的测试辅助 `test_support::{socket_pair, peer_is_closed}` 供
    三处同型断言共用（`accept_ownership_tests` 与 `io::uring::tests` 的
    `multishot_accept_cancel_discards_late_success_cqe`、
    `accept_burst_is_bounded_to_listener_backlog_and_overflow_closes_fd`；后两者
    原先同样以 `fcntl(F_GETFD) == -1` 断言已关闭 fd，在 Linux 并行 lib 测试下
    是同一竞态）。确定性 pin：原测试本体；变异（`drop` 换
    `std::mem::forget`）单跑 0.00 s 按名失败。证据：修复后 macOS 全量 lib 并行
    连跑 1000 次 0 失败（修复前 300 次 5 失败），VM io_uring 三个用例与 VM
    epoll `accept_ownership_tests` 均通过，clippy `--all-targets -D warnings`
    干净。

55. **`SleepFuture::drop` 在核对 owner 前先取消当前线程 wheel** (2026-11-08,
    review of `695e00b..e01780e`): `TimerId` 只编码 wheel-local slot/key/
    generation，不含 shard 身份。两个 shard 各自 mint 相同 ID 时，在 shard A
    注册的 `SleepFuture` 在 shard B 上 drop 会先命中 B 的 wheel 并取消 B 的
    无关 timer，且 A 的清理被跳过。修复：`cancel_registration` 先比较
    `origin_thread`，owner 就地 `cancel_timer_waker`，非 owner 走既有 bounded
    `CoreMessage::CancelTimer` 回源；foreign repoll 也先回源旧注册再重新注册。
    确定性 pin：
    `timer_residual_probe::foreign_sleep_drop_does_not_cancel_colliding_local_timer`
    （旧实现 RED，修复后 GREEN）。

56. **gRPC “drained” 可早于连接/子任务终结** (2026-11-08, review of
    `695e00b..e01780e`): accept loop 的独立 drain timer 触发时 `DoneGuard`
    先 drop，而 connection task 的 grace timer 可能更晚才过期；
    `serve_with_shutdown` 在外层 timer 到期时直接返回 `Ok(())`，即使没有
    确认完成。修复：完成所有权覆盖 accept / connection / Hyper child 三层；
    `serve_with_shutdown` 改为等待 `wait_stopped()` 的 watch 真正关闭，不再
    用外层 deadline 冒充成功。Pins：
    `grpc_engine_matrix::engine_shutdown_waits_for_inflight_handler_drop`
    （pending handler 的 drop 必须发生在 server 完成之前）、
    `grpc::tests::server_completion_waits_for_hyper_children`（accept/
    connection 退出后 watch 仍须保持打开）。

57. **`start_on` 的 owner 臂构造配方 panic 逃出任务隔离并杀 worker**
    (2026-11-08, review of `695e00b..e01780e`): `CoreMessage::StartTask` 在
    `DetachedTaskFuture` 创建之前执行 `(factory)()`，不在 `execute_tasks`
    的 panic 边界内；foreign `start_on(0, || panic!())` 会终止 worker，而
    owner-local 调用在父任务的受保护 poll 内。修复：owner 收件时
    `catch_unwind` 构造配方，panic 只记日志并继续；本地路径保持“panic 到
    调用者”的语义（调用者已是受保护任务）。Pin：
    `multicore_tests::start_on_constructor_and_poll_panics_leave_owner_alive`
    （构造/每-poll 两条路径，旧实现 RED）。

58. **Timer cancel 回源路由失败仅 `tracing::debug` 可观测** (2026-11-08,
    复审记录，非本次回归): `build_timer_cancel_outbox`
    (`src/multicore.rs:505-510`) 在 inbox 满 / worker 已退出时只打 debug
    日志。本次 `SleepFuture::cancel_registration` 把 foreign repoll 也并入
    该路由，依赖面变宽。处置：won't-fix（维持 debug）——语义安全（条目
    自然到期唤醒死 waker，仅终止快照计数滞后，findings #50 家族），bounded
    inbox 背压下升级 warn 会造成日志风暴；MUST #9 的"可观测"由该日志
    + 终止快照 timer 计数残差共同满足。若未来出现真实残差泄漏证据，
    改为 per-shard 计数器（SPMR slot）而不是提高日志级别。

59. **`origin_thread` 是 wheel 所有权的代理身份：同线程换轮仍会误取消**
    (2026-11-08, MiMo 复审 R1 finding 3): `cancel_registration`
    (`src/timer/sleep.rs:48-56`) 以 `origin_thread == current().id()` 判定
    owner；同一线上先在 guard/wheel A 注册、再进 guard/wheel B 后 drop，会
    按当前 TLS wheel（B）取消——与本次 foreign pin 修掉的碰撞同形。生产安全：
    每 worker 只有一个 `&mut self.timer_wheel`（`src/multicore.rs` 各 enter
    站点）。处置：won't-fix（随 `TimerId` 携带 shard/wheel 身份一起收敛，
    见 DECISION_LOG 2026-11-08 推翻条件）。探针形状（留档，**当前实现上
    RED，修复前不得入套件**——MUST NOT #9 顺序：先修后留探针）：同线程
    guard/wheel A 注册、换 guard/wheel B（B 持同号条目）、drop、断言 B
    `pending_count` 不变。

60. **scoped wrap 的强制 drop 顺序未承诺：`_done` 可能先于 handler future
    drop** (2026-11-08, MiMo 复审 R1 finding 4): `src/hyper_rt.rs` 的 select
    wrap 在协作取消路径上顺序安全（`fut` 临时量先于块尾 `_done` drop）；但
    强制 drop（关停升级、`LocalSpawnContextGuard` 清 spawn 队列）时二者
    捕获/局部绑定的 drop 顺序无断言无文档。若 `_done` 先 drop，watch 可在
    handler future 仍存活时关闭。生产影响≈0（teardown 已在进行）。处置：
    won't-fix；若“完成 ⇒ 所有 handler future 已 drop”升级为严格承诺，补
    drop-record 探针（drop 挂起中的 wrap、断言 handler drop 先于 watch
    关闭）并把 wrap 改成显式 struct 固定 drop 顺序。

61. **fatal accept 退出的 sibling-stop 无 pin** (2026-11-08, MiMo 复审 R1
    finding 2): accept loop 退出后 `stop_tx_core.send(())`
    (`src/grpc.rs:771-774`) 广播 stop 是本次新增的协议行为（必要性：drain
    timer 移除后无此行为，死 shard 会永久撑开 done watch、
    `serve_with_shutdown` 无限挂），已按 MUST NOT #10 登记于任务卡，但公共
    API 无法制造 fatal accept error，暂无失败 pin。处置：open——pin 需要
    listener 故障注入 seam（立项深挖；禁止为此悄悄加测试后门）。若该
    seam 长期不立项，则该行为只能作为 best-effort 健壮性而非承诺对待。

    **修复记录（2026-12-27，fixed）**：seam 落为两个公开 API（已登记 DECISION_LOG，
    不是测试后门），故障由 OS 自己产生：
    - `AsyncTcpListener::from_std(std::net::TcpListener)`（`src/net.rs`）：收养调用者
      已经 bind 好的 listening socket，不再 bind/listen、只设 `O_NONBLOCK`；附语义
      映射表。钉：`tests/tokio_io_native.rs::
      tcp_listener_from_std_adopts_a_bound_socket`（收养后经同一 readiness 路径真实
      回环 accept/echo）。
    - `MinissGrpcServer::serve_with_listeners(listeners: Vec<AsyncTcpListener>, factory)`
      （`src/grpc.rs`）：每核一个调用者提供的 listener，其余行为（有界启动握手、
      每核 factory、drain、fatal-accept sibling stop）与 `serve` 完全相同；`serve`
      内部重构为 `serve_inner` 共用同一段代码而非复制。附语义映射表。
    - 故障注入方式：把一个 `bind(2)` 过但未 `listen(2)` 的 socket 交给 shard 1，
      `accept(2)` 返回 `EINVAL`（Linux 与 macOS 实测均为 22），对 gRPC accept loop
      是致命错误（`is_transient` 不含它）。
    - 钉：`tests/grpc_engine_matrix.rs::
      fatal_accept_error_on_one_shard_stops_the_siblings` —— 2 核：shard 1 的
      listener 每次 accept 立刻 `EINVAL`，shard 0 健康且空闲（无连接、无 shutdown
      信号）；断言 `handle.wait_stopped()` 在 5 s 有界窗口内自行完成（watch 关闭
      仅当所有 DoneGuard 掉落），随后 `shutdown_with_timeout(1 s) == true`。
    - 变异：把 `stop_tx_core.send(())` 改成空操作 ⇒ 该钉在 5 s 上界按名失败
      （实测 5.02 s），恢复后绿。
    - 验证：macOS/kqueue、VM io_uring、VM epoll 三腿两钉均绿；VM io_uring
      `test_protocols` 95/95、`clippy --all-targets -D warnings` 绿；host clippy
      默认与 all-features 绿、`cargo fmt --check` 绿。

    处置：fixed。

62. **配方 panic 隔离依赖 unwind 语义** (2026-11-08, MiMo R2 note):
    `src/multicore.rs` 的 `catch_unwind` 配方隔离在 `panic=abort` profile
    下不成立（直接 abort，无“记日志继续”）；`multicore_tests` 绿跑时
    panic hook 仍会打印被捕获的 panic，属预期噪音。当前所有 profile 均为
    unwind。处置：won't-fix；若 workspace 迁移到 `panic=abort`，必须改写
    “panic 不杀 worker”的承诺或改用进程外隔离，并更新
    `start_on_constructor_and_poll_panics_leave_owner_alive` 的 pin 语义。

63. **`publication_is_visible_without_any_sampler_pass` 的假 happens-before**
    (2026-11-08, `just check` 全量负载下首次失败，macOS/kqueue): 测试的
    `tx` 握手只证明任务*执行*过（send 发生在 turn 中段），不证明 turn 边界
    的 `publish_metrics_if_due`（`src/multicore.rs:1574`，step 5b）已落槽；
    主线程在 send 与 turn-end publish 之间 scrape 即得 `spawned < TASKS`
    （实测 `got 2`）。与本次删掉的 `settle()`/sleep(20ms) 同族的假顺序。
    机制隔离：单跑/整二进制均稳定绿，仅并行负载扩大竞态窗口。
    修复（MUST NOT #9：机制 → 确定性探针 → 修复 → 留驻）：phase-2 per-shard
    探针配方在全部 phase-1 receipt 之后才入队，bounded-inbox FIFO 保证其
    在更晚的 turn 执行，观察到探针 receipt 即证明 phase-1 turn 已 publish；
    scrape 断言变为确定性，无时钟无 sleep。探针留驻为该测试的一部分。
    注：文件基线前已存在（最后触及 e01780e），非本 diff 引入。

64. **`quic_lifecycle_props::sim_flavor_schedule_integrity_and_drain` 存在
    一个残留（非静止）调度，main 上同样复现** (2026-11-10, 在
    `work/io-uring` salvage 分支的一次 `just check` 里首次触发；**非该分支
    引入**，该分支只改 io_uring/fixed-file/fixed-buffer 与文档，macOS 上
    `src/io/uring.rs` 根本不编译)。
    机制：proptest 首次失败后把收缩用例写入未跟踪文件
    `tests/quic_lifecycle_props.proptest-regressions`（该文件此刻不在 git
    里），此后每次运行都先重放该用例，于是变成**确定性单跑探针**：
    `cargo test --test quic_lifecycle_props
    sim_flavor_schedule_integrity_and_drain -- --test-threads=1` 稳定失败，
    断言 `sim world left residue: counters=SimCounters { packets_submitted:
    132, packets_delivered: 114, duplicates_emitted: 6, dropped_loss: 24,
    tasks_spawned: 12, tasks_completed: 5, peak_unread_socket_bytes: 2652 }`
    （`tests/quic_lifecycle_props.rs:251` 的 `assert_sim_drained`）。
    确定性用例（proptest 收缩结果，可直接作为探针输入）：
    `Schedule { connections: 3, streams_per_conn: 4, payload: 3227,
    use_retry: true, faults: SimFaultSchedule { seed: 5161815419672434033,
    loss: 0.1723148341700197, reorder: None, dup: 0.0825411506396733,
    delay: (3ms, 1ms), partition: [], mtu: Some(1482) }, reverse: false,
    ops: [IdleAdvanceMs(202)] }`。
    **归属证据**：把同一回归文件放进一份只含 `main`(a644643) 源码的干净树
    后，失败完全一致（首次重放 `packets_submitted: 127`，其余字段逐字相同），
    而该树在不带该文件时 `--test-threads=1` 4/4 通过 —— 即 12 个 spawn 的
    任务里只有 5 个终结（模拟世界里残留未完成连接/流），是 QUIC sim 层的
    既有缺陷，与本分支无关。
    处置：**fixed**（2026-11-10，任务卡 `tasks/quic-sim-drain-findings-64.yaml`；
    首版处置为 open，本次落地修复并留三条 pin，见下）。

    ### #64 修复记录（2026-11-11）

    修复过程先推翻了一个前提：**这个用例此前不可"单跑确定"地重放**。
    `common/quic_sim` 宣称的 "same seed + schedule = identical world" 不成立，
    两个来源都在 harness 里：
    (a) `sim_certs()` 每次现生成 rcgen 自签证书——ECDSA 签名是 DER 整数编码，
    字节长度每次不同 → TLS 记录大小不同 → 分段/包数不同 → 后续每个
    `submit` 的 RNG 抽取整体错位（同一 `Schedule` 实测提交
    127/132/156/176 个数据报，这也是原条目里"首次重放 127、其余逐字相同"的
    真因）；
    (b) quinn-proto 每个 endpoint 的 `StdRng` 默认 `from_os_rng()` 播种
    （connection ID、retry token、stateless-reset padding）。
    修复：`tests/common/quic_sim/sim_test_{cert,key}.der` 作为固定 fixture
    （ed25519，签名定长；SAN=DNS:localhost 才能过 webpki），两个 endpoint 都走
    `EndpointConfig::rng_seed`。修复后同一 `Schedule` 连跑 20 次 counters
    逐字段相同 —— 确定性 pin 由此才可能。

    **residue 的机制（不是生命周期泄漏）**：`run_sim` 只推进固定 30s 且只断言
    `!exhausted`；client endpoint 用 `quinn::TransportConfig::default()`
    （`max_idle_timeout` = 30s），而场景的 `IDLE_TIMEOUT`(1500ms) 只设在
    server 侧。idle timeout 取两端 min 是在**握手交换 transport parameters
    之后**才生效，所以"握手重传被 loss+dup 全吃掉"的那条连接在拿到 peer TP
    之前一直持有自己的 30s idle timer；`sim_client_run` 的
    `connecting.await` 又没有上界（real leg 的每个 await 都套了
    `timeout(REAL_BOUND, ..)`）。于是整个调度被那一条连接卡住，最后事件落在
    30.007s / 33.9s → 越过 30s 预算 → `is_quiescent()` 为假 →
    `assert_sim_drained` 报 residue（12 spawned / 4–5 completed）。
    **证据**：同 `Schedule` 把预算加到 40s/60s 全部自然静止（seed 182 在
    30.007s、seed 77 在 33.9s），即残留任务是"在等默认 30s 定时器"，不是永不
    终结。修复：client 与 server 同样设 `bounded_transport(IDLE_TIMEOUT)`
    （新增 `sim_client_endpoint_with_transport`），推进预算具名为
    `SIM_DRIVE_BUDGET = 25s`（刻意低于 quinn 默认 30s，让"靠默认 idle timeout
    才收敛"仍然算失败），并新增 `assert!(!report.timed_out)` 把"预算用完仍在
    跑"单独报出来，不被误读成 residue。`assert_sim_drained` 一字未改。

    **同一 oracle 家族的第二处缺陷（3000 case 扫描检出）**：
    `take_due_events` 把"目的 socket 已消失"的数据报**同时**计入
    `packets_delivered` 与 `dropped_unreachable`，于是
    `submitted + duplicates == delivered + dropped_*` 恒差
    `dropped_unreachable`（实测 193 vs 194）。改为目的地不存在只记
    `dropped_unreachable`（+ `TraceEvent::Dropped{reason:"unreachable"}`），
    交付计数只在真正入队时递增。

    **顺带 hardening（同一扫描暴露，非本次 residue 成因）**：
    `SimUdpSocket::may_fragment()` 曾返回 `false`，等于让 quinn 在内存管道上
    做 path-MTU 探测；探测包被 `mtu` 旋钮/普通丢包打掉后，quinn-proto 的
    `mtud.rs:88` debug_assert（"MTUD 只在握手完成后激活"）会 panic，再经
    poisoned mutex 变成 `panic in a destructor` → **整个 test binary abort**
    （SIGABRT，不可被 proptest 捕获）。改为返回 trait 默认 `true`
    （= 不做 MTUD），与真实 UDP socket 的常见行为一致，模拟器也不再假装能测
    path MTU。

    **留驻 pin**（`tests/quic_lifecycle_props.rs`）：
    `findings64_recorded_schedule_drains`（上面收缩用例，逐字）、
    `findings64_lost_handshake_is_bounded_by_the_scenario_idle_timeout`
    （seed 182/77：撤掉 client 侧 bounded transport 即失败）、
    `findings64_unreachable_datagram_closes_the_packet_books`
    （seed 174：恢复旧双计数即失败）。
    `tests/quic_lifecycle_props.proptest-regressions` 正式纳入 git，其 `cc`
    记录正是 books 用例的收缩结果（现重放通过，作为历史输入保留）。

    **验证**：`cargo test --test quic_lifecycle_props -- --test-threads=1`
    7/7；共用 sim 模块的 `quic_sim_canary`(3)/`quic_acceptor_props`(8) 全绿；
    sim-flavor property 600 case 扫描 0 residue，最大虚拟耗时 15.7s（预算 25s
    留 9s 余量）；`just fast` GREEN。

    **推翻条件**：若 `SIM_DRIVE_BUDGET` 被抬到 > 30s，"靠 quinn 默认 idle
    timeout 收敛"会重新变成绿——届时必须保留 `!timed_out` 断言或改成按场景
    推导的 deadline；若将来要在 sim 里真正覆盖 path-MTU 行为，需先给
    quinn-proto 的 mtud debug_assert 做最小复现并单独立项，不能靠
    `may_fragment()=false` 顺带触发。

65. **一次未复现的 `cargo test --lib` 单例失败（macOS，重建后）**
    (2026-11-08, io_uring salvage 验证期): 216/1 出现一次（重建后立即），
    21 次复跑（12 普通/6 负载/3 强制重建）均未复现，具体测试未识别。候选
    机制为已登记的 #54（fd-table 复用竞态）或 #63（publication 顺序竞态），
    无证据指向新 diff。处置：open-but-dormant——若复现即升级为工作项，
    按 MUST NOT #9 走机制隔离；不以“没复现”结案。

    **修复记录（2026-12-27，fixed）**：按 MUST NOT #9 复现并定位到 #54：macOS
    全量并行 `cargo test --lib` 循环实测 5/300 失败（另两次 1/35），失败名固定为
    `io::accept_ownership_tests::accepted_descriptor_closes_when_completion_is_dropped`
    （`src/io/mod.rs`，`left: 0, right: -1`）——是测试自己的 `fcntl(F_GETFD)`
    探针撞上兄弟线程复用的 fd 号，不是 runtime 缺陷。修法见 #54 修复记录（fd 号
    无关的 socketpair EOF 探针）。修复后同样的全量 lib 并行循环 1000 次 0 失败；
    #63 的 publication 假说无证据支持，未触动。

66. **`quic_shutdown_props::guard_drop_reports_drain_outcome` 一次性失败**
    (2026-11-11, sync-facade phase-1 批次 agent 在 `just check` 全量中观察到):
    `connection not accepted`，随后 drain outcome 未在界内发布（10.17 s）。
    后续 5 次复跑（4 单跑 / 1 全量 revert / 1 全量 just check）均未复现，
    与该 diff 无因果路径（sync 模块不触 QUIC）。处置：**open**——按 MUST NOT #9
    升级为工作项：隔离 accept 超时与 drain 发布的竞态机制，写确定性单跑探针；
    禁止以“没复现”结案。候选方向：#64 已证 client 端 idle-timeout/accept 界
    曾在 sim 腿缺失，检查真实腿同类界是否在负载下被压缩。

    **升级（2026-11-11）**：tokio-native-impl 批次的 3 次全量 `just check`
    中该用例再中 2 次（10.15–10.16 s），另有 1 次
    `metrics_aggregation::aggregation_is_the_arithmetic_fold_of_every_shard`
    （`left: 0, right: 4`，:153）。两者单跑均绿，与触发 diff 无因果路径。
    #66 从“一次性”升级为反复 flake，机制隔离已派工；metrics fold 失败
    若再出现一次即立独立条目。

    ### #66 修复记录（2026-11-12）

    **机制（不是"负载敏感"，是一条确定的测试排序缺陷）**：drop 腿把**客户端**
    握手完成当成了**服务端** accept 回执。客户端 `connect_client(...)` 返回只证明
    client 侧握手完成；服务端 accept 点是否已经把连接 `Incoming::accept()` 进来，
    是另一件事。关闭落在服务端 accept 仍在飞行时（`Connecting` 尚未完成），该连接
    只能等 quinn 的 3×PTO closing timer（默认 initial RTT 333ms ⇒ ≈3.07s）才排空，
    超过 guard 的 2s 界，于是：
    (a) drop 侧发布 `TimedOut` 而不是 `Drained`（:237 断言失败，整例耗时 ≈10.15s
    由 4s 等待 + 2s shutdown + 2s fd settle 组成）；
    (b) accept 点随后一轮 `endpoint.accept()` 返回 `None`，任务里
    `assert!(accepted.is_some(), "connection not accepted")` 打日志（shard 任务
    panic 被 `catch_unwind` 吞掉，所以只看到这一条消息、看不到它影响主断言）。
    两件观测是**同一个** lost race，不是两个缺陷。

    **证据（负载下确定性复现，非“多跑几次”）**：6 个 CPU hog 下跑
    `--exact guard_drop_reports_drain_outcome --test-threads=1`，修复前 **9/20 失败**，
    失败形态与原记录逐字一致（`connection not accepted` + `left: TimedOut`）。
    在 drop 前插入/不插入 accept 回执各 6 次对照：有回执 ⇒ 6/6 `Drained`，耗时
    90–125ms；无回执 ⇒ 3/6 accept 输掉竞争且排空耗时 3.073–3.081s（有回执的其余
    3 次仍 ~100ms）。即失败率由"关闭是否落在 accept 飞行窗口内"决定，与 3×PTO
    vs 2s 界的固定关系决定后果，与时序抖动无关。

    **修复**：`guard_drop_reports_drain_outcome` 增加**服务端 accept 回执**：acceptor
    在 `next_connection()` 返回后把自身 shard-local 计数快照
    （`AcceptorCounters{accepted, active}`）发回，测试**等回执并断言
    `(accepted, active) == (1, 1)`** 之后才 `drop(guard)`（形状同
    `guard_drains_bounded_and_visible` 的 accepted verdict 与
    `metrics_aggregation::publication_is_visible_without_any_sampler_pass`
    的两阶段回执）。回执用计数而不是 `Option::is_some`，所以"连接被 accept 点跟踪"
    本身也成了被断言的对象；acceptor 里那条会自杀的 `assert!` 随之删除（shard 任务
    panic 不可见，正是 #66 第一次被误读成两个现象的原因）。

    **留驻确定性探针**（MUST NOT #9）：
    `tests/quic_shutdown_props.rs::drop_with_accept_in_flight_publishes_timed_out`
    —— 单跑确定，不需要负载：
    客户端跑在**自己的单核 runtime** 上，只 `connect` 不 await；服务端 accept 点手工
    驱动（`endpoint.accept()` → `Incoming::accept()` 使连接进入
    `recv_state.connections`，与 `QuicAcceptor` 的 accept 点同形，`Connecting` 从不
    poll）；收到 tracked 回执后用 `common/probe.rs::busy_spin_poll`（既有原语，本轮
    只扩了它的消费方注释）把客户端 shard 冻在一个 poll 里 3s，使握手确定性地
    无法完成；随后 drop guard。断言 drop 路径在界内发布**真话**
    `TimedOut`（既不是静默 `Drained`，也不是挂死）。实测 8/8 + 之后 6/6 均为
    `TimedOut`，界内 2.01–2.03s。

    **变异自检（承诺被删必须失败而不是挂死，MUST #10）**：
    (i) 把 drop 腿 accept 点的 `max_connections` 改成 0（accept 能力被拿走）⇒
    2.02s 内 `FAILED`（客户端握手被拒，不是挂死）；(ii) 回执通道不发送（sender
    直接 drop）⇒ oneshot 立即 `Err`，`.expect("accept receipt delivered")` 立刻失败；
    (iii) 探针里不冻结客户端 shard（让握手能完成）⇒ 排空 ~100ms 发布 `Drained`，
    探针的 `TimedOut` 断言失败 —— 即探针只在"accept 确实在飞行"时才成立，不是
    无条件通过。

    **验证**：`cargo test --test quic_shutdown_props -- --test-threads=1` 4/4；
    `cargo test --test quic_shutdown_props` 4/4；`just fast` GREEN（rc=0）；
    `just arch-audit` rc=0（列出的 needs-justification 项全部是既有条目，本 diff
    没有新增锁/原子/runtime 创建）。负载回归：6 个 CPU hog 下整文件
    `--test-threads=1` **12/12 绿**（修复前同条件 9/20 失败），默认 test-threads 下
    再 6/6 绿。修复前那次 15 次负载回归里 drop 腿已 15/15 绿（当轮唯一失败是我第一版
    探针自己的错断言，见下），即 drop 腿合计 27/27。

    **本轮推翻的两个错误前提**（避免下次再猜）：
    1. "app 仍持有 `Connection` 句柄会阻止 `wait_idle`"——错：回执后 acceptor 一直
       持着连接句柄，排空仍 ~100ms；quinn 的 `wait_idle` 只看
       `recv_state.connections.senders`，与 app 句柄无关。
    2. "把客户端 endpoint 丢掉就能确定性地冻结服务端握手"——错：8/8 全绿之后又
       出现 1/5 `Drained`（客户端在被丢掉前可能已经把 Handshake 飞行发出去了）；换成冻结
       客户端 shard 才真正确定。断言 "accept 跨 close 必然返回 Err" 也是错的：握手
       已完成时 `incoming.accept()` 合法地交出连接。

    **未合并的相邻条目**：同一批记录里的
    `metrics_aggregation::aggregation_is_the_arithmetic_fold_of_every_shard`
    （`left: 0, right: 4`）本次未再复现，仍按原判"再出现一次即立独立条目"；
    #66 的修复与本轮探针不覆盖它。

    **架构审计**：纯测试层改动。无共享可变状态、无锁、无原子、无运行时创建
    （仅在**测试**里额外建一个单核 runtime 供客户端冻结，属测试装配）、无跨核任务
    投递、无生产代码路径变化；`src/` 一行未动。

    **推翻条件**：若 quinn 把"未 accept 完成的连接"在 close 后的排空改成 < 2s，
    探针会发布 `Drained` 并**故意失败**，届时必须重新裁定 drop 路径的 `Drained`
    承诺（而不是放宽断言）；若将来真实服务端确实会在 accept 飞行期 drop guard，
    则应把那一次的 `TimedOut` 当作语义正确性证据记录，而不是把它当 flake 修掉。

67. **`tests/metrics_aggregation.rs::aggregation_is_the_arithmetic_fold_of_every_shard` 第二次复发（`left: 0, right: 4`）** —
    这条按 #66 末尾的既定判据"再出现一次即立独立条目"立项，不是新发现。

    **观测：** 2026-11-12 跑 `just check`（readiness-arm pilot 的验证腿，
    `cargo test --lib --tests --examples -- --test-threads=1`）时，
    `metrics_aggregation` 5 passed / 1 failed，失败行是
    `tests/metrics_aggregation.rs:153`：
    `assert_eq!(spawned[&Some(1)], (TASKS - TASKS_ON_SHARD_0) as u64)` →
    `left: 0, right: 4`，即 shard 1 的 `miniss_tasks_spawned_total` 读到 0。
    同一个 shard 0 的断言（第 152 行，期望 5）先通过了。

    **未复现，且不是本卡的 diff：** 同一次 check 里排在它前后的二进制全部通过；
    该测试单独连跑 6/6 绿（0.61–0.64s），在两个 `yes > /dev/null` 抢核下再跑
    6/6 绿。本卡（readiness-arm guard）的 diff 只碰
    `src/io/readiness.rs`、`src/io/mod.rs`（导出 + 文档）、`src/lease.rs`（模块文档）
    与 `tests/readiness_guard_*.rs`，与 metrics 发布路径无交集；测试二进制之间是
    独立进程，本卡新增的两个 pin 不可能影响它。

    **假说（未证实，明确标注）：** `metrics_refresh` 忽略 timeout 直接读 slot
    （`src/multicore.rs:3247-3253`），而发布发生在事件循环边界
    （`publish_metrics_if_due`）；测试在最后一个 ack 到达后立刻读 slot，若该 turn 的
    发布尚未发生、且 shard 1 的 4 个任务恰好都在最后一批 poll 里完成，读到的就是
    上一轮的 0。**这条没有被证实**：按假说应当"读得越早越容易失败"，而抢核实验
    6/6 通过，说明要么窗口比假说更窄，要么机制在别处（例如 slot 的发布代际/读取
    顺序）。在没有单跑探针之前不宣称机制。

    **处置（已完成，见下节「#67 修复记录（2026-11-12）」）：** 开着的项，不是归档。
    所需的是单跑确定性探针（把"ack 到齐"与"发布
    追上"两件事分开观察：例如在 reader 侧等到 slot 的发布代际前进一次再断言），
    修在 `tests/metrics_aggregation.rs`（或 `metrics_refresh` 的语义）。该文件不在
    `tasks/readiness-typestate-pilot.yaml` 的 `allowed_files` 内，故本卡只记录不改。
    **不得**以"再跑一次绿"结案（AGENTS.md MUST NOT #9），本次也没有这么做：第二次
    `just check` 是取 leg 证据，失败样本与复现实验一并留在这里供后续卡片接手。

    **推翻条件：** 若后续 3 次全量 `just check` 都干净且探针无法把窗口放大，则按
    #65 的"未复现"形态收口并注明假说未证实；若探针证明 `metrics_refresh` 的"忽略
    timeout 直接读"就是缺陷本身，则修复落在语义上（读端要么等一代发布、要么文档
    明确读的是"最近一次发布"），而不是调大测试里的 sleep。

### #67 修复记录（2026-11-12）

**机制（已证实，不是"负载敏感"）：发布是 turn 边界事件，不是 task 事件。**
worker 的一轮里，`drain_inbox` 收到 `CoreMessage::StartTask` 就把
`self.metrics.tasks_spawned += 1`（`src/multicore.rs::drain_inbox` 的 `StartTask`
分支）、把任务推进 ready 队列，紧接着同一轮的 `tick_tasks` 里 poll 它——测试收到的
ack 就在这一刻发出。而计数器进 slot 只发生在**该轮结束**的
`publish_metrics_if_due`（`src/multicore.rs`，`publish_ready_hint` 之后）。
`metrics_refresh`/`metrics_view` 直接读 slot 且忽略 timeout。因此"ack 到齐 → 立刻
按精确值断言"存在一个确定的竞态：读数可能落在该轮发布之前，读到的就是**上一轮**的
快照——新起的 shard 上一轮还是 0，于是 `left: 0, right: 4`。计数一次都没丢。

**为什么是（a）而不是（b）/（c）：** ack 由任务 body 里的 `tx.send` 发出，而
`tasks_spawned` 在 drain 阶段（poll 之前、同一线程）就已经 `+= 1`，所以
"4 个任务都 ack 了"已经证明 shard 本地计数是 4；(b)"任务还没跑"被 ack 排除。
slot 里的值只会是该 drain **之前**某轮的完整快照，所以读到 0 只可能是
"没有更晚的发布落到 slot 上"（= (a)）。而 (c)（丢增量）会表现为 4→3 之类的
**确定性**偏差且永远不自愈，与"单独跑必绿、全量偶发"不符；下面的探针把两者在一次
单跑里分开：中途读 0、退出发布后精确为 1（含探针自身），即增量始终在，只是发布未到。

**诊断实验（确定性复现原失败签名，非"多跑几次"）：** 在 shard 1 的 4 个计数任务
之后追加一个"入轮后自报 + 持轮"任务（FIFO 有界 inbox + FIFO ready 队列 ⇒ 同一轮里
排在这 4 个之后被 poll），测试在 9 个 ack 全部到手、且 shard 1 已被证明卡在该轮
中间时读 slot：
`MID-TURN (all 9 acks in hand, shard 1 in-turn): spawned0=Some(5) spawned1=Some(0)`，
然后释放、shutdown、join：
`FINAL: spawned0=Some(5) spawned1=Some(5) completed=Some(10)`。
单跑 1/1，4 个 CPU hog 下 15/15 逐字相同——**这正是 :152 通过、:153
`left: 0, right: 4`** 的那一对观测，一次运行即可复现。

**修复前的读法在自然窗口下的失手率（放大测量，解释"单独跑必绿"）**：用**未修复的
读法**（9 个 ack 后立刻读、按精确值比对）重复 150 轮（每轮新建 2-shard runtime）：
空闲机 150 轮里 shard 0 失手 1、shard 1 失手 2~5；6 个 CPU hog 下 150 轮里
失手 1~3 / 1~3。失手值全部是 `0`（偶见 `1`，即更早的部分轮），从不是"多"或"少一个
增量"。也就是说每次运行约 0.7%–3%/shard 的概率踩中，与"全量偶发两次、单独 12/12
绿"完全吻合（0.98^12≈0.79）。

**修复（测试层，不改 `src/`）：** 精确值的读点搬到**能证明包含这批流量的发布**
之后——
1. `aggregation_is_the_arithmetic_fold_of_every_shard`：ack 之后的那次 scrape 改为
   **只在任意一轮都成立**的断言（`cores`/`core_id`/`consecutive_failures`、38 个
   descriptor 的"合并值 = 同一次视图的 shard 折叠"、以及"这一轮永不超过流量"
   `spawned <= TASKS`）；随后 `shutdown_with_timeout` + `join`，再读冻结 slot 做
   **精确**的 per-shard 断言与文本导出折叠断言，并加"live 轮是 final 的前缀"
   （`live <= final`）。理由：worker 的退出路径在 `core.run()` 返回后
   **无条件** `publish_metrics()`（不经 rate limit），`CoreExitGuard` 在闭包返回时
   才 `store(core_exited, Release)`，`join` 又是线程句柄 join——这是一条硬
   happens-before，不是等待。
2. `concurrent_scrapes_during_worker_activity_stay_consistent` 的"收敛"精确断言有
   同一条隐含假设（quiesce ≠ published），一并搬到 join 之后；并发 scrape 期间的
   活体断言（折叠恒等、单调、`spawned >= completed`）原样保留。
3. `publication_is_visible_without_any_sampler_pass` 不用改：它已经用 #63 的两阶段
   turn-boundary 探针，且只断言 `>= TASKS`，该论证仍然成立（phase-2 消息必定在
   phase-1 那一轮结束后才被 drain）。

**留驻确定性探针（MUST NOT #9）**：
`tests/metrics_aggregation.rs::findings67_mid_turn_receipt_does_not_imply_publication`
——1 个 shard、1 个任务：任务在**自己的 poll 内**发回执，然后用
`tests/common/probe.rs::busy_spin_poll` 按 10 ms 切片反复冻结（**gate 驱动，不是固定
时长**：固定时长的冻结会让断言重新依赖"读端要多久"，即又变回负载敏感），直到测试
读完并置位 release。断言：
(i) 回执到手（当前轮已 drain、已计数、已 poll）时读 slot ⇒ `spawned{shard="0"} == 0`
且 total == 0（上一轮快照），且该陈旧轮仍然满足折叠恒等；
(ii) release → shutdown → join 后 ⇒ `spawned{shard="0"} == 1`、`completed == 1`、
`polled >= 1`（增量没丢，只是发布顺序在后）。
读、release、断言三者的顺序是刻意的：断言允许 panic，panic 的测试线程不得把 shard
留在自旋里（首次版本把断言放在 release 之前，变异实验里表现为 10 s 后才退出）。

**变异自检（承诺被删必须失败而不是挂死）：**
(i) 把中途断言改成"读到新值 `Some(1)`" ⇒ 立刻 `FAILED`（`left: Some(0)`，
0.02 s），证明中途读**确实是陈旧的**，断言不空转；
(ii) 删掉冻结循环（任务发完回执就返回）⇒ 同一测试在 6 个 hog 下 9/10 `FAILED`、
1/10 侥幸通过，即**冻结正是确定性的来源**，没有它这条 pin 又变成一个 flake；
(iii) 把 release 放在断言之前（现状）后，任何断言 panic 都在 0.02 s 内结束，不再
留 10 s 自旋。

**验证：** `cargo test --test metrics_aggregation` 默认 7/7、`--test-threads=1`
7/7；空闲机各 10 次全绿；6 个 CPU hog 下默认 10/10、`--test-threads=1` 10/10
（合计 40/40 次整套运行，0 失败）；8 个 hog（8 核 1:1 超订）下 `--test-threads=1`
8/8；pin 单独在 hog 下重复 20 次全绿。`rustfmt --check` 干净。期间有 6 次运行输出
里没有 `test result` 行，经核对是**另一个 agent 当时正在改 `src/multicore.rs`
/`src/quic.rs`**（文件 mtime 01:50:26 / 01:54:29，落在该窗口内）导致的瞬时构建失败，
与本 diff 无关；该窗口之外 20/20 与 40/40 均绿。`cargo clippy --test
metrics_aggregation -- -D warnings` 当前被同一个 agent 未收口的
`src/io/readiness.rs:262`（`needless_option_as_deref`，`src/lib.rs` 的
`#![deny(warnings)]`）挡住，本 diff 未新增 lint。

**未复现/未覆盖：** 本轮没有在 `just check` 全量里重放原始失败样本（那是取证，
不是修复条件）；上表的 0.7%–3%/shard 是同一读法在放大轮次下的失手率，不是全量
套件里的观测率。

**架构审计：** 纯测试层改动（`tests/metrics_aggregation.rs`），`src/` 一行未动。
无共享可变状态、无锁、无原子计数器（测试里的 `Arc<AtomicBool>` release gate 是
测试装配，既有同形用法）、无生产路径 runtime 创建、无热路径阻塞调用、无无界/全局
队列、无跨核任务投递；探针的"冻结"复用 `tests/common/probe.rs::busy_spin_poll`
而非另造第二套冻结机制。

**涌现概念登记（MUST NOT #10）：** 本 diff **没有新增生产类型/通道/哨兵常量**。
新增的测试层件只有：`assert_merged_total_is_the_shard_fold`（把原本内联在 fold 测试
里的折叠断言提成一个 helper，供 live/final/mid-turn 三处共用，避免三份拷贝）与
"gate 驱动的冻结"这一**用法**（组合既有 `Arc<AtomicBool>` + 既有 `busy_spin_poll`，
按切片复投以实现 gate 语义，不引入新原语）。已知缺口：`tests/common/probe.rs` 的
模块文档列出的消费方仍是三个二进制，本文件是第四个——该文件不在
`tests/metrics_aggregation.rs` 本卡的 `allowed_files` 内，故未改其文档，留给拥有
`tests/common/**` 的卡片补一行。

**推翻条件：**
- 若将来"发布"改成逐计数 mid-turn 写（每改一个计数器就写 slot），本 pin 的
  `Some(0)` 会失败——那是**有意的**：mid-turn 发布把原子写带回请求路径
  （AGENTS.md MUST #6），必须先改这一行语义记录而不是放宽断言。
- 若 worker 退出路径不再无条件 `publish_metrics()`（例如改成也受 rate limit），
  fold 测试的 join 后精确断言会变成"冻结在更早一轮"，届时必须重新裁定"退出发布"
  这条承诺（`final_publication_fires_regardless_of_the_publication_interval` 会先失败），
  正确做法是恢复无条件发布，而不是把精确断言挪回活体读。
- 若有人把精确断言重新挪回 ack 之后（活体读），本 pin **不会**失败——竞态 fix
  无法被"删掉就红"钉住。约束手段是本节与模块文档的规则条目 + review 检查；
  若要更强的钉子，需要 `CoreMetricsSlot` 暴露"发布代际"给测试（读端等代际前进），
  那属于 `src/` 语义变更，需另开卡。
- 若探针里"drain 与 poll 同一轮"的前提变了（例如 ready 队列改成跨轮延迟调度），
  第一段断言会失败；届时机制变成"ack 也可能在更晚一轮"，该 pin 需按新机制重写。

### #68 用户层复现：shard-affine 并发许可的跨线程 drop 仍静默跳过（S6 witness，2026-11-12）

**机制。** `ShardConcurrencyLimit::drop`（`src/grpc.rs:1796`）只在
`self.state.is_local()` 时释放持有的许可；`ShardConcurrencyGuard::drop` 同理。
`ShardLocal` 句柄是 `Send`，所以"在 shard 上取到许可 → 把 service 句柄搬到别的
线程 drop"是**能编译、能运行、且完全静默**的用户层误用：许可永久占用，
`current()` 停在 1，fragment 的 ledger / 计数 / 日志里没有任何记录（MUST #9 的
"routing failure must be observable" 尚未满足）。

这与 MUST #9 的 2026-11-07 增量所指的 S6 是同一个缺陷；本卡的价值是把它从
"账本层观察"推进到**用户层可复现的单次确定性探针**，并给出可执行的修复信号。

**证据（单次运行，确定性，无重试）。** `tests/chaos_harness_grpc.rs::
grpc_foreign_thread_permit_drop_witness`：

```text
[chaos-witness] foreign-thread permit drop: current() == 1
         (expected 0 on a correct affine release; no ledger/counter/log records the skip)
```

探针用公开 API（`ShardConcurrencyLimitLayer::new(1)` + `poll_ready` 取到唯一
许可 + 把 `ShardConcurrencyLimit<NullService>` 送到测试线程 drop），因此它证明
的是**用户可达**的路径，不是内部私有的形状。

**处置（2026-11-12 已修复，`tasks/chaos-findings-fixes.yaml`）。** 许可的释放
现在走 owner 路由，形状与 `crate::io::readiness::ArmOwner` 一致：取许可时捕获
owner（线程 id + 该 shard 的 `CoreHandle`），drop 时三选一——

| drop 发生在 | 路由 | 记账 |
|---|---|---|
| 取许可的 shard | 就地 `release_state_permit` | `current()` 减一 |
| 其他线程，已捕获 shard | 有界 `CoreMessage::OwnerRelease`（新增变体：`Send` 的释放配方，只在 owner 消息轮执行） | owner 侧 `routed_releases()` 加一 |
| 其他线程，无 shard 句柄 | `unrouted_shard_permit_releases()` 计数 + `tracing::error!`，槽位留在 owner | owner 的 `current()` 保持高位（下一次 `poll_ready` 永远不 Ready） |

witness pin **翻转而非删除**：`grpc_foreign_thread_permit_drop_witness` 现在断言
`current() == 0` **且** `routed_releases() == 1` **且** unrouted 计数不动，即
"释放发生了"与"它走了跨线程路由"两半都被钉住。变异证据：把 owner 路由改成永不
投递，该 pin 报 `left: 1, right: 0`（失败，不挂死）。

**遗留（本卡未覆盖，登记为后续项）：** 同一个 Drop 的第二个后果仍在——`Layer`
句柄本身在同一 shard 上 drop 时不会把 `ShardLimitState` 从线程本地注册表移除
（注册表只在线程退出时清空），即 S6 的"只增不删"一半。它不泄漏许可（计数已归零），
只让注册表随"每 shard 创建的 limiter 数量"增长；修它需要给 `ShardLocal` 一个
owner 侧回收路径（`OwnerRelease` 已经提供了通道，缺的是"何时可以回收"的判定），
属独立卡。

### #69 gRPC 客户端 `connect` 不验证 h2 握手，且连接任务的 hyper 错误被丢弃（2026-11-12）

**机制。** `MinissGrpcTransport::connect_with_timeout` 的文档承诺是
"bounding the whole establish (TCP connect + HTTP/2 handshake)"
（`src/grpc.rs:729-731`），但 `hyper::client::conn::http2::handshake(..)` 在
**对端 SETTINGS 到达之前**就返回 `SendRequest`，所以"握手成功"实际只等于
"TCP 连上了"。随后连接任务用 `let _ = connection.await;`（`src/grpc.rs:758`）
**丢弃**了 hyper 的真实错误（"peer sent an invalid HTTP/2 preface" 一类），
用户既看不到原因，也看不到对端地址。

现有 pin `connect_is_bounded_by_the_caller_timeout`
（`tests/tonic_grpc_client.rs`）只覆盖了 TCP 半程（黑洞地址），因此这条语义
承诺的"握手"半程从未被钉住——正是 MUST #10 描述的"承诺部分未被 pin"。

**证据（`tests/chaos_harness_grpc.rs::grpc_client_errors_are_typed_and_bounded`，
对端接受 TCP 后回 `NOT-HTTP/2\r\n\r\nthis is not a protocol\r\n`）：**

```text
[chaos-ux] garbage peer: connect -> None,
           first RPC -> Some("status The operation was cancelled: operation was canceled")
```

即：`connect` 返回 `Ok`；第一次 RPC 才失败，`Code::Cancelled`（不是
`Unavailable`），消息是 tonic `Code` 的显示串 + h2 的 `"operation was canceled"`
拼在一起，没有对端地址、没有"对端不是 h2"这条事实、底下的 hyper 错误无处可查。
两个失败分段都由 caller 的 `timeout` 兜住，所以不会挂死——这是可观测性/UX 缺陷，
不是 hang。

**处置（2026-11-12 已修复，`tasks/chaos-findings-fixes.yaml`）。** 选了"真的等
一次 SETTINGS 交换"而不是缩小文档承诺，因为 hyper 的公开 API 里**没有**握手完成
信号（`SendRequest::poll_ready` 只是"通道是否关闭"的检查，服务端 `Connection`
也没有钩子），而唯一能观测对端首帧的位置就是交给 h2 状态机的字节流——既然能观测，
就兑现承诺。

机制：`src/hyper_rt.rs` 的 preface gate（`gate_http2_handshake`）把字节流包一层，
校验对端**必须首发的帧**（客户端角色：SETTINGS 帧头 9 字节；服务端角色：24 字节
client preface + SETTINGS 帧头），判定经 `HandshakeGate` 发布；`connect_with_timeout`
在 caller 的 timeout 内 await 该判定，所以 `Ok` = "TCP + HTTP/2 握手完成"。
非 h2 对端现在在 connect 处失败为
`MinissGrpcClientError::Handshake { addr, cause }`（地址 + 具体原因，例如
`peer's first frame is type 0x2d, expected SETTINGS (0x04)`），不再是第一次 RPC 的
裸 `Cancelled`。连接驱动任务的 hyper 错误不再被 `let _ =` 丢弃，改为带对端地址的
`tracing::warn!`。

pin（MUST #10）：`tests/tonic_grpc_client.rs::
connect_to_a_non_h2_peer_fails_at_connect_with_the_address`（Tier 2 常规套件，
两种非 h2 对端：HTTP/1.1 应答、以及"首帧是合法 h2 帧但不是 SETTINGS"），
chaos 侧的 `grpc_client_errors_are_typed_and_bounded` 同步翻转为断言同一真相。
变异证据：删掉 `handshake.completed().await`，pin 报
"connect returned Ok for a peer that never spoke HTTP/2"。

**代价（记录，不隐藏）：** 每次 connect 多等一个 RTT（对端 SETTINGS 到达），
且每连接多一次 ≤33 字节的缓冲拷贝；判定后是纯委托，请求热路径不变。

### #70 HTTP/2 服务端没有握手/空闲截止时间（2026-11-12）

**机制。** `configured_grpc_builder`（`src/grpc.rs:566-580`）配置了
`keep_alive_interval(30s)` 与 `keep_alive_timeout(10s)`——但 keep-alive 只在
**握手完成之后**生效。`examples/http_hyper_h2_echo.rs`（以及本卡的
`ChaosHttpServer`，逐行复刻其形状）根本没有 keep-alive 配置。于是"TCP 已连、
preface 未完成"的连接既没有握手超时、也没有空闲超时：h2 状态机只是在等更多
字节，连接任务与它的描述符就无限期存活。

**证据（`tests/chaos_harness_http.rs::http_slow_loris_partial_preface_is_bounded`）：**

```text
[chaos-observation] http slow-loris: 16/16 unfinished h2 handshakes still accepted
                    after 2.429535542s (no server-side handshake deadline)
```

同一探针同时证明这不是 hang：16 条半开连接**驻留期间**，一个健康 GET 仍然
立即完成；它们的 RST 之后账本与 fd 也干净。因此这是"资源可被无限期钉住"
（容量/成本问题），不是活性问题。

**处置（2026-11-12 已修复，`tasks/chaos-findings-fixes.yaml`）。** 服务端现在有
**握手截止时间**：`src/hyper_rt.rs` 的同一个 preface gate 提供"握手是否完成"的
信号，accept 任务多一个 select 臂
`handshake_deadline_expired(&gate, DEFAULT_HTTP2_HANDSHAKE_DEADLINE)`（默认 5s）。
该臂**只在握手未完成时**触发，触发即关闭连接并 `tracing::warn!`；握手一旦完成
（对端 SETTINGS 到达）该臂永久 pending，所以它**不是** idle timeout——已建立但
空闲的连接仍由 keep-alive（30s/10s）管，不会被误杀。

pin：`tests/chaos_harness_http.rs::http_slow_loris_partial_preface_is_bounded`
**翻转**为断言"16/16 在 `deadline + slack` 内被驱逐"，同时保留"驱逐期间健康 GET
仍然立即完成"和账本/fd 清零两半。变异证据：把 deadline 臂换成 `pending()`，
pin 报 `left: 0, right: 16`。探针用 800ms 的显式 deadline（机制相同，省掉每次
chaos 跑 5s），并断言生产默认值有限且非零。

**遗留（登记，不隐藏）：**
1. `examples/http_hyper_h2_echo.rs` 仍直接调 `serve_connection`，因此示例形态
   还没有截止时间；生产路径（`MinissGrpcServer`）与 chaos harness 的复刻形态已接
   有界 helper。示例需要同一行调用，属 `allowed_files` 之外的独立改动。
   **处置（feat/io-uring-completion-explore 已修）：** 示例已接同一形状
   （`gate_http2_handshake` Server + `handshake_deadline_expired` 截止臂）。
   实测（宿主单核）：半开 preface 连接在 5.0s 被驱逐且健康 GET 不受影响；
   已完成握手的连接在截止窗口后仍存活（截止臂永久 pending）。
2. 驱逐目前的可观测性是 `tracing::warn!` + 对端可观测的关闭，**没有** per-shard
   计数器/指标槽位；把它做成指标属于 metrics-slot 工作。
   **处置（2026-12-27，fixed）**：加了 per-shard 计数器
   `http::stats::handshake_deadline_evictions`（`HttpServer::http2()` 的截止臂里
   `handshake_deadline_evicted()` 自增，owner shard 的 thread-local，MUST #3/#6），
   走既有 SPMR 槽位折叠为 `CoreMetricsSnapshot::http_handshake_deadline_evictions`
   并导出 Prometheus series `miniss_http_handshake_deadline_evictions_total`
   （Counter/Sum，43 条 series）。钉
   `tests/metrics_aggregation.rs::
   http2_handshake_deadline_evictions_reach_the_metrics_slot`：1 核 `HttpServer::
   http2()`，只发 16 字节 preface（握手 gate 保持 pending），读端在截止后收到
   EOF，probe task 证明发布边界，scrape 得 1 且 series 值为 1。变异：把
   `handshake_deadline_evicted()` 改成空操作 ⇒ 该钉按名失败（`left: 0, right: 1`，
   5.0 s），恢复后绿。
3. 容量上限仍然存在：本探针用 16 条，`ulimit -n` 为 1048575 的机器上攻击者可以
   开到 fd 上限；服务端没有 reserve，这一点仍应写进部署文档（截止时间把"无限期"
   变成"5s 窗口内"，不是把上限变成无限）。

---

## SHUTDOWN 批顺带登记：QUIC props 两项并行敏感失败（2026-12-13，fixed）

**现象（measured）。** `cargo test --test test_protocols` 全量并行运行时，
`quic_acceptor_props::inv4_metrics_fold_and_generator_truth` 与
`quic_shutdown_props::guard_drop_reports_drain_outcome` 随机失败（两项不恒定同发，
另两项 `drop_with_accept_in_flight_publishes_timed_out` /
`real_flavor_schedule_integrity_and_quiescence` 在一次全量跑中也失败过）。
单独运行、串行（`--test-threads=1`）运行、及两项成对并行连跑 5 次均通过。
干净基线（stash 本批改动）曾出现 1/4 失败。本批改动只在
net shutdown 路径与 io 三层，未触 QUIC 代码。

**定性（inferred）。** 既有并行敏感失败：与 SHUTDOWN 批无因果关系；
失败在两项并行成对时偶发、在隔离或串行时消失，未定位到共享状态根因前不宣称修复。

**处置：fixed（2026-12-13，oracle 重设计批）。** 机制已定名（measured）：失败文本
`open fd count grew 8 -> 15` / `38 -> 62` 出自 `QuiescenceGuard` 的进程级 fd 半边
oracle——它在 settle 窗口内比较进程全局 fd 数，并行兄弟测试的活 runtime 持有的
fd 全被算进受害者头上（基线 38 即取样瞬间兄弟已持 ~30 fd）。该量在并行下不可
归因，任何 per-test 基线都救不了它；先前半成品的进程统一锁（曾使 4 测试组转绿）
只是为迁就这个不可归因的判据而串行化全套件，已按 owner 裁定删除（连同三 props
模块的 8 处锁调用点与各自 `#[path]` 拷贝 statics）。

唯一真相源收敛为 per-runtime termination snapshot 账本
（`termination_snapshot().all_zero()` + `ResourceBalanceSnapshot::
is_balanced_and_empty()`）：它只计本 runtime 的 shard 状态，构造上可归因；
真实的 per-runtime 描述符泄漏仍由 snapshot 的 `retained_descriptors` 与账本
不平衡字段捕获，不因 fd 半边降级而漏检。进程 fd 数保留为观察记录
（`open_fd_count` 采样 + eprintln，永不断言）；chaos harness 在自有进程窗口内
的 fd 断言不受影响。

确定性机制探针（单跑，MUST NOT #9 形状）已进 Tier-1 确定性套件
`tests/runtime_safety_models.rs`：`oracle_replay_sibling_fds_do_not_fail_a_clean_runtime`
（复刻 8 -> 15 形状：兄弟 fd 在窗口内持有、干净 snapshot 通过；脏 snapshot 失败）
+ `oracle_verdict_ignores_foreign_fd_growth_but_catches_leak`（64-case proptest：
verdict 只依赖自有 snapshot）+ `termination_snapshot_truth_table_pins_quiescence`
与 `resource_balance_equation_pins_quiescence_form`（删任一合取项即按名失败）+
`rent_lease_differential_matches_ledger_model`（生产 `RentLease` 链接差分）。

验证（measured，宿主单跑）：`just fast` RC=0（safety models 16/16）；
`cargo test --test test_protocols` 并行单跑 92/92 通过（8.25s），含此前失败的
`guard_drop_reports_drain_outcome`、`inv4_metrics_fold_and_generator_truth`、
`real_flavor_schedule_integrity_and_quiescence`、
`drop_with_accept_in_flight_publishes_timed_out`。未重跑刷绿，失败文本保留在案。

## RST accept 用例：内核交付已被 reset 的连接（2026-12-13，fixed）

**失败文本**：`runtime_regressions::accept_transient_client_rst_does_not_break_listener`
在 VM `just check` 中于 `tests/runtime_regressions.rs:1017` 失败：
`read probe: Os { code: 104, kind: ConnectionReset }`。accept 本身成功，
失败发生在对其后交付的 stream 执行 `read_rent` 时。

**机制隔离（pure-std 探针，measured，VM 内核
`7.2.12-orbstack-00394-gbecdd6130068`，完全不经本库）**：5 条
SO_LINGER(0) abort 的连接全部被 Linux 内核当作成功连接交付给
`accept()`，第 6 次交付才是真客户端；被交付的 RST socket 在 accept 时
`SO_ERROR=104`、`TCP_INFO.tcpi_state=7`（TCP_CLOSE），真连接为
`0` / `1`（ESTABLISHED）。即原测试注释假设的"Dawrin/Linux 把带 RST 的
embryonic socket 放进 backlog 并由 accept 吸收"在 Linux 上不成立：
RST 连接直接进入 accept 队列。睡眠 200ms 后再 accept 的形状复现相同
结果，排除时序竞态——是内核交付语义，不是调度抖动。

**处置**：`AsyncTcpListener::accept` 的两个交付点（同步 fast path 与
异步 completion 路径）新增 `accepted_stream_was_aborted` 判别：
Linux 下 `getsockopt(TCP_INFO)` 取 `tcpi_state`，仅 `TCP_CLOSE`（7）
视为已被对端 reset 的死连接并丢弃重走循环（与既有
`is_transient_accept_error`/`is_transient_stream_setup_error` 的吸收
先例同形：trace 日志 + continue）。FIN 正常关闭的连接处于
`TCP_CLOSE_WAIT`、缓冲数据仍可读，不在丢弃范围内。
非 Linux 平台 `TCP_INFO` 不可用，谓词恒 false，行为不变。
代价：每次成功 accept 多一次 getsockopt 系统调用（owner 线程本地，
无共享状态/锁/atomics，架构审计见提交说明）。

**探针与验证（measured，VM 双腿单跑，未重跑刷绿）**：
`accept_transient_client_rst_does_not_break_listener` 与新增的守恒 pin
`accept_fin_closed_client_payload_is_still_delivered`
（FIN 关闭后负载仍须交付，钉住"只丢 TCP_CLOSE"决策）在 io_uring 与
epoll 两后端均 1 passed。libc 未导出 `TCP_CLOSE` 常量，代码用具名
字面量 7 并注释出处。

## slot 残留：已回收身份的迟到 cancel 把死 token 重新 stamp 进 slot（2026-12-13，fixed）

**失败文本**：VM 并行 `test_protocols` 中 3 例 tonic 在 worker 于
`src/cpu.rs:666` 的 `recycle_unprepared_slot` panic（`left: 21474836481, right: 0`）
后经 `tests/tonic_grpc_client.rs:148` 的 join 断言失败。同批 QUIC 一例
（`left: Drained, right: TimedOut`）在 slot 修复后同跑转绿，因果为 inferred。

**机制（探针 measured，宿主单跑复现逐位同值）**：迟到 cancel 作用于已消费并回收
（代际账本归零）的 token 时走不到 stale 检查（只拦 `token_id != 0` 的 slot），
末尾 `prepare_slot` 把死 token 重新 stamp 进 slot（`discarded=true`），该 idx 后来
发给永不 prepare 的 parking poll，fused drain 回收时撞
`recycle_unprepared_slot` 的 `token_id==0` debug_assert。

**修复**：`IoProvider` 加 `is_live_iotoken`（默认恒 true，其余后端不变；io_uring/mio
查各自 `io_slot_generations`，`gen==0` 判死）；`cancel_and_discard` 入口先验存活，
死 token 直接 return 不碰 slot/backend。探针
`cancelled_dead_token_does_not_restamp_released_slot` 入 `src/cpu.rs` tests 为永久 pin；
守卫语义清单（live completed/terminal 立即回收、in-flight 标 discarded 待迟到 CQE、
readiness 同步回收、重复 abandon 不双释）由 `cpu::` 全组 20 例保住。既有
`abandoned_slot_discards_late_completion_even_when_cancel_request_is_rejected`
改走 recording provider 种子：原手造 token 23 在真实后端账本中判死，守卫按设计收紧，
非回归（mio 对 `Op::Nop` 返回 Unsupported，种子不能走真实 submit）。
架构审计：只读代际表查询，无新共享状态/锁/atomic/runtime/阻塞/跨核流量。

**验证（measured）**：宿主探针修复前 RC=101（`left: 21474836481`）→ 修复后绿；
宿主 `cargo test --lib cpu::` 20/20、`just fast` RC=0；VM io_uring 腿
（内核 `7.2.12-orbstack-00394-gbecdd6130068`）`cpu::` 20/20、tonic 子串组 27/27、
`test_protocols` 全目标 91/92（仅剩下条线程数一例）。epoll 腿见 oracle 条目。

## 线程数 oracle：进程全局量并行不可归因，降为观察（2026-12-13，fixed）

**失败文本**：`grpc_engine_matrix::engine_serve_handle_unary_rpc_and_shutdown_with_timeout_drains`
在 VM 并行全目标下断言 `left: 17, right: 25`、epoll 过滤组下 `left: 15, right: 41`
（`thread count changed during server operation: per-future thread spawn? (finding S3)`）；
全路径单跑绿。与后端无关、与并行度有关：数的是 `/proc/self/task` 进程全局量，
并行兄弟的 runtime/tokio driver 全算进受害者头上。

**定性**：与已处置的 fd oracle 同类（`e1eaae9` 先例）。`test-regular` 用
`--test-threads=1` 时该断言可归因，正式 gate 不受影响；但默认并行形态下它必然误报，
且无 per-runtime 线程计数真相源可替代（`CoreTerminationSnapshot` 无线程维度，
`join()` 成功本身即每 worker 已退出的可归因判据）。

**处置**：线程数降为观察（采样 + eprintln，永不断言）；finding S3 的问题由
`shutdown_with_timeout` drained + listener 拒连 + `runtime.join()` 成功回答
（fallback 线程若存在，会活过 join）。

## quinn_and_h3_quinn_run_on_miniss 并行敏感（2026-12-13，fixed 2026-12-27）

**现象（measured）**：VM io_uring 全目标并行单跑（oracle 修复后）91/92，仅此一例失败；
全路径单跑（0.13s）与 `quinn_h3::` 组内并行（5/5，6.04s）均绿。本轮 tail 截断未留其
panic 文本，确切断言行待下次全目标复现时捕获。

**panic 原文（2026-12-25 复现，VM io_uring，`--test-threads=1` 全量套件）**：
`quinn_h3::quinn_and_h3_quinn_run_on_miniss` panicked at `tests/quinn_h3.rs:190:10`:
`QUIC/H3 exchange timed out: TimeoutError`（该例 5 s 总超时；同一提交当天 3 次
同命令全量运行 92/92 通过，本轮 91/92 —— 与 QUIC 无关的批次改动未触
`src/quic*.rs`，仍归入本 open flake 条目；单跑隔离结果另记）。

**定性（inferred）**：该例含 endpoint rebind/migration 竞态（注释自认服务端 accept
可能在 rebind 后才 poll）与多处 1s `timeout`，并行负载下时序窗收紧，同 findings #39
的负载敏感类。无证据指向 slot/oracle 本批改动（本批未触 QUIC 代码）。

**处置**：open。按 MUST NOT #9 待独立隔离：下次复现捕获 panic 原文后写单跑探针；
不抬 timeout、不重跑刷绿。此条不阻塞本批提交，`test-regular` 串行形态下该例无此问题。

**阶段探针（2026-12-26）**：该例原先只有外层 5 s 总超时，无法知道卡在哪个 await。
现已把每个无界 await（server endpoint accept/handshake/h3 connection/accept request/
resolve request/send_response/send_data/finish，client handshake/h3 connection/
send_request/finish/recv_response/recv_data/open reset stream）包进 `stage()`
助手：消耗 4.5 s 总预算的剩余部分，超时 panic 带阶段名（``QUIC/H3 stage `<name>`
did not complete inside the outer bound``）。下一次复现即可定位到具体 await；
仍 open，不改行为、不抬 timeout。

**修复记录（2026-12-27，fixed）**

**机制（measured，不是"负载敏感"）**：测试在客户端 `connect().await` 一返回就调用
`client_endpoint.rebind(rebound_socket)` 换一个新的本地 UDP 端口。quinn 的
`ConnectionDriver::poll` 次序是 `process_conn_events` → `drive_transmit` →
`drive_timer` → `forward_app_events`（`Connected` 在最后一步唤醒应用）。Linux 的
`MinissUdpPoller::poll_writable` 过去总是先提交一个 `ReadinessArm` 再立刻 poll 一次，
而**新建的 arm 不可能在同一次调用内完成**（它的 CQE 只能由事件循环下一轮 drain
投递），于是 `drive_transmit` 里的 `poll_writable` 返回 `Pending`，把刚生成的客户端
握手完成报文存进 `buffered_transmit` 就返回；同一个 poll 随后把 `Connected` 交给
应用。应用线程立刻 rebind——连接的 socket 被 `ConnectionEvent::Rebind` 换成新端口
——缓冲的 Finished 于是从**新源端口**发出。对端此时仍是 `is_handshaking()`，
quinn-proto `handle_packet` 开头即 `if self.is_handshaking() && remote !=
self.path.remote { return; }`，把新端口的报文全部丢弃，握手永不完成：服务端卡在
`server handshake`（`incoming.await`），客户端卡在 `client h3 recv_response`。

**复现与证据（VM io_uring，默认 DEFER_TASKRUN + SINGLE_ISSUER）**：单跑循环 3/50、
再 1/117 失败（阶段探针分别指向 `client h3 recv_response` 与 `server handshake`）。
gdb 现场：应用 runtime 与 `miniss-core-0` 两个线程都在 `park`（无 pending CQE）⇒
逻辑死锁而非丢唤醒。带 `MinissUdpSocket::try_send` 临时代码的失败 run：`client
handshake` 之后 `[test] rebinding to <新端口>`，随后握手完成报文（1200 字节）的
`local=` 是新端口；成功 run 里同一条 1200 走旧端口、rebind 在其后。同一构建把
`MINISS_URING_COOP_TASKRUN=1` 时 0/30（窗口收窄而非另一条路径）。

**修复**：`MinissUdpPoller::poll_writable` 的 non-macOS 分支在 arm 之前先做一次
零超时 `poll(POLLOUT)` 同步采样（与 macOS 分支同形，且不阻塞）：可写立即
`Ready(Ok(()))`，确实不可写才 arm `ReadinessArm`。这样 `drive_transmit` 在
`forward_app_events` 唤醒应用之前就把 Finished 交给内核（`try_send`），rebind 只会
影响之后从新端口发出的报文（对端已 Established，走 migration 路径）。顺带消掉每个
新 poller 第一次（及每次 arm 用完后）发送的一次多余事件循环往返。

**钉测试**：`tests/quic_tests.rs::first_poll_writable_on_a_writable_socket_is_ready`
——新建 poller 对可写 UDP socket 的第一次 `poll_writable` 必须 `Ready`（单跑确定性
pin；变异：把同步采样删掉，该钉 0.02 s 按名失败，已实测）。端到端：该例 VM io_uring
300/300、VM epoll 100/100、macOS/kqueue 通过（修复前 3/50）。不抬 timeout、不改
测试断言。

**处置**：fixed。

## drop_with_accept_in_flight io_uring 腿发布 Drained（2026-12-13，fixed）

**现象（measured）**：VM io_uring 腿（内核 `7.2.12-orbstack-00394-gbecdd6130068`）
单跑 `quic_shutdown_props::drop_with_accept_in_flight_publishes_timed_out`
失败，panic 原文：`assertion left == right failed: an accept in flight
across the close must drain to TimedOut inside the bound, never to a
silent Drained`（left=Drained，0.14s 内失败——状态读到时已是 Drained，
非等满 bound）。同命令 epoll 腿绿（3.11s）。发布 `Drained` 的唯一出口是
`wait_idle()` 在 bound 内完成（`src/quic/shutdown.rs` bounded_drain）。

**探针改版（measured）**：冻结由墙钟 `busy_spin_poll(3s)` 改为事件释放
`busy_spin_until_released`（`tests/common/probe.rs`），freeze admission
挪到 tracked/engaged receipt 之后（否则 spin 抢占 shard 首轮、client
首 flight 发不出——上一跑 panic 为 tracked receipt 的 TimeoutError）。
epoll 腿改版后 5.08s/3.11s 两跑均绿且不再依赖 1s 时序余量；io_uring 腿
改版后暴露：endpoint 在 bound 内即 idle。此前墙钟版在 io_uring 的绿依赖
3s 冻结跨过 bound 恰好挡住 idle 时序（inferred），不是后端语义保证。

**定性（inferred）**：待隔离。可能机制：io_uring 腿上未完成握手的
connection 在 endpoint close 时被直接移除（不等 3×PTO），或 server driver
在同 shard 的轮次使 wait_idle 更早完成。需单跑探针量化 close→idle 时长
与 connection 状态后再定处置；不抬 bound、不重跑刷绿。

**处置**：fixed（2026-12-26）。现测试本身就是确定性探针：client runtime 用
`DropInboundRuntime` 丢弃全部入站包（握手永远完不成 → accept 由构造保持在途），
`tracked_rx` 收到 tracked receipt 后才 close，不再依赖墙钟冻结/1s 余量；VM 两腿
实测 io_uring 4.08 s、epoll 4.07 s 均按合同发布 `TimedOut`（bound 内、非 Drained）。
`test-regular` 串行形态下该例在 io_uring 腿的历史结果见 findings #66、S3 及本条。

## DEFER_TASKRUN × multishot recv: 终端 CQE "不到"（2026-12-25，fixed）

**初报（2026-12-25 上午，归因错误）**：把 `DEFER_TASKRUN` + `SINGLE_ISSUER` 提为
io_uring 默认后，lib 套件两个既有 socket multishot 测试确定性挂死（
`multishot_peer_close_posts_eof_marker_and_releases_the_slot` 90 s 超时；
`multishot_ring_exhaustion_terminates_arm_and_republishes_on_pop` 15 s 超时）。
当时只有 strace（syscall 层）证据：arm 提交后 `io_uring_enter(GETEVENTS)` 一路
`-ETIME`，于是把现象记成"内核 DEFER_TASKRUN 下不投递终端 CQE"。**这个归因是
错的**（见下）。

**eBPF 时间线（2026-12-25 晚，root cause；工具
`scripts/ebpf/io_uring_completion_timeline.bt <comm>`，原始日志存
`bench/results/uring-flags-2026-12-25/ebpf-*.log`）**：

- peer-close 场景（DEFER）：提交 enter 内 `io_submit_sqes → io_issue_sqe →
  io_recv(-EAGAIN) → io_arm_poll_handler → io_req_local_work_add`；数据 CQE
  由 `io_fill_cqe_aux` 投递（ret=1）。下一次 GETEVENTS enter：
  `io_cqring_wait → io_run_local_work → io_poll_task_func → io_req_task_complete
  → __io_submit_flush_completions`，`io_cqring_wait_ret=0`（终端 CQE 已入队）。
  **内核两个 CQE 都投了**。
- 用户侧逐轮打印（临时探针）：DEFER 下 iter1 `results=1`（`final-bytes`），
  iter2 `results=1`（空 EOF 标记）。`queued_results` 是 **pop**，而旧测试循环
  `let results = queued_results(...); if results.len() >= 2 { break }` 每轮
  把上一轮结果丢掉 —— DEFER 下数据 CQE 在 submit enter 入队、终端 CQE 在下一
  次 park 的 local work 入队，分两轮到达，就永远凑不齐 2。非 DEFER 时
  `io_req_normal_work_add` 的 normal task_work 在每个 `write`/`close` 系统调用
  退出时跑，两个 CQE 在同一轮到达，恰好掩盖了测试 bug。初报里"只有 strace"
  在 syscall 层看到的只有 wait 返回 `-ETIME`（用户态早把 CQE 取走却丢弃了），
  因此误判为内核不投递。
- ring-exhaustion 场景（对照 COOP / DEFER 两条时间线）：COOP 下每次 `write`
  退出都跑 task_work，4 字节小写被拆成 4 个 4 字节 CQE + ENOBUFS；DEFER 下 local
  work 只在 park 的 GETEVENTS 里跑，5 次写已合流成 20 字节，一次 recv 进一只
  buffer、再读到 EOF。两种都是合法内核语义；原断言"4 个 4 字节 chunk"依赖的是
  task_work 时机，不是 runtime 契约。

**修复**：
- 两个测试循环改为跨轮累加（`results.extend(queued_results(...))`）并加 5 s
  有界断言（挂死变成按名失败）。
- ring-exhaustion 改为写 5 个 **64 字节**（= buffer 大小）块：每只 buffer 恰被
  一次 recv 消费，第 5 次必然 ENOBUFS —— COOP/DEFER 两种时机下都确定性得到
  4×64B + ENOBUFS（4 字节写入会因合流而依赖时机）。
- 新钉 `defer_taskrun_multishot_recv_delivers_both_cqes_across_drain_rounds`
  （显式 DEFER+SINGLE 请求，断言数据 CQE 与空 EOF 标记 500 ms 内按序到达、槽与
  租约归零）。变异验证：backend 丢掉 EOF marker 时，该钉与 peer-close 测试都按名
  失败。
- 默认提升落地：`DEFER_TASKRUN` + `SINGLE_ISSUER` auto-on（`COOP_TASKRUN` 回
  opt-in），`Requires` 规则加"auto 依赖方遇显式 off 让位"（`SINGLE_ISSUER=off`
  不再启动报错），plain-ring 回退阶梯改为"taskrun 旗标全非显式 on 才回退"；
  VM lib 套件 258/258 通过。

**处置**：fixed。初报的"内核不投递"作废；教训：syscall 层 strace 只能证明"没取到"，
完成路径的 ground truth 要用 kprobe 时间线（`scripts/ebpf/
io_uring_completion_timeline.bt`），且测试辅助函数若会 **pop**，消费循环必须
累加、界限必须有界（挂死 → 按名失败）。

## DEFER_TASKRUN：忙 shard 不 park 时 deferred local work 永不运行（2026-12-25，fixed）

**现象（measured）**：关闭上一条（测试累加 bug）后，在给出的
`DEFER_TASKRUN` + `SINGLE_ISSUER` 默认下跑 VM io_uring 全套件，`test_io` 的
`readiness_guard_cross_thread::{foreign_thread_drop_reaches_the_owner_shard,
reserved_arm_foreign_drop_uses_the_retirement_lane}` 失败，bounded wait 5 s
超时：ledger `descriptor_leases_held` / `pending_ops_live` 停在高 1 的位置
（异线程 drop 的 `CancelIoToken` 已路由到 owner，但被取消的 `PollAdd` 的终端
CQE 没来，`cancel_and_discard` 之后槽位一直 `discarded=true`）。这两例用
`keep_shard_awake` 让 shard 全程不进入 `park`（保持 ready queue 非空）。

**根因（kernel 语义 + 我们的 flush 形态）**：`DEFER_TASKRUN` 把 task work 推迟到
"带 `GETEVENTS` 的 `io_uring_enter`"（io_uring_setup(2) 与内核
`io_cqring_wait`/enter 路径）。我们的 `UringBackend::do_flush` 走
`ring.submit()` = `io_uring_enter(to_submit=N, min_complete=0, flags=0)` ——
**不带 GETEVENTS**；`park` 的等待 enter 带 GETEVENTS，所以空闲 shard 没问题。
忙 shard（ready queue 一直非空、`begin_sleep` 为 false）从不 `park`，于是
`io_submit_sqes` 期间产生的 deferred local work（poll-cancel 的完成、multishot
retry 等）永远没人触发。`COOP_TASKRUN` 下 task_work 是 normal task work
（`TWA_SIGNAL`，任意系统调用退出即跑），所以旧默认下不显现（此前同套件多次
全绿）。

**修复**：`do_flush` 在 `resolved_features().defer_taskrun` 为真时用
`Submitter::enter(to_submit, 0, EnterFlags::GETEVENTS, None)` 提交：内核先
`io_submit_sqes`，再在同一个 enter 里跑 deferred local work
（`io_run_local_work_locked(ctx, min_complete=0)`），`min_complete=0` 不阻塞、
不多一次 syscall。`COOP_TASKRUN`/非 DEFER 路径保持 `ring.submit()` 不变。

**钉测试**（两条都由变异验过：把 flush 改回 plain `submit()`）：
- 新增后端级 `io::uring::tests::defer_taskrun_flush_runs_deferred_local_work_without_park`
  （[src/io/uring.rs]）：显式 DEFER 请求，arm 一个 pipe `PollAdd`、`cancel(token)`，
  之后**只** `flush_logged()` + `drain_completions()`、从不 `park`——终端完成与
  ledger 释放必须在 2 s 内完成；plain-submit 变异下 2.01 s 按名失败。
- 既有 `readiness_guard_cross_thread` 两例 busy-loop 测试即真实场景回归钉：
  plain-submit 变异下 5 s 上限失败（本次 12.03 s 总耗时）。

**处置**：fixed。与上一节一并构成 `DEFER_TASKRUN` 默认化的前置修复；教训：内核把
deferred work 绑在"带 GETEVENTS 的 enter"上时，**任何**不走 park 的提交路径都必须
自带 GETEVENTS，否则忙 shard 上的完成会饥饿——忙循环测试是这类语义的必测腿。
