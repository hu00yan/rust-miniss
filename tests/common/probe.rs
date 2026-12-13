//! Shared deterministic chaos primitives for the cross-shard delivery and
//! shard-freeze probes (`spawn_delivery_probe.rs`, `chaos_shard_freeze.rs`) and
//! for the findings #66 quic accept-in-flight probe
//! (`quic_shutdown_props.rs::drop_with_accept_in_flight_publishes_timed_out`).
//!
//! Included via `#[path = "common/probe.rs"] mod probe;` in each binary, so
//! every helper may be dead in some binaries; unused ones carry an explicit
//! `#[allow(dead_code)]` with the consuming binary named (repo style from
//! `common/quic_sim`).

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

/// One poll that busy-spins for `duration` without ever yielding: while it
/// runs, the shard thread is stuck inside a single `poll` and cannot process
/// its inbox, so any invented admission-ack wait would block for the full
/// duration. Deterministic by construction: the spin is wall-clock bounded
/// and the assertion margins (100 ms vs >= 280 ms) are wide.
#[allow(dead_code)] // consumed by the spawn-delivery, shard-freeze, and quic #66 binaries
pub fn busy_spin_poll(
    duration: Duration,
    entered: std::sync::mpsc::SyncSender<()>,
) -> impl Future<Output = ()> {
    futures::future::poll_fn(move |_cx| {
        let start = Instant::now();
        // Idempotent handshake: the signal fires at poll entry; a re-poll (or
        // an already-drained cap-1 channel) must not panic the probe task — a
        // probe panic would be absorbed and fail confusingly later.
        let _ = entered.try_send(());
        while start.elapsed() < duration {
            std::hint::spin_loop();
        }
        Poll::Ready(())
    })
}

/// Event-released sibling of [`busy_spin_poll`]: spins in one poll until
/// `released` flips true (or `cap` elapses as a hang guard — a leaked
/// freeze must fail the test loudly, never deadlock the suite). The quic
/// accept-in-flight probe uses this instead of a wall-clock duration so
/// its freeze outlives the drain bound by construction, not by a 1 s
/// margin that load can eat.
#[allow(dead_code)] // consumed by the quic #66 binary
pub fn busy_spin_until_released(
    entered: std::sync::mpsc::SyncSender<()>,
    released: Arc<AtomicBool>,
    cap: Duration,
) -> impl Future<Output = ()> {
    futures::future::poll_fn(move |_cx| {
        let start = Instant::now();
        let _ = entered.try_send(());
        while !released.load(Ordering::Acquire) && start.elapsed() < cap {
            std::hint::spin_loop();
        }
        Poll::Ready(())
    })
}

/// Termination-ledger oracle shared by the chaos probes: after `join`, every
/// shard must report the fully quiesced `all_zero` snapshot — the same
/// invariant family `tests/common/quiescent.rs` (QuiescenceGuard) enforces on
/// its guarded runs.
///
/// Dedup note: `chaos_shard_freeze` cannot use the `QuiescenceGuard` itself
/// (its `finish_quiescent` owns shutdown+join, while the freeze probe must
/// run shutdown and the bounded-join fix pin mid-freeze, inside the body), so
/// only the snapshot assertion is factored here.
#[allow(dead_code)] // consumed by the shard-freeze binary only
pub fn assert_termination_quiescent(runtime: &Arc<rust_miniss::MultiCoreRuntime>, context: &str) {
    let snapshot = runtime
        .termination_snapshot()
        .expect("termination snapshot");
    assert!(
        snapshot.all_zero(),
        "{context}: non-zero termination snapshot: {snapshot:?}"
    );
}
