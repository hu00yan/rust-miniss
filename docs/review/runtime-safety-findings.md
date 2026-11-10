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
7. Resolved: `RuntimeTerminationSnapshot` reports owner-local task, ready, timer, message, completion, submission, operation, and descriptor counts after worker exit. `multicore::tests::termination_snapshot_is_zero_after_join` and loaded-shutdown regressions assert the snapshot is all-zero; this is post-join evidence, not a live quiescence oracle.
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
    处置：**open**（本分支不修 QUIC sim 静止性，属跨子系统）；探针=上面的
    精确 `Schedule`，修复后应把该回归文件正式纳入 `tests/` 作为留驻 pin。
    按合同纪律：不以"多跑几次绿"结案，不放宽 `assert_sim_drained`、不跳过
    用例；`work/io-uring` 分支的 `just check` 绿跑是"本用例未被抽中"的结果，
    不代表该缺陷消失。

65. **一次未复现的 `cargo test --lib` 单例失败（macOS，重建后）**
    (2026-11-08, io_uring salvage 验证期): 216/1 出现一次（重建后立即），
    21 次复跑（12 普通/6 负载/3 强制重建）均未复现，具体测试未识别。候选
    机制为已登记的 #54（fd-table 复用竞态）或 #63（publication 顺序竞态），
    无证据指向新 diff。处置：open-but-dormant——若复现即升级为工作项，
    按 MUST NOT #9 走机制隔离；不以“没复现”结案。
