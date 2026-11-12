# UX Friction Ledger

User-facing friction found by exercising the public surface as a *user* would
(not by reading `src/`). Every entry cites the run that produced it and the
disposition. Semantics-level defects live in
`docs/review/runtime-safety-findings.md`; this file is about what a user hits
while using a defensively correct runtime.

Produced by `tasks/chaos-harness.yaml` (`just chaos`, 2026-11-12).

---

## UX-1 `MultiCoreRuntime::shutdown_with_timeout` returns `Ok` while workers are still alive

**What a user sees.** The method name and the `Ok(...)` result read as "the
runtime shut down within this window". It does not mean that: the timeout is the
*graceful phase's* budget. When it expires, the call sets the force flag, wakes
every worker and returns `Ok` **immediately**, with the workers still running.
The user must call `join()` (or `join_with_timeout`) to learn whether anything
actually exited.

**Evidence.** `tests/chaos_harness_tcp.rs::tcp_runtime_shutdown_during_pending_read_is_bounded_and_quiescent`
parked a `read_rent` on one connection and first measured the call with a 10 s
window:

```text
shutdown stretched past its bound with a parked read: 10.001628875s
```

Exactly the window, and `Ok`. A second 10 s wait was then spent inside
`join()`. The scenario now uses a 500 ms window and asserts the window (not a
"shutdown completed" claim), because that is the real contract.

**Why it matters.** A shutdown path that reports success and then needs another
call to be truthful is exactly the shape that turns a clean restart into a
"leaked worker" incident: the caller has no error to act on.

**Disposition (fixed 2026-11-12, `tasks/chaos-findings-fixes.yaml`).** The
result no longer lies: `MultiCoreRuntime::begin_shutdown_with_timeout` returns
`ShutdownOutcome::{AllWorkersExited, Escalated}` — `AllWorkersExited` only when
every per-core exit flag was already set inside the window, `Escalated` when the
window expired (force flag set, every worker woken, and the call returning
*without* waiting for them). `shutdown_with_timeout` keeps its signature and
behaviour (124 call sites, several deliberately relying on the graceful-window
contract) but its doc now states that `Ok` means "the shutdown was signalled /
the window elapsed", never "every worker exited".

Pinning test: `tests/chaos_harness_tcp.rs::
shutdown_with_timeout_reports_escalation_instead_of_ok` — both halves (a parked
read reports `Escalated` after the window; an idle shard reports
`AllWorkersExited`), so collapsing the distinction in either direction fails.
Mutation evidence: making the escalation path return `AllWorkersExited` makes
the pin fail with `[chaos-witness] shutdown with a parked read: AllWorkersExited
after 200ms`. Decision record: `docs/DECISION_LOG.md` 2026-11-12.

---

## UX-2 gRPC client `connect` reports success against a peer that never speaks HTTP/2, and the real cause is thrown away

**What a user sees.**

1. `MinissGrpcTransport::connect_with_timeout` documents "TCP connect +
   HTTP/2 handshake" (`src/grpc.rs:729-731`) but returns `Ok` as soon as the TCP
   connect succeeds — h2's client `handshake(..)` resolves before the peer's
   SETTINGS frame.
2. The failure then appears on the **first RPC** as
   `Code::Cancelled` / `"operation was canceled"`, which names neither the peer
   nor the cause.
3. The underlying `hyper::Error` ("peer sent an invalid HTTP/2 preface"-class
   diagnostic) is dropped by `let _ = connection.await;`
   (`src/grpc.rs:758`), so there is nothing to find in the logs either.

**Evidence.** `tests/chaos_harness_grpc.rs::grpc_client_errors_are_typed_and_bounded`
against a listener that answers `NOT-HTTP/2\r\n\r\nthis is not a protocol\r\n`:

```text
[chaos-ux] garbage peer: connect -> None,
           first RPC -> Some("status The operation was cancelled: operation was canceled")
```

(Both steps bounded — no hang. `Code::Cancelled` rendered by tonic's `Code`
`Display` plus h2's own "operation was canceled" message, hence the doubled
wording.)

**Why it matters.** The most common real-world cause of this shape is a
misconfigured port (an HTTP/1.1 or TLS port instead of the gRPC port). The user
gets "cancelled" with no address and no hint, from a call that "connected".

**Disposition (fixed 2026-11-12, `tasks/chaos-findings-fixes.yaml`).** All three
symptoms are gone:

1. `connect_with_timeout` now waits for the peer's mandatory SETTINGS frame
   inside the caller's bound, so `Ok` means "TCP + HTTP/2 handshake completed".
2. A non-h2 peer fails **at connect** with
   `MinissGrpcClientError::Handshake { addr, cause }` — the address and the
   concrete cause are in the message, e.g.
   `gRPC HTTP/2 handshake with 127.0.0.1:57907 failed: peer's first frame is
   type 0x2d, expected SETTINGS (0x04)`.
3. The connection driver's `hyper::Error` is logged with the peer address
   instead of being dropped by `let _ = connection.await`.

Pinning test: `tests/tonic_grpc_client.rs::
connect_to_a_non_h2_peer_fails_at_connect_with_the_address` (two non-h2 peers:
an HTTP/1.1 answer, and a valid-looking h2 frame that is not SETTINGS).
Mechanism + decision record: `runtime-safety-findings.md` #69,
`docs/DECISION_LOG.md` 2026-11-12.

---

## UX-3 Misusing a control-plane-only API from a worker shard compiles and panics at runtime

**What a user sees.** `MinissServerHandle::shutdown_with_timeout`
(`src/grpc.rs:868`), `MinissGrpcServer::serve` (`src/grpc.rs:988`) and
`MultiCoreRuntime::block_on` panic with a clear message when called from a
worker shard ("it blocks the shard event loop and can deadlock"). The message is
good; the *timing* is the problem: the misuse compiles, and the panic lands
inside a shard, taking that shard's in-flight work with it (the runtime later
reports a worker failure at `join`).

**Evidence.** Source-level: the three `assert_not_on_worker_shard` call sites
above plus the panic text. Not exercised at runtime on purpose — a runtime
probe would kill a shard, and the point is that no compile-time separation
exists between control-plane and shard callers.

**Disposition.** Recorded as UX friction, not a bug: the guards are correct and
the messages are actionable. A future improvement is to make the split visible
at the type level (a `ControlPlane` handle that only the non-shard side can
obtain) so this becomes a compile error instead of a shard panic.

---

## UX-4 An unfinished HTTP/2 handshake has no server-side deadline (operator view)

**What a user sees.** Nothing. That is the friction: a connection that stops
mid-preface is held indefinitely, and no timeout, log line or metric says so.
Idle *established* connections get h2 keep-alive PINGs (30 s interval, 10 s
timeout); unfinished handshakes get nothing. See
`runtime-safety-findings.md` #70 for the mechanism and the run
(`16/16 unfinished h2 handshakes still accepted after 2.4 s`).

**Disposition (fixed 2026-11-12, `tasks/chaos-findings-fixes.yaml`).** The
server now has a handshake deadline (`DEFAULT_HTTP2_HANDSHAKE_DEADLINE`, 5 s):
an unfinished handshake is closed and logged
(`HTTP/2 handshake did not complete within the handshake deadline; closing the
connection`). It is a *handshake* deadline, not an idle timeout — once the
peer's SETTINGS frame arrives the watchdog stops, so established idle
connections stay governed by keep-alive.

Pinning test: `tests/chaos_harness_http.rs::
http_slow_loris_partial_preface_is_bounded` (16/16 evicted within
`deadline + slack`, healthy GET unaffected). Remaining operator gap, recorded in
`runtime-safety-findings.md` #70: the eviction is a log line, not yet a metrics
slot, and `examples/http_hyper_h2_echo.rs` still calls `serve_connection`
directly.
