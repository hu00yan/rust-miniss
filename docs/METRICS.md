# Runtime metrics and integrations

`MultiCoreRuntime` owns shard-local counters. Each worker pushes its counters
into a single-writer slot at its event-loop boundary, and a scrape reads those
slots directly on the calling thread — no control-plane thread exists. The
runtime does not own a process-global registry or a metrics HTTP endpoint.
Applications choose how often to scrape and how to consume or export the
snapshots.

## Provider-neutral snapshot API

Use `metrics_snapshot` when the application wants a fresh collection of all
shard values:

```rust,no_run
use rust_miniss::MultiCoreRuntime;
use std::time::Duration;

let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
let snapshot = runtime.metrics_snapshot(Duration::from_secs(1)).unwrap();
for core in &snapshot.cores {
    println!("core={} spawned={} completed={}", core.core_id, core.tasks_spawned, core.tasks_completed);
}
```

`RuntimeMetrics` contains the per-shard `CoreMetricsSnapshot` values. These
public data structures are the general integration surface: an application can
map them to its chosen metrics SDK, telemetry pipeline, diagnostics endpoint, or
logs without requiring the runtime to know that backend. A scrape is control
plane work that never messages or wakes a worker; do not call it in a
per-request hot path.

`metrics_view()` returns a view assembled from the current slot contents,
including its sample time and duration. `metrics_refresh(timeout)` is the same
read — the `timeout` parameter is retained for API compatibility and has no
effect, because no shard round trip remains to bound. `MINISS_METRICS_INTERVAL_MS`
(default 1 second) is the startup-resolved cadence reference for embedder-side
scrape or log loops; the runtime itself runs no timer on it. How often workers
refresh those slots is bounded independently by `MINISS_METRICS_PUBLISH_MIN_MS`
(default 10 seconds, `0` = every loop turn): a scrape may observe a snapshot up
to that interval old, which is safe because published snapshots carry
cumulative monotonic counters, and the worker's final publication at shutdown
always runs regardless of the interval.

## Optional Prometheus text exposition

`MetricsView::render_prometheus()` is a dependency-free convenience formatter,
not a requirement of the snapshot API. The runtime does not register itself in
a process-global Prometheus registry and does not start an HTTP server. The
application owns the endpoint, scrape policy, access control, and lifecycle.

For a runnable minimal endpoint and the expected content type, see
[`examples/metrics_export.rs`](../examples/metrics_export.rs). A Prometheus
server can scrape that application-owned endpoint, for example:

```yaml
scrape_configs:
  - job_name: miniss
    metrics_path: /metrics
    static_configs:
      - targets: ["127.0.0.1:9090"]
```

The exported descriptor table includes the per-shard HTTP server connection
counters (`miniss_http_connections_accepted_total`,
`miniss_http_connections_drained_total`, `miniss_http_connections_active`), the
HTTP/2 handshake-deadline eviction counter
(`miniss_http_handshake_deadline_evictions_total`) and
`miniss_io_kernel_timeouts_fired_total`, next to the runtime, QUIC and timer
series. The text formatter emits one sample per shard with a `shard` label plus
an unlabelled runtime-wide value. Counters merge by sum. Gauges use the merge rule
of each descriptor: additive gauges sum, while high-water marks use max. Users
who need a different naming, label, registry, or exposition format can consume
the generic snapshot values and implement that mapping in their application.

## Resource-balance diagnostics (debug builds)

`CoreMetricsSnapshot` is the request-path metric surface: plain shard-local
counters, published at the event-loop boundary, read by a scrape. Shutdown
*accounting* is a separate, narrower surface with different consumers — gate
tests and lifecycle regressions, not telemetry pipelines. It lives in
`RuntimeTerminationSnapshot::cores[i].resources`
([`ResourceBalanceSnapshot`] in `rust_miniss::io`), published once per worker on
exit from the same owner thread that mutated the tables.

### What is counted

Two resource families, the pair the forensics review
(`docs/review/defect-forensics-2026-10.md`, pattern P3) identified as
structurally error-prone because their acquire and release paths live in
different functions, files, and completion arms:

| Resource | Acquired | Released | Live (ground truth) |
|---|---|---|---|
| descriptor leases | entry installed in the backend lease table (submit / registration arm) | entry removed at terminal reclaim | `descriptor_leases_held` — owner-thread scan of the lease table |
| pending operations | entry admitted into the backend pending set (slab for io_uring, slot table for mio) | entry removed (terminal CQE, cancel, submission failure) | `pending_ops_live` — owner-thread occupancy count |

### The invariant is a balance equation, not "always zero"

```text
released == acquired - in_flight        asserted at every drain/park tail
released == acquired  and  in_flight == 0   asserted at quiescence
```

`in_flight` is read from the backend's own table — the ground truth — not from
a third counter, so the equation catches a release path that clears the table
without counting, a count with no table transition, and a pending entry that is
removed and neither counted nor recycled. It deliberately does **not** catch a
resource that is never released at all: that entry stays in the table, the
equation still balances, and only the quiescence half (`held == 0`,
`live == 0`) reports it. Between those two halves every legitimate in-flight
set is allowed; nothing here requires the counters to be zero mid-run.
Assertion sites (all on the owning thread, all inside the debug gate): mio
drain tail, mio poll-error tail, mio park entry, mio park tail; io_uring fused
drain tail, io_uring plain drain tail, io_uring park entry, io_uring park tail.

### Cost in a release build

The counter mutations and the assertion table scans are gated on
`cfg!(any(test, debug_assertions))`, which is a compile-time constant: a
release build contains none of them, and the hot path is byte-identical to a
build without this module. What survives is the once-per-worker-exit
publication, which reads the real table occupancy.

Consequence for readers in a release build: the four `*_acquired` / `*_released`
fields read `0` while `*_held` / `*_live` remain accurate, so
`is_balanced_and_empty()` degrades to the quiescence half (`held == 0 &&
live == 0`) and `CoreTerminationSnapshot::is_zero()` still reports a retained
lease or a live pending op. A consumer that wants the full equation (for
example a test asserting that an operation *was* admitted) must run in the
debug/test profile — every `just` gate recipe does.

### Test-side oracle

`tests/common/quiescent.rs` exposes `QuiescenceGuard` and `assert_quiescent!`,
which run a body against a fresh runtime and then assert both halves:

1. the post-`join` termination snapshot `all_zero()` — now including
   `resources.is_balanced_and_empty()`; and
2. process open-fd count growth ≤ `FD_TOLERANCE` (2) after the runtime is
   dropped (`/proc/self/fd` on Linux, `/dev/fd` on macOS), with a bounded
   settle window.

`assert_quiescent!` is meant to be the last line of any runtime-constructing
test. Migration is incremental: `tests/shutdown_quiescence.rs` holds the
initial guarded set (loaded shutdown with timer tasks, pending UDP socket
leases), plus `tests/readiness_guard_cross_thread.rs` (a readiness arm dropped
on a foreign thread, retired through the owner shard's bounded inbox), curated
from `just stress` into `test-regular` so the oracle runs on
every commit. Known limitation: the fd half counts the whole process, so two
tests in one binary holding runtimes concurrently can see each other's
descriptors — recorded as finding #49 in
`docs/review/runtime-safety-findings.md`; guarded tests pass
`--test-threads=1`, and the assertion must not be loosened to hide it.

### Readiness arms contribute no counters

The readiness-arm guard (`rust_miniss::io::arm_readiness`, see
`src/io/readiness.rs`) adds **no** ledger counters. Its only effect is to force
an abandoned arm through the backend's existing single release point, so one arm
is one `lease_acquired` + `op_acquired` at submit and exactly one of each at
retirement — that is what keeps the equation exact rather than double-counted.
The one number it does maintain,
`rust_miniss::io::unrouted_readiness_arm_releases()`, is a **drop-path
diagnostic**, not telemetry: a thread-local count of arms this thread dropped
with no route back to their owner shard (MUST #9's "routing failure must be
observable"). It is zero on every clean thread and is never read by the data
plane. The shard-side oracle for the same event is the quiescence half above:
an unroutable drop leaves the arm in the backend tables, so `held` / `live`
report it at shutdown.

The opt-in reserved route (`arm_readiness_reserved` +
`RetirementReservation`, used by the QUIC poller) also adds no ledger counter.
It changes only *how* a foreign-thread token enters the shard's single bounded
owner mailbox — a pre-reserved slot credit on the same channel instead of a
best-effort ordinary post — and the terminal reclaim is the same backend release
point. The reservation itself is admission capacity, not a resource: it is
visible through `CoreHandle::io_retirement_counts()` as
`(queued_retirements, reservations)` and is released exactly once (in place on
completion/owner-thread retirement, or by the owner after it processes a
reserved hand-off).

### Consumer: the user-space chaos suite

`tests/chaos_harness_{tcp,http,grpc}.rs` (`just chaos`, Tier 3) are the only
tests that apply this oracle to *hostile* traffic rather than to an orderly
shutdown: connection floods, RST storms, half-open slow-loris connections,
malformed protocol frames, concurrent-limit floods and mid-request kills. They
reuse `QuiescenceGuard` unchanged — no second ledger, no relaxed thresholds —
so a descriptor lease, pending operation or permit that a hostile client leaves
behind shows up in the same balance equation as a clean-shutdown leak. The churn
scenarios additionally sample `open_fd_count()` *while* the runtime is alive
(`tests/common/quiescent.rs`, now `pub`) because a leak that the end-state
oracle would catch after `join` is more useful when attributed to the round that
produced it.
