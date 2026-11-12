# Release verification 2026-11-12 — Linux tests + baseline-vs-candidate performance

Task card: `tasks/release-verification-2026-11.yaml`
Baseline: `f4187e8` (origin/main = f4187e8, "the previous version")
Candidate: `b581f63` (host HEAD at verification time; later host commits are docs-only)

> **Status: IN PROGRESS.** This file is written first and updated as runs land, because
> two earlier attempts at this verification were killed by workspace shutdowns. Any
> section still marked `PENDING` has no evidence yet and must not be read as a pass.

## 0. Environment and evidence loss disclosure

| Item | Value |
|---|---|
| Host | macOS arm64, repo `/Users/huyan00/mycode/rust-miniss` |
| VM | OrbStack `ubuntu`, arm64 Ubuntu plucky, 7 vCPU, 15 GB RAM, up 1 min at resume |
| Access | `ssh ubuntu@orb` (OrbStack proxy) |
| Toolchain in VM | cargo/rustc 1.96.0, just 1.59.0, wrk 4.1.0, taskset, perl, ss |
| Repo copies in VM | `~/rel/base` = `f4187e8`, `~/rel/cand` = `b581f63` (verified via `git log -1`) |

**Evidence loss (disclosed, not hidden):** the previous worker's run was interrupted by a
workspace/app shutdown and the VM itself restarted (`uptime` = 1 min, `/tmp` freshly
created 16:45). Consequently:

- all `/tmp/perf-*` run directories (summary.csv + wrk logs) from the earlier session are
  **gone**; both `~/rel/*/target` build trees are gone as well;
- the only survivors are the driver scripts `/tmp/rel-perf.sh`, `/tmp/rel-perf2.sh` and the
  host-side test log `/tmp/rel-host-tests.log`.

The four S1 rounds the earlier session reported are therefore reproduced below **as quoted
prior-session numbers, marked as unverifiable artifacts**, and the whole measurement is
re-run from scratch in this session. The prior-session numbers are not used to reach the
verdict; only runs with surviving artifacts in this session (section 3) are.

Prior-session S1 numbers (quoted from the handover note, artifacts lost):

| round | base rps | base p99 | cand rps | cand p99 |
|---|---|---|---|---|
| r1 | 313,033 | 247 µs | 286,786 | 0.99 ms |
| r2 | 332,577 | 727 µs | 310,148 | 0.90 ms |
| mean | 322,805 | — | 298,467 (−7.5%) | — |

## 1. Linux test legs (`just check` in the VM, candidate `b581f63`)

All legs executed in a single detached leg-by-leg driver
(`/tmp/rel-tests-cand.sh`), state `rev=b581f63`, `git status` clean except the `target`
symlink; log preserved at `~/rel/results/tests-cand-1655.log` in the VM.

| # | Leg | Result | Evidence |
|---|---|---|---|
| 1 | `cargo fmt --all -- --check` | **PASS** | rc=0, no diff |
| 2 | `scripts/check_no_ignored_tests.sh` | **PASS** | `GREEN: no ignored Rust tests found.` |
| 3 | `cargo clippy --all-targets -- -D warnings` | **PASS** | rc=0, 27 s, no warnings |
| 4 | `cargo check --all-targets --all-features` | **PASS** | rc=0 |
| 5 | `check-backends` — `MINISS_IO_BACKEND=io_uring` | **PASS** | rc=0, full `--all-targets --all-features` check |
| 6 | `check-backends` — `MINISS_IO_BACKEND=epoll` | **PASS** | rc=0 |
| 7 | `just test-regular` | **FAIL** | `245 passed; 5 failed` in `--lib`, see §1.1 |
| 8 | `just docs-audit` | **PASS** | `README links and 7/15 baseline rows match their canonical sources.` |
| 9 | `just fast` (Tier 1) | **FAIL** | `check_tier1_negative_list.sh` RED on Linux, see §1.2 |

So the two red legs are exactly the two legs whose verdict is Linux-visible: the io_uring
unit tests and the Tier-1 negative-list scan that only applies `uring.rs` socket bans when
`sys.platform == linux`. Everything that can be evaluated on either platform is green.

### 1.1 `just test-regular` failure detail (candidate)

```
test result: FAILED. 245 passed; 5 failed; 0 ignored
```

All five are in the io_uring multishot-receive unit tests and all five fail on the
pending-op ledger invariant, not on timing:

| test | first assertion |
|---|---|
| `io::uring::multishot_recv_tests::multishot_cancel_all_purges_all_queues` | `src/io/uring.rs:5009` `assertion left == right failed: left: 1, right: 0` |
| `...::multishot_cancel_republishes_held_buffers_and_signals_termination` | `src/io/mod.rs:398` `pending op ledger imbalance at io_uring drain tail: acquired=1 released=0 in_flight=0` |
| `...::multishot_orphaned_results_do_not_poison_quiescence` | same ledger imbalance |
| `...::multishot_peer_close_posts_eof_marker_and_releases_the_slot` | same ledger imbalance |
| `...::multishot_ring_exhaustion_terminates_arm_and_republishes_on_pop` | same ledger imbalance |

**Determinism (MUST NOT #9 — no rerun-until-green):** three consecutive single-threaded runs
of the whole module gave the identical result (`FAILED. 8 passed; 5 failed`), and the two
sampled tests were then run one-per-process and still failed in `0.00s`
(`FAILED. 0 passed; 1 failed`). This is a deterministic unit-test failure, not a
load-sensitive flake; the mechanism probe is the ledger assertion itself.

**Baseline (`f4187e8`) comparison, same VM, same command shape:**
`FAILED. 209 passed; 3 failed`, and the three are the *same three* pre-existing
`multishot_recv_tests` cases failing on the *same* invariant
(`src/io/mod.rs:478` then, `src/io/mod.rs:398` now:
`pending op ledger imbalance at io_uring drain tail: acquired=1 released=0 in_flight=0`):

| test | baseline | candidate |
|---|---|---|
| `multishot_peer_close_posts_eof_marker_and_releases_the_slot` | FAIL | FAIL |
| `multishot_cancel_republishes_held_buffers_and_signals_termination` | FAIL | FAIL |
| `multishot_ring_exhaustion_terminates_arm_and_republishes_on_pop` | FAIL | FAIL |
| `multishot_cancel_all_purges_all_queues` | test absent | FAIL |
| `multishot_orphaned_results_do_not_poison_quiescence` | test absent | FAIL |

Adjudication: the candidate does not introduce this defect — 3/5 failures reproduce on
origin/main with the same acquired-without-release ledger imbalance. The 2 additional
failures are **new tests on the candidate that pin the same pre-existing leak**; they are
correct tests reporting a real bug, not a new bug. Consequence for the release: the
`test-regular` leg is red on Linux **both before and after** the 61 commits, so it is not a
regression *introduced by the release* — but it is also not green, so it cannot be reported
as a pass, and the pre-existing Linux ledger leak is an open defect.

### 1.2 `just fast` failure detail (candidate)

`scripts/check_tier1_negative_list.sh` reports, on Linux only:

- 5 registered lib tests matching the banned `^io::uring::tests::.*accept` pattern
  (`accept_burst_is_bounded_to_listener_backlog_and_overflow_closes_fd`,
  `multishot_accept_cancel_discards_late_success_cqe`,
  `multishot_accept_cancel_discards_queued_owned_fds`,
  `multishot_accept_cancel_drains_terminal_cqe`,
  `single_shot_accept_fallback_retains_address_storage`);
- 2 `src/io/uring.rs` test bodies containing `TcpListener::bind`
  (`single_shot_accept_fallback_retains_address_storage`,
  `multishot_accept_cancel_drains_terminal_cqe`).

On the macOS host the same script prints `GREEN: Tier 1 negative list check passed`, because
the socket bans are applied to `uring.rs` only when `sys.platform` is Linux. This is a
platform-sensitive gate, and it is red on the platform the release is being verified on.

**Baseline comparison:** `scripts/check_tier1_negative_list.sh` **does not exist** at
`f4187e8` (`git cat-file -e f4187e8:scripts/check_tier1_negative_list.sh` → absent; it was
added on this branch at `b58db9a`), and the baseline `fast` recipe did not call it. The
flagged *code* (`TcpListener::bind` / `AsyncTcpListener::bind` inside `src/io/uring.rs`
unit tests, including `single_shot_accept_fallback_retains_address_storage` and
`multishot_accept_cancel_drains_terminal_cqe`) exists verbatim at `f4187e8`.

Adjudication: no socket-using test was added by the release; what the release added is the
**gate** that detects them, wired into `just fast` — and on Linux that gate fails on the
branch's own tree. This is the candidate's own Tier-1 gate red, i.e. a workflow/scope
conflict between the new negative list and the pre-existing `uring.rs` unit tests. It is not
a runtime defect and it does not affect the shipped data plane, but "`just fast` passes" is
not true on Linux for `b581f63`.

### 1.3 Integration/example tests

`just test-regular` aborts at the `--lib` failure, so the integration and example test
binaries never ran in that leg. They were therefore run separately with the same skip list:
PENDING.

## 2. Host-side tests already on record (context only, not the Linux deliverable)

`/tmp/rel-host-tests.log` (macOS host, candidate tree) recorded green: `chaos_cancellation_storm`
6/6, `chaos_fd_rst_attack` 11/11, `runtime_regressions` 14/14. These do not substitute for the
Linux legs in section 1 (they ran on kqueue, not io_uring/epoll).

## 3. Performance: baseline vs candidate (this session, interleaved)

PENDING — measured after the test legs finish so the box is quiet.

Method: `bench/scripts/bench_http.sh` (the repo's own instrument), `BENCH_RUNTIMES=miniss`,
duration 10 s, server and client pinned to disjoint CPU sets (`0` vs `4-5` for the 1-worker
scenario), interleaved A/B/A/B… so thermal/cache drift cancels per round pair.

## 4. Noise adjudication

PENDING.

## 5. Process hygiene

PENDING — final check that no `http_echo` / `wrk` / bench process is left in the VM or host.

## VERDICT

PENDING.
