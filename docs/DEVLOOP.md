# The edit → feedback loop

How to get a verdict on a change to this repo fastest, and what we measured.

Everything below was measured on the development box (`aarch64-apple-darwin`,
`rustc 1.98.1`, macOS/kqueue backend) with a **warm `target/`**. Cold numbers
are called out where they matter. Timings on this host drift with whatever else
is running — treat them as one significant figure, the same way `just
bench-smoke` is treated (`docs/DECISION_LOG.md` 2026-10-17).

## Recommended loop

```bash
just fast                                   # fmt + audits + cargo test --lib + property models
cargo test --lib                            # 0.4 s with no edits, 4.6 s after editing src/
cargo test --lib -- <filter>                # one test, not 225
cargo test --test runtime_safety_models     # the 64-case property models on their own
cargo run --example hello_world             # 4.8 s after editing src/ (bounded, exits on its own)
```

Rules of thumb that follow from the measurements:

- **Edit in `src/` ⇒ `cargo test --lib` first** (4.6 s), not `just check`
  (minutes: it also compiles the backend matrix and the whole test/bench graph).
- **Edit a test ⇒ the filter is the whole win**: `cargo test --lib -- my_test`.
  Nothing else in this repo's loop gets you under a second except not rebuilding.
- **Long legs stay out of the inner loop**: `just check` (Tier 2), `just nightly`
  (Tier 3), `just chaos`, `just model-check`. They are per-submit / periodic by
  contract, not per-edit.
- **Bound everything you start.** No server, `wrk`, or worker survives a test:
  use `shutdown_with_timeout` + `join_with_timeout`, or the process guards in
  `tests/common/`. A dev loop that leaves a listener behind corrupts the next
  measurement.

### Fallback watch tools

`bacon` and `cargo-watch` are **not** wired into `justfile` and not installed on
this box: both are third-party binaries, and a recipe whose prerequisite is
missing only fails later, in someone else's session. If you want one, install it
yourself and use:

```bash
cargo watch -x 'test --lib' -x 'test --test runtime_safety_models'
bacon test --lib          # bacon config lives outside the repo; do not add one
```

Neither tool can reduce the 4.6 s `cargo test --lib` rebuild — they only save you
the keystroke. That is the honest ceiling of the cargo loop today.

## Relax (live Rust JIT): evaluated 2026-11-12, not adopted

[Makepad Relax](https://makepad.github.io/relax/zh/) runs a Cargo package
straight from source with no `rustc`, LLVM or linker in the loop: it checks the
crate, JITs each function on first call, and patches changed functions into the
**running** process. It is the one tool in this space that attacks rebuild time
itself rather than the keystrokes around it.

**Install (the docs' real path — see `libs/relax/CONTRIBUTING.md` /
"Try it"):**

```bash
git clone https://github.com/makepad/relax
cargo build --release --manifest-path relax/Cargo.toml -p relax-runner --bin relax
# binary: relax/target/release/relax ; measured 3 m 30 s on this box
```

There is no crates.io install and no binary release. `-p relax-compiler` (which
the docs' *Building* table shows) builds the workspace **library**, not the
`relax` runner — the runner is `-p relax-runner --bin relax`.

**What actually runs under the JIT** (evaluated on a copy of this tree in
`/tmp`, because two blockers below stop it on the real tree; numbers are from
that copy, warm cache):

| Target | Result |
|---|---|
| `relax test rust-miniss --lib --cfg debug_assertions` | **225/225 pass** (7.6 s in-test, 14.9 s wall) |
| `relax run --example hello_world` | **runs**: runtime + shard task + `spawn_local` + `Rc<RefCell>` |
| `--test timer_residual_probe` | 4/4 (cross-thread timer drop reclaims, findings #50 pin) |
| `--test integration_http` | 11/11 (real loopback sockets through mio/kqueue) |
| `--test net_udp` | 10/10 |
| `--test tonic_grpc` | 7/7 (hyper/tonic through the shard-local runtime) |
| `--test runtime_safety_models` | 6/6 |
| `relax test <file.rs>` (single-file form) | **no** — cannot resolve the crate under test |
| `tests/` legs using `loom`/`shuttle`/`stateright` | not attempted (Tier 3, own gates) |

So the JIT is not defeated by `unsafe`, threads, `mio`, TCP/UDP, hyper or tonic.
`cfg(io_backend)` needs no `--cfg` on macOS (the `all(unix, not(linux))` arm
holds); on Linux the io_uring arms would need `--cfg io_backend="io_uring"`,
since `build.rs` does not run.

**Why it is not adopted.** Two upstream defects stop it on this tree, both out of
this repo's scope to fix:

1. `axum 0.7.9` (transitive: `tonic 0.12` → `axum`) does not parse:
   `routing/mod.rs:356:9: expected ';' or '}' after expression (found Ident
   'Router')`. Minimal repro (rustc accepts, Relax rejects): a `$($stmt:stmt)*`
   matcher fed a semicolon-less trailing expression, followed by more tokens.
   Pinning `axum` to 0.7.5 gets past it — but that is a `Cargo.toml`/lock change
   this evaluation was not allowed to make, and any `cargo update` undoes it.
2. `src/signal.rs:77` — `signal as i32` where `signal: nix::sys::signal::Signal`
   (an enum generated by nix's `libc_enum!`) is rejected with
   `E0606: casting Signal as i32 is invalid`. Plain source-level
   `#[repr(i32)]` enum casts work, so the gap is in macro-expanded enum
   metadata.

Plus one silent-wrong-answer risk: `relax test` does not define
`debug_assertions`, so the four `#[cfg(all(test, debug_assertions))]` ledger
tests in `src/io/mod.rs` **do not run** unless you add `--cfg debug_assertions`
(225 vs 221 tests). A test loop that silently drops tests is worse than a slow one.

**Measured loop (warm, same box):**

| Loop | cargo | Relax |
|---|---|---|
| edit `src/` → 225 lib tests green | **4.6 s** (`cargo test --lib`) | 14.9 s (`relax test --lib`) |
| edit → one example's output | **4.8 s** (`cargo run --example hello_world`) | 2.7–3.9 s (`relax run --example hello_world`) |
| edit → test verdict, live session | n/a (process restart) | 5.1 s to verdict; **patch itself 6.3 ms** |
| cold first run of this crate graph | not measured here (a warm `target/` was reused) | 47.6 s from an empty Relax cache |
| disk | `target/` (already there) | **+7.4 GB** `target/makepad-run` for this graph |

The 6.3 ms patch is the real technology and it works — but the surrounding
re-check/lazy-compile makes the *verdict* land in ~5 s, i.e. parity with cargo,
for 7.4 GB of cache and a 3.5-minute toolchain build. Relax wins when one warm
process must keep running (a server holding state, a UI), not for a 0.12 s unit
test binary that cargo can relink in 4.6 s.

**Friction recorded while evaluating** (all reproducible):

- `relax check`/`run`/`test` with no `Cargo.lock` fails with
  `registry package 'syn': 2.0.119 (chosen for 2.0.1) does not satisfy '3' -- add
  a Cargo.lock that picks one version`: the versions in the message are not the
  ones a user can act on.
- Errors from **unreached** crates are printed on every run while the program
  runs and passes (e.g. two `E0432` in `icu_collections 2.0.0`, a dev-dep
  transitive). Invariant checking is backgrounded by default; `--check-first`,
  which the docs list as the way to make it wait, is rejected by the resolver:
  `flag '--check-first' is not supported by makepad run's resolver`.
- `relax test --live` re-runs on changes to its **own** generated files
  (`target/makepad-run/build/*/out/private.rs`): one edit produced three
  verdicts (groups 0/1/2, the first `selected=all why="non-body edit"`).
- `relax test <file.rs>` (single-file mode) cannot see the package under test:
  `E0432: unresolved import rust_miniss::timer::SleepFuture`. Integration tests
  are only reachable as `relax test <package> --test <name>`.
- `--allow-c` is mandatory here (`ring`/`aws-lc-rs` build C); the first failure
  without it names a *dev-dependency* (`generator`, via `loom`) rather than a
  crate the run actually needs.
- The docs' *Building* table shows `cargo build --release -p relax-compiler`,
  which neither builds the runner nor exists on crates.io.

**What would unblock adoption** (any one of these changes the verdict):

1. Upstream parses `axum 0.7.9` (the `stmt`-fragment shape above) — removes the
   hard stop.
2. Upstream accepts the `nix` `Signal` cast — removes the second stop.
3. Upstream defines `debug_assertions` for `relax test` (or the docs say plainly
   that `--cfg debug_assertions` is required) — makes the verdict trustworthy.

Re-run this evaluation with the command block above plus:

```bash
relax test rust-miniss --lib --allow-c --cfg debug_assertions   # 225 tests
relax test rust-miniss --test integration_http --allow-c        # sockets under the JIT
```

Do not add a `just` recipe for Relax until (1) and (2) are fixed upstream: a
recipe that fails on `main` for every developer is worse than the documented
command. The decision and its revisit conditions are in
`docs/DECISION_LOG.md` (2026-11-12, Relax entry).

## 2026-12-13: io_uring exploration branch timing (measured, host macOS)

Commands run on this host, same checkout, wall time:

| Command | Result |
|---|---|
| `cargo check --lib` cold (mbx cache miss) | 30.20s — `mbx[cache]: 74 hits, 391 misses, 41 not looked up, 15 bypassed; 53.3 MiB stored` |
| `cargo check --lib` immediate no-op repeat | 0.38s |
| `cargo check --lib` after batch edits (5 files) | 2.69s (incremental, only the crate recompiled) |
| `cargo test --test test_io` first build after edits | 33.62s build + 0.18s run; full re-run 0.87s warm |
| `just fast` | passes; wall 1m47s but only ~11s user CPU — most of it is mbx/progress wait, the tests themselves take 0.4s |

Findings:

1. `target/` is a symlink into the mbx cache dir
   (`~/Library/Caches/mbx/targets/v1/<hash>`). "Slow compile" on this machine
   is overwhelmingly cache-miss/cold-start, not code size: the same edit that
   took 30s cold took 2.69s warm. No compiler swap is warranted; `sccache`,
   `mold`, `lld`, `zig` are not installed and Relax was already rejected
   above (2026-11-12 verdict stands).
2. The host (rustc 1.98) and the OrbStack VM (rustc 1.96) share the source
   tree. Building the same `target/` with both toolchains thrashes
   fingerprints. Rule: VM builds always use a separate target dir.
3. Working loop that avoids edit-one-line-compile-one-time: batch all edits,
   then ONE `cargo check --lib` (exhaustive-match errors enumerate every
   remaining site across both backends), fix everything, then filtered
   tests only.

```bash
# host (macOS, mio/kqueue leg + Tier-1 gate)
cargo check --lib
cargo test --test test_io                 # async file + regression legs
just fast

# VM (Linux, native; io_uring auto-selected on kernel 7.2, epoll via env)
orbctl run -m ubuntu bash -lc '
  cd /Users/huyan00/mycode/rust-miniss
  export CARGO_TARGET_DIR=/tmp/miniss-vm-target
  cargo test --test test_io -- test_async_file_fallocate_allocate_and_punch_hole test_async_file_sync_file_range_completes
  MINISS_IO_BACKEND=epoll cargo test --test test_io -- test_async_file_fallocate_allocate_and_punch_hole test_async_file_sync_file_range_completes'
```

No Cargo profile or `.cargo/config.toml` change is committed: the gains above
are from cache state and build discipline, not config, and host-specific
config would break other machines. Revisit only with same-command
before/after timings on unchanged code.

## 2026-12-13 (second batch, measured)

The positioned vectored-write batch reused the same loop. The host numbers
were a warm-cache rebuild rather than a new compiler result: `cargo check --lib` 1.076s wall after `cargo fmt`, and the filtered `test_io` pair 0.423s wall. The VM legs rebuilt the crate in the separate target and then passed the same two pins on io_uring and epoll. The useful change is not a faster toolchain. It is the failure location: the deterministic byte-image model failed at step 0 by name, so the fix changed model expectations for the empty shard list instead of perturbing the implementation until green appeared.

## 2026-12-13 (statx batch, measured)

The `STATX` batch found the one compile error the host cannot see: `io-uring 0.7`'s `Statx` builder requires `Fd`, so the fixed-file arm fell back to the leased raw fd. Host `cargo check --lib` was 1.70s after the edit; the VM rebuild in the separate target was the real verdict (6.89s io_uring leg, 6.28s epoll leg, both green). Lesson unchanged: batch the edits, run one host check for the exhaustive-match surface, then let the VM legs judge the Linux-only code.

## 2026-12-13 (ftruncate/fadvise batch, measured)

Host `cargo check --lib` was 1.37-2.43s after the edits; the VM rebuilds (5.8-6.1s) were the verdict and caught three things the host cannot: io-uring 0.7's `Fadvise` takes `advice` as a constructor argument (not a builder method), `posix_fadvise` returns a positive errno, and my model's zero-length positioned write wrongly extended the image past EOF. All three fixed from the VM evidence, absent any host signal. Batch edits, then let the Linux legs judge.

## 2026-12-13 (madvise batch, measured)

The fd-less op needed three mio spots the host compiler also flags only when exercised: the `AsRawFd` impl (now `Nop | Madvise` panic, matching the existing no-fd arm), the submit-time lease gate (`Nop | Close | Madvise` skip `DescriptorLease::acquire`), and the two `as_raw_fd()` call sites in `cancel`/drain (both now match fd-less ops to `None` and skip `SourceFd` deregistration). Host exercises the `Unsupported` branch and the panic paths; the VM legs (5.96s/5.35s rebuilds) were the verdict and caught one test bug the host cannot: `madvise` requires a page-aligned address, and `Buffer::with_capacity` does not guarantee that — the pin now uses `new_aligned_uninitialized(4096, 4096)` and asserts the alignment before submitting.

## 2026-12-13 (unlinkat/mkdirat batch, measured)

Path bytes are the new kernel-visible storage class: owned `CString` in the shard-local pending op (io_uring) or inside the thread-pool closure (epoll), never a borrowed `&Path` across the await. The host `cargo check --lib` was 2.86s green; the VM io_uring leg (9.05s) caught the one thing the host cannot see — `PendingOp::UnlinkAt/MkdirAt::path` is keep-alive-only, and `#![deny(warnings)]` makes that a hard compile error, hence the scoped `#[allow(dead_code)]` with the lifetime comment. Epoll leg green at 5.27s on the first VM run. Rule stands: batch the edits, one host check for the exhaustive-match surface, VM legs judge the Linux-only code.

## 2026-12-13 (renameat/linkat/symlinkat batch, measured)

Two-path ops reuse the owned-path shape from the unlink/mkdir batch; the only new facts were io-uring builder details the host cannot see: `SymlinkAt::new` is fd-first (unlike `symlinkat(2)`), and the mio submit lease gate is a *fourth* `matches!` site for fd-less ops (the earlier batch extended three; the compiler's exhaustiveness on `AsRawFd` caught the panic arm, but only running the host Unsupported branch caught the gate). VM rebuilds 6.51s/5.66s both green after the two fixes; host check 2.39s.

## 2026-12-13 (openat batch, measured)

Async open reuses the owned-path shape; the completion carrying `OwnedFd` needs no backend registry (the descriptor is born in the completion value). Host/macOS toolchain (1.96) compiled `buf.as_slice()` where the VM does not (`str_as_str` unstable) — rewritten with `as_ref`; two mio/uring fd-less arms were missed by the earlier regex (their `=> None,` endings differ), caught by VM compile errors, not by host check (io_uring code is cfg'd out on macOS). VM rebuild 40.05s was a cold target dir; the pins themselves run in 0.01s.


## 2026-12-13 (shutdown batch, measured)

The uring submit match binds by value, so `target(*fd).shutdown(*how)` is `E0614`; the fix is `target(fd).shutdown(how)` (earlier batches wrote the same arm as a reference match). `SHUT_RD` is a platform split the host could mask: macOS discards buffered bytes on `shutdown(SHUT_RD)` while Linux keeps them readable until drained, so the portable pin asserts EOF-within-bound and gates the buffered assertion to Linux. QUIC parallel-run failures during this batch were isolated by baseline comparison plus serial/isolation runs and registered in `runtime-safety-findings.md` as a pre-existing parallel-sensitive finding rather than chased with reruns.


## 2026-12-13 (socket/bind/listen batch, measured)

The first multi-stage op in this codebase: three kernel stages on one slab slot. The drain intercept follows the `handle_send_zc_cqe` shape in both drain paths; non-terminal CQEs push the next SQE under the same packed identity and the terminal CQE delivers once. The VM caught the one arm the host cannot see: `decode_completion` also needs the variant (exhaustive match), even though the staged handler consumes every CQE first — the arm closes the half-built descriptor on failure so the unreachable path is still leak-free. Mio needed its usual four fd-less stations rechecked (submit lease gate, cancel op_fd, drain op_fd, `AsRawFd` panic arm); the drain station's list had only ever carried `Nop | Madvise`, so this batch extended it to the full fd-less family.

## 2026-12-13 (SPLICE batch, measured)

Host incremental `cargo check --lib` ~1.5s; VM io_uring leg compile+pin ~6s, epoll leg ~8s. Lessons: (1) dual-lease ledger has three counting points — acquire, release, and the live-table scan in `assert_ledger_balanced`/`resource_balance`; missing the scan sites produced a real drain-tail imbalance (`acquired=2 released=0 in_flight=1`) caught by the VM, not noise. (2) Probe the syscall semantics before blaming the implementation: a C probe showed file->file splice is `EINVAL` on this kernel and pipe ends demand NULL offsets, which reshaped both the pin (file->pipe) and the API (`i64` offsets, `-1` = stream). (3) The mio extra table must be capacity-ensured for every slot at submit, or `recycle_slot`'s unconditional index panics on ordinary ops (54 host reds traced to this).
## 2026-12-13 (TEE batch, measured)

TEE took the SPLICE path verbatim (second lease pre-acquired, extra table install, mio `tee_pipes` thread-pool job). Two VM-caught pin bugs, both in the test rather than the implementation: `File::from_raw_fd` needed the `FromRawFd` trait in scope on the Linux branch, and the source pipe's owning `AsyncFile` must not drop before the non-consumption re-read (the wrapper owns the raw number the pin then reads). Lesson: when a pin wraps a raw fd in an owning type, every later raw use must be ordered against that owner's drop.
## 2026-12-13 (WAITID batch, measured)

WAITID's `id` field is the pidfd number, not a fixed-file slot: naming the lease dup'ed number (target Normal value) was the fix after the first VM run returned status=0 from waiting the wrong object. Two VM-only compile catches: `siginfo_t::si_status/si_pid` are unsafe accessors in libc (mio side needed explicit unsafe blocks), and `deny(warnings)` rejected the unused `mut` on the boxed storage. The epoll pin polls the pidfd readable before waiting because `AsyncFile::from_std` sets O_NONBLOCK and waitid honours it with EAGAIN.
## 2026-12-13 (FUTEX batch, measured)

A U32 futex rejects a 64-bit bitset mask with EINVAL (io_uring) while the same wait via the epoll v1 bridge returns EAGAIN on value mismatch — pin therefore asserts error, not kind. Bare-builder probe on the VM measured res=0 with mask `0xffff_ffff`, ruling out SQE shape and ring flags (single-issuer/coop/defer all pass). Helper-thread wake in the pin must not capture the raw pointer (`Send` bound) — re-derive the address from the `&'static` cell instead.
## 2026-12-13 (FUTEX_WAITV batch, measured)

libc's `futex_waitv.__reserved` is a `Padding<u32>` newtype (VM-only compile catch); zeroed init + field assignment avoids naming the wrapper, same for the earlier `siginfo_t` accessors. A pending-op storage field that is only kernel-read trips `deny(warnings)` dead-code — bind it in the decode arm. Inserting a new type before `pub enum Op` must not split the enum's doc/derive block (the anchor match hit it once).
## 2026-12-13 (xattr batch, measured)

Three VM-only catches: pending-op fields that only the kernel reads trip `deny(warnings)` dead-code (bind-and-touch in the decode arm, same fix as WAITV storage); `Vec::truncate` cannot grow, so a size probe needs `resize`; ENODATA(61) maps to `ErrorKind::Uncategorized`, so pins must assert `raw_os_error`, not kind. C probes confirmed tmpfs user-xattr support and that NULL or dangling probe pointers both return the required size (the epoll leg's 0 was the truncate bug, not the pointer).
## 2026-12-13 (openat2 batch, measured)

Wrong syscall number (436 vs the aarch64-correct 437) makes every openat2 call fail `EINVAL` — indistinguishable from a resolver rejection, so probe plain-open first before pinning guard semantics. `libc::open_how` is non-exhaustive: struct-literal init is `E0639`; zeroed-plus-field-assign is the transcode (same shape as the futex_waitv reserved padding).
## 2026-12-13 (pipe batch, measured)

`AsyncFile` is positioned-I/O only: `write_at` on a pipe end is `ESPIPE` on the epoll bridge (thread-pool `pwrite` honors the offset) while io_uring ignores it — a backend-divergent pin shape that only the VM epoll leg caught. The pipe pin therefore verifies connectivity by splicing through the pair (file->pipe, pipe->file) and reading the landing file with `std::fs::read`, never by positioned pipe I/O. Also: a write-only sink read back through the same handle is `EBADF` on both legs.
## 2026-12-13 (listxattr batch, measured)

ListXattr joins RemoveXattr as the second `Unsupported`-refusal shape: when the ring has no opcode (probed: no `ListXattr` in io-uring 0.7.15 opcode/sys tables), submit-side refusal is the honest terminal, and the pin branches its expectation per backend instead of asserting one behavior. The fs API still ships because the epoll leg is fully functional and the unified surface documents the refusal.
## 2026-12-13 (path xattr batch, measured)

Path-form xattrs needed their own VM probe instead of inheriting fd-form conclusions: the measured novelties are (a) missing-path `ENOENT(2)` vs missing-attribute `ENODATA(61)` staying distinguishable through the unified error surface, (b) symlink following — set through a link lands on the target while `lgetxattr` on the link itself reports ENODATA — and (c) probe/small-buffer numerics identical to the fd form (`n=3`, `ERANGE=34`). The pin cross-checks path-set against fd-get on the target so the two forms cannot silently drift apart. Terminal kinds are shared with the fd forms (`SetXattr`/`GetXattr`), so no new completion vocabulary was introduced.

## 2026-12-13 (kernel timeout batch, measured)

Plain `TIMEOUT` shipped as `fs::kernel_timeout`; `LINK_TIMEOUT` /
`TIMEOUT_REMOVE` evaluated and deliberately not added (see
`docs/DECISION_LOG.md` kernel-timeout row). VM C probes measured:
plain 50ms `-ETIME` at t=53ms; multishot 30ms → 8 CQEs / 200ms;
`TIMEOUT_REMOVE` remover 0 / removed `-ECANCELED`; linked
read+link-timeout first-wins both directions. Pin
`test_async_file_kernel_timeout_fires_and_linked_read_cancels` green on
both VM legs. Host `test_io` 86/86, `just fast` 0, architecture audit 0.

## 2026-12-13 (EPOLL_CTL evaluation + coverage audit, measured)

`EPOLL_CTL` evaluated and deliberately not added as a public op:
`Op::PollAdd` + `arm_readiness` already provide the readiness promise
on both backends; an epfd-owning surface would invent an ownership
model with no caller (see the `DECISION_LOG` EPOLL_CTL row).
`SENDMSG_ZC` / `READ_MULTISHOT` audited as already covered
(`Op::SendZc` probe-gated; `Op::RecvMultishot` flag-on-RECV with the
provided-buffer ring) — the backlog bullets were stale and are
corrected. No new code this batch.

## 2026-12-13 (formal models batch + VM bench baseline, measured)

Formalization landed in two test-only batches (Tier discipline kept):

- **Tier-1 deterministic simulation** (`tests/runtime_safety_models.rs`,
  commit 48697d2): production `TimerWheel` vs a virtual-time oracle over
  100ms-tick midpoints. Observables pinned: fired-waker event counts
  (marks are reusable identities — multiset, not set), cancel results,
  `pending_count`. Internal tick/slot/round layout deliberately
  unpinned. Named replays: stale-generation cancel never kills the
  replacement (1-slot wheel), tick-0 deadline. Mutation proof:
  ceil→floor in `instant_to_tick_ceil` turned the wheel tests red
  (exit 101); revert restored green. Three model bugs (anchor ordering,
  eligible-tick offset, mark-reuse counting) were found by single-run
  probes and fixed in the model — the wheel was never wrong.
- **Tier-3 exhaustive model** (`tests/stateright_models.rs`, commit
  9b02d1f): `Timeout<F>` poll precedence over all environment outcomes.
  Designed: inner-first poll (tie → completion, matching `src/timer/
  timeout.rs` and tokio), timeout drops the inner. Mutations caught by
  name: sleep-first → `T1-inner-wins-tie`; forgotten inner →
  `T2-timeout-releases-inner`. Full target 11/11.

Performance (VM same-host, instrument honesty):

- Baseline generated IN the VM at 9b02d1f (`bench_http.sh`, 1 core,
  32 conn, 5s, unbound affinity): **306,980 req/s**, p50 75µs,
  p99 204µs, 0 socket/http errors (measured).
- Immediate same-commit rerun: **262,105 req/s**, p50 83µs,
  **p99 16.0ms** — `compare_http_baseline.pl` verdict `passed:false`
  (throughput ratio 0.854, p99 ratio 78.4×) (measured).
- Disposition per contract: NO rerun-until-green. The two runs bracket
  VM jitter; p99 in this environment is not a stable regression signal
  at the ±10% gate threshold (consistent with the ±40%-class instrument
  note). The verdict chain itself works mechanically (it caught and
  reported the drift with exit 1). What this does NOT establish: any
  cross-runtime or cross-host performance claim. Same-host metal A/B
  remains the only path to a ±5% claim.
- No bench servers left running (verified `pgrep http_echo` clean);
  `.scratch/` artifacts are gitignored task-owned temp output.

## 2026-12-14: compiler-swap candidates (Forge) — evaluation notes

[Forge](https://github.com/0xtlt/forge) is not a new frontend: it is a
`rustc` codegen backend (`-Zcodegen-backend`) plus a `RUSTC_WRAPPER` CLI, so
parsing, type checking and borrow checking are still rustc's, and it still
links through the normal linker. It replaces LLVM codegen with a Rust
backend, keeps per-crate LLVM fallback, and adds a content-addressed shared
store (`~/.forge/store`) shared across checkouts/worktrees. “Type `forge`
wherever you'd type `cargo`.”

```bash
forge test --lib                          # same tests, Forge codegen
forge test --test test_io -- test_async_file_install_fd_refuses_without_registered_table
forge run --example hello_world
```

Two rules for this repo:

1. **Do not commit a `.cargo/config.toml` or a `just` recipe for it.** A
   toolchain that is absent on another machine must not make `just fast`
   fail later, and the existing `target/` is already an mbx cache symlink on
   this box (the 30 s cold vs 2.69 s warm measurement above). Keep the swap
   personal, like Relax.
2. **Gates and any performance evidence stay on stock rustc.** A different
   codegen backend changes the object code, so a runtime benchmark measured
   through Forge cannot be compared with the existing baseline, and
   `just gate`/`bench-smoke` must keep one compiler. Use Forge for the edit
   loop only; re-run the affected checks on stock rustc before handoff.

Expected shape of the win: Forge removes LLVM codegen and deduplicates
compiled crates, so the gain is largest on clean/second-worktree builds and
release codegen, and smallest on the incremental test loop where rustc's
frontend dominates. Measure before claiming: same command, same checkout,
warm cache, `forge` vs `cargo`, and record both wall and CPU. If the numbers
are within noise of the `cargo` 4.6 s edit loop, keep cargo — the 2026-12-13
finding stands that this machine's “slow compile” is mostly cache state.

## 2026-12-25: Forge installed and configured (measured, this host)

[Forge](https://github.com/0xtlt/forge) v0.2.3 (prebuilt `aarch64-apple-darwin`
backend for rustc 1.99.1/1.100.1/nightly-2026-11-13) is installed in `~/.forge`
and wired into the login shell: `~/.zshrc` puts `~/.forge/bin` on `PATH` and
wraps `forge` so it builds into `~/.forge/targets/<dir>` instead of this repo's
`target/` (that one is an mbx-managed symlink, and Forge compiles with rustc
1.99.1 while plain `cargo` here is 1.98.1 — sharing one target dir makes every
switch recompile the world: measured 41 s for one such switch).

```bash
forge test --lib                 # same tests, Forge codegen + shared store
forge test --test test_io
forge clippy --all-targets -- -D warnings
forge doctor                     # install check; needs the network-free store
```

Measured on this box, same checkout (wall / user CPU):

| Loop | Forge | plain `cargo` (mbx shim) |
|---|---|---|
| edit `src/` → `test --lib` green (warm target) | 2.1-2.3 s / 1.6 s | 0.7-0.9 s / 0.6 s |
| **fresh** target dir → `test --lib --no-run` | **25.4 s** / 26.2 s | 37.8 s / 156 s |
| after `FORGE_TURBO=true` (one-time rebuild 39.7 s) | 2.0-2.3 s | — |

So on this machine Forge is not the faster *incremental* loop (mbx's crate cache
already is), but it is 1.5× faster on a fresh/second target dir and it keeps a
content-addressed store shared across checkouts. Rules unchanged from the
2026-12-14 entry: gates and every performance claim stay on stock rustc
(`just fast` / `just gate` / `bench-smoke`), and no `.cargo/config.toml` or
`just` recipe for Forge is committed — another machine without `~/.forge` must
not fail a recipe. Note that Forge compiles with rustc 1.99.1, which surfaced a
real `deny(warnings)` failure the 1.98.1 host loop could not see
(`unused_mut` at `src/http.rs:968`); that is a feature of the swap, not a
nuisance: the newer stable is stricter.
