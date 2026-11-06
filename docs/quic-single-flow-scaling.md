# QUIC multi-core scaling and single-flow dispatch

Status: analysis + decision record (2026-11-06). Companion to the UDP/QUIC
scaling fix on `work/udp-quic`.

## 1. Current dispatch model

The QUIC server creates one `quinn::Endpoint` per worker core. Each endpoint
owns its own UDP socket bound with `SO_REUSEPORT`:

- `bench/runtime_comparison/quic_perf_server.rs:136` (`for core_id in 0..cores`)
- `bench/runtime_comparison/quic_perf_server.rs:144` (`bind_quic_socket`)
- `bench/runtime_comparison/quic_perf_server.rs:155` (`quinn::Endpoint::new`)
- per-core socket flags: `bench/runtime_comparison/quic_perf_server.rs:115`

Inside the runtime, `MinissQuicRuntime::spawn` pins every quinn driver (endpoint
driver and every connection driver) to the shard that owns the socket:

- `src/quic.rs:73` (`spawn` → `spawn_local` when already on a worker)
- `src/quic.rs:256` (`MinissUdpSocket::ensure_owner`)
- `src/quic.rs:450` (`MinissUdpPoller::ensure_owner`)

A socket stays owned by one shard for its whole life (`owner_core` CAS in
`src/quic.rs:256`), so one endpoint never migrates. This is the intended
thread-per-core shape (AGENTS.md MUST #1/#3/#7): kernel `SO_REUSEPORT` performs
the dispatcher role and no cross-core mutable state exists on the packet path.

## 2. Why a single flow is pinned to one core

`SO_REUSEPORT` hashes the packet's full 5-tuple `(src ip, src port, dst ip,
dst port, proto)`. All datagrams of one QUIC connection share that tuple, so
they always land on the same server socket and therefore the same shard.
Multiple concurrent connections can be spread (different client ports or
addresses); a single long-lived connection cannot.

This is physics of the current design, not a bug:

- The connection's crypto and stream-sequencing state is a single-threaded state
  machine. Running it on two shards needs explicit handoff; there is no safe way
  to "just use more cores".
- The client was the real confound for *aggregate* throughput: it used one
  endpoint / one source port for all connections
  (`bench/runtime_comparison/quic_perf_client.rs`, previous single
  `quinn::Endpoint`), so every connection hashed to one server shard and the
  per-core sweep measured one core. The fix is
  `--client-sockets` (default `min(connections, 64)`), one endpoint per source
  port, workers assigned round-robin.

## 3. Options for spreading a single flow

### A. `SO_ATTACH_REUSEPORT_EBPF` keyed on QUIC DCID (kernel-side)

Attach an eBPF reuseport program that parses the QUIC long-header DCID of the
first packet and hashes it. Feasible because Initial/0-RTT long headers carry a
plaintext DCID. Contract notes:

- Runs in the kernel, so no Rust shared state and no cross-core channel. It is a
  kernel dispatcher, exactly the role `SO_REUSEPORT` already plays.
- The kernel only runs the program when the socket reuseport group is first
  selected; it never rebalances an established flow. A flow still sticks to one
  core after the first packet — only the *choice* of core is improved (e.g. to
  keep a connection's packets off a core already saturated with other flows).
- Requires loading eBPF (CAP_BPF/CAP_SYS_ADMIN or `unprivileged_bpf_disabled=0`),
  a non-trivial new dependency and a privileged setup step. It does **not**
  make one flow span cores.

Verdict: does not meet the "single flow spread across cores" goal; only a
fairness knob for initial placement. Not implemented.

### B. In-process post-handshake connection handoff (bounded, explicit)

Accept on core A, complete the handshake, then transfer the connection to core
B. Two sub-designs:

1. **Datagram forwarding**: a dispatcher socket parses DCID and forwards each
   datagram to the owning shard's socket through a bounded per-shard channel.
   This puts a per-packet cross-core hop on the hot path. AGENTS.md MUST NOT #5
   forbids unbounded data-plane channels; a bounded channel is allowed but the
   hop costs a copy and a wakeup per datagram, and doubles the packet path.
2. **Ownership transfer**: hand the TLS/QUIC connection state to another
   shard's runtime. `quinn` does not support migrating a live connection to a
   different endpoint/runtime; a handoff would have to be built above quinn
   and would move mutable crypto state across cores exactly once per
   post-handshake connection (bounded, not per-packet).

Contract analysis: (2) is compatible with AGENTS.md if the transfer is a
bounded one-shot message and the connection is then *owned* by exactly one
shard (no shared mutable state afterwards). But it depends on quinn internals
that are not exposed for runtime migration, so it would require a fork or an
upstream change.

Verdict: documented, **not implemented**. It is a large, risky change and
cannot be validated on this macOS host.

### C. Client-side source-port spread (implemented)

For aggregate throughput benchmarks, giving each client worker its own source
port lets `SO_REUSEPORT` spread concurrent connections across server shards.
This is the change in `bench/runtime_comparison/quic_perf_client.rs`.

## 4. Remaining runtime-path observation (not changed here)

`MinissUdpSocket::poll_recv` (`src/quic.rs:307`) performs the actual receive
with quinn's synchronous non-blocking `UdpSocketState::recv`, and arms a
one-shot io_uring `Op::PollAdd` for readiness only when the socket would block
(`src/quic.rs:348`). `poll_writable` does the same for writes
(`src/quic.rs:570`). So QUIC does **not** use `Op::UdpRecv`/`Op::UdpSend`; the
allocation reduction in `src/io/uring.rs` applies to the UDP server, not to
QUIC.

Therefore the per-packet QUIC cost on the io_uring backend is: one synchronous
`recvmsg`/`sendmsg` plus, per readiness transition, a full
`PollAdd` submission (descriptor lease + slab insert + ledger + SQE) and a
waker registration. Replacing that with a true async `recvmsg` submission (or a
multishot receive) is the next step, but:

- A multishot `PollAdd` (`Op::PollAdd { multishot: true }`) is already plumbed
  in `src/io/uring.rs`, but the current consumer clears its token after the
  first completion (`src/quic.rs:317`–`src/quic.rs:328`), so a long-lived
  multishot arm would strand later CQEs. Using it requires a token-lifetime
  redesign, not a one-line switch.
- A true async receive can be built on `IORING_OP_RECVMSG` single-shot with a
  borrowed-buffer op, or on the kernel's multishot recvmsg
  (`io_uring` 0.7 `opcode::RecvMsgMulti`, which *does* preserve the peer address
  by prepending a `types::RecvMsgOut` header) together with a provided buffer
  ring. Both are real, but they are a larger change: the multishot route needs
  the buffer ring and `RecvMsgOut` decoding, and it overlaps the io_uring
  fixed-buffer/multishot-receive work already in flight on a sibling branch, so
  it should be sequenced with that rather than duplicated here.

Confidence: the client funnel was the dominant measurement artifact; the
runtime-path cost above is the leading hypothesis for the remaining
single-core gap and needs Linux measurement (see §5) before changing it.

## 5. How to measure (Linux)

Aggregate, per-core scaling (multi-machine harness, cores `[1,2,4,8]`):

```sh
# from the checkout root on the machine that drives the campaign
python3 bench/scripts/run_dual_machine_matrix.py udp
python3 bench/scripts/run_dual_machine_matrix.py quic
```

Single-host smoke (server + client on one box; CPU contention makes absolute
numbers meaningless, only the shape matters):

```sh
for c in 1 2 4 8; do
  target/release/quic_perf_server --runtime miniss --ip 0.0.0.0 --port 9528 \
    --cores "$c" --buf-size 512 &
  srv=$!
  sleep 1
  target/release/quic_perf_client --ip 127.0.0.1 --port 9528 --mode churn \
    --connections 32 --duration 10 --warmup 2 --client-sockets 32 --json
  kill "$srv"
done
```

`--client-sockets` must be at least the number of server cores to exercise
`SO_REUSEPORT` spreading.
