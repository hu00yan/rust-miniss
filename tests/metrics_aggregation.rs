//! Control-plane metrics publication and Prometheus export.
//!
//! These tests assert *values*, not presence: the merged runtime-wide series
//! must be the arithmetic fold of the per-shard series, and the per-shard
//! values must be the ones the traffic actually produced. Workers publish
//! their counters into single-writer slots at the event-loop boundary —
//! rate-limited by `MINISS_METRICS_PUBLISH_MIN_MS` (default 10 s) — and
//! scrapes read those slots directly, so every assertion here also exercises
//! that publication path. Published snapshots carry cumulative counters since
//! process start, so a rate-limited scrape may observe data up to one
//! interval old without ever being wrong; tests that need turn-fresh values
//! set the interval to `0`, and the final-publication test proves the exit
//! path ignores the interval entirely.
//!
//! **Publication is a turn-boundary event, not a task event (findings #67).**
//! A task receipt proves the shard-local counter moved; it proves nothing
//! about the slot, because the turn that moved the counter publishes only at
//! its end. So an exact per-shard assertion taken right after the last
//! receipt is a race against that boundary (the `left: 0` failure shape),
//! while a scrape that is allowed to be one round behind is not: a round is
//! cumulative and internally consistent, never wrong. Exact values therefore
//! come from a publication that provably contains the traffic — the exit
//! publication after `join`, or the turn-boundary probe receipts used by
//! `publication_is_visible_without_any_sampler_pass` — and
//! `findings67_mid_turn_receipt_does_not_imply_publication` pins the
//! mechanism in a single deterministic run.

use rust_miniss::metrics::{series_descriptors, Merge, MetricType, MetricsView};
use rust_miniss::MultiCoreRuntime;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// The shared shard-freeze primitive (see `tests/common/probe.rs`), reused here
/// rather than re-implemented: this binary needs one poll that keeps a shard
/// inside its turn, and that is exactly what the primitive provides.
#[path = "common/probe.rs"]
mod probe;

/// A runtime owns worker threads and pins them to shard CPUs.  Serialize this
/// binary's runtime tests so concurrent startup/shutdown cannot contend on the
/// same affinity plan or leave workers behind.  This is a test-serialisation
/// helper, not runtime state: it is a `parking_lot` lock rather than a
/// `std::sync` one only because the architecture audit forbids that spelling
/// outright, in tests as much as in `src`.
static RUNTIME_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn runtime_test_lock() -> parking_lot::MutexGuard<'static, ()> {
    RUNTIME_TEST_LOCK.lock()
}

/// Guard that sets `MINISS_METRICS_PUBLISH_MIN_MS` for one test and removes it
/// again on drop (the default 10 s interval then applies to later tests).
///
/// Every runtime-creating test in this binary holds `RUNTIME_TEST_LOCK` for
/// its whole body, so no sibling creates a worker that would read the variable
/// concurrently; test binaries are separate processes, so the lib tests never
/// see it.
struct PublishMinGuard;

fn set_publish_min_ms(ms: &str) -> PublishMinGuard {
    // SAFETY: tests serialize on RUNTIME_TEST_LOCK; set_var is safe here
    // because no other thread reads this variable concurrently.
    unsafe {
        std::env::set_var("MINISS_METRICS_PUBLISH_MIN_MS", ms);
    }
    PublishMinGuard
}

impl Drop for PublishMinGuard {
    fn drop(&mut self) {
        // SAFETY: as `set_publish_min_ms`.
        unsafe {
            std::env::remove_var("MINISS_METRICS_PUBLISH_MIN_MS");
        }
    }
}

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
}

/// Assert the fold invariant every exported series promises, on a structured
/// view: for each descriptor the unlabelled total equals the fold of the
/// per-shard values of the same view, and the accessor agrees with the fold.
///
/// This holds in *any* publication round — fresh or one round stale — because
/// a view is assembled from one slot read per shard, so it can be asserted on
/// a live scrape as well as on the frozen post-`join` one.
fn assert_merged_total_is_the_shard_fold(view: &MetricsView, phase: &str) {
    for descriptor in series_descriptors() {
        let shard_values: Vec<(usize, u64)> = view
            .runtime
            .cores
            .iter()
            .map(|shard| (shard.core_id, descriptor.read(shard)))
            .collect();
        assert!(
            !shard_values.is_empty(),
            "{phase}: {} must have at least one shard series",
            descriptor.name
        );
        let folded = match descriptor.merge {
            Merge::Sum => shard_values
                .iter()
                .map(|(_, value)| *value)
                .fold(0u64, u64::saturating_add),
            Merge::Max => shard_values
                .iter()
                .map(|(_, value)| *value)
                .max()
                .unwrap_or(0),
        };
        assert_eq!(
            view.value(descriptor.name, None),
            Some(folded),
            "{phase}: {} total does not match the shard fold",
            descriptor.name
        );
        for (core_id, value) in shard_values {
            assert_eq!(
                view.value(descriptor.name, Some(core_id)),
                Some(value),
                "{phase}: {} accessor disagrees with shard {core_id}",
                descriptor.name
            );
        }
    }
}

/// Parse the exposition text into `metric -> {shard label -> value}` plus the
/// unlabelled total under the `None` key.
fn parse_exposition(text: &str) -> BTreeMap<&str, BTreeMap<Option<usize>, u64>> {
    let mut parsed: BTreeMap<&str, BTreeMap<Option<usize>, u64>> = BTreeMap::new();
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let (series, value) = line
            .rsplit_once(' ')
            .unwrap_or_else(|| panic!("unterminated sample line: {line}"));
        let value: u64 = value
            .parse()
            .unwrap_or_else(|_| panic!("non-integer sample value on line: {line}"));
        let (name, shard) = match series.split_once('{') {
            Some((name, labels)) => {
                let shard = labels
                    .strip_suffix('}')
                    .and_then(|labels| labels.strip_prefix("shard=\""))
                    .and_then(|shard| shard.strip_suffix('"'))
                    .and_then(|shard| shard.parse::<usize>().ok())
                    .unwrap_or_else(|| panic!("unsupported label set: {line}"));
                (name, Some(shard))
            }
            None => (series, None),
        };
        assert_eq!(
            parsed.entry(name).or_default().insert(shard, value),
            None,
            "duplicate series {name}"
        );
    }
    parsed
}

#[test]
fn aggregation_is_the_arithmetic_fold_of_every_shard() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    // Exact per-shard values come from the frozen post-`join` slots, so this
    // test's correctness does not depend on the cadence knob; `0` keeps the
    // live scrape above a genuinely turn-boundary publication (see the `#67`
    // note in the module docs for why that scrape is not asserted exact).
    let _publish_min = set_publish_min_ms("0");

    const SHARDS: usize = 2;
    const TASKS: usize = 9;
    // Explicit shard placement keeps the expected per-shard split exact instead
    // of depending on round-robin racing the publication of other traffic.
    const TASKS_ON_SHARD_0: usize = 5;

    let runtime = MultiCoreRuntime::new(Some(SHARDS)).unwrap();
    let (tx, rx) = mpsc::channel();

    for core_id in 0..SHARDS {
        let on_this_shard = if core_id == 0 {
            TASKS_ON_SHARD_0
        } else {
            TASKS - TASKS_ON_SHARD_0
        };
        for _ in 0..on_this_shard {
            let tx = tx.clone();
            runtime
                .start_on(core_id, move || async move {
                    tx.send(()).unwrap();
                })
                .unwrap();
        }
    }
    drop(tx);
    for _ in 0..TASKS {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    // A scrape taken here may predate the turn that carried the receipts:
    // `tx.send` happens mid-turn and the worker publishes at the *end* of that
    // turn (findings #67), so the slots can still hold the previous round.
    // That is sound — a round is complete and cumulative — but it is not
    // exact, so the live scrape only asserts what holds in any round.
    let live = runtime.metrics_refresh(Duration::from_secs(2)).unwrap();
    assert_eq!(live.runtime.cores.len(), SHARDS);
    assert_eq!(live.runtime.cores[0].core_id, 0);
    assert_eq!(live.runtime.cores[1].core_id, 1);
    assert_eq!(live.consecutive_failures, 0, "a slot read cannot fail");
    assert_merged_total_is_the_shard_fold(&live, "live publication");
    // A round can lag the traffic by whole turns, never lead it: the published
    // counters are cumulative, so no round may report more spawns than were
    // asked for.
    let live_spawned = live.value("miniss_tasks_spawned_total", None).unwrap();
    assert!(
        live_spawned <= TASKS as u64,
        "a published round must never lead the traffic: {live_spawned} > {TASKS}"
    );

    // Exact per-shard values need a publication round that provably contains
    // the traffic. The exit publication is that round: every worker publishes
    // unconditionally after its last turn and *before* it exits, so once the
    // workers are joined the slots are frozen at counters that include every
    // task of this test. This is a happens-before, not a wait.
    runtime
        .shutdown_with_timeout(Duration::from_secs(5))
        .unwrap();
    runtime.join().unwrap();

    let view = runtime.metrics_refresh(Duration::from_secs(2)).unwrap();
    assert_eq!(view.consecutive_failures, 0, "frozen slots stay readable");
    assert_merged_total_is_the_shard_fold(&view, "final publication");

    let rendered = view.render_prometheus();
    let parsed = parse_exposition(&rendered);

    // Per-shard values are the ones the traffic produced.
    let spawned = &parsed["miniss_tasks_spawned_total"];
    assert_eq!(spawned[&Some(0)], TASKS_ON_SHARD_0 as u64);
    assert_eq!(spawned[&Some(1)], (TASKS - TASKS_ON_SHARD_0) as u64);
    assert_eq!(spawned[&Some(0)] + spawned[&Some(1)], TASKS as u64);
    // Every task sent its ack, so every task also reached a terminal state.
    assert_eq!(parsed["miniss_tasks_completed_total"][&None], TASKS as u64);
    // Polling a task to completion takes at least one poll per task.
    assert!(parsed["miniss_tasks_polled_total"][&None] >= TASKS as u64);

    // And every exported series merges exactly as its descriptor promises.
    // The fold loop below is generic over `series_descriptors()`; pin the
    // coverage so the 5 QUIC bridge series, the 4 HTTP-server series, the
    // handshake-deadline eviction series and the kernel-timeout series
    // (33 runtime series + 5 QUIC + 5 HTTP/io) cannot silently drop out of
    // it again.
    assert_eq!(
        series_descriptors().len(),
        43,
        "the fold invariant must cover every exported series, QUIC/HTTP/io included"
    );
    for descriptor in series_descriptors() {
        let exported = parsed
            .get(descriptor.name)
            .unwrap_or_else(|| panic!("{} is missing from the exposition", descriptor.name));
        let shard_values: BTreeMap<usize, u64> = exported
            .iter()
            .filter_map(|(shard, value)| shard.map(|id| (id, *value)))
            .collect();
        assert_eq!(
            shard_values.keys().copied().collect::<Vec<_>>(),
            vec![0, 1],
            "{} must carry one series per shard",
            descriptor.name
        );
        let folded = match descriptor.merge {
            Merge::Sum => shard_values.values().copied().sum(),
            Merge::Max => shard_values.values().copied().max().unwrap(),
        };
        assert_eq!(
            exported[&None], folded,
            "{} total does not match the shard fold",
            descriptor.name
        );
        // Cross-check against the structured view, not only the text.
        for (core_id, value) in &shard_values {
            assert_eq!(view.value(descriptor.name, Some(*core_id)), Some(*value));
        }
        assert_eq!(view.value(descriptor.name, None), Some(folded));
    }

    // Nothing was lost between the live round and the final one: the live
    // scrape was a prefix of the final counters, not a different quantity.
    assert!(
        view.runtime.cores[0].tasks_spawned >= live.runtime.cores[0].tasks_spawned,
        "the live round must be a prefix of the final counters"
    );
    assert!(
        view.value("miniss_tasks_spawned_total", None).unwrap() >= live_spawned,
        "the live round must be a prefix of the final counters"
    );
}

/// Finding #67 mechanism pin: a task receipt proves the shard-local counter
/// moved, not that the slot carries it.
///
/// Publication is a turn-boundary event: the worker drains the start recipe,
/// counts the spawn, polls the task — all inside one turn — and copies the
/// counters into its slot only when that turn ends. This probe keeps a shard
/// inside exactly one such turn (the task announces itself and then holds the
/// poll until the test releases a gate) and reads the slot while the turn is
/// still in flight. The slot must still hold the previous round (all-zero on a
/// fresh shard) even though the shard has already counted this task's spawn.
/// That is the `left: 0` shape the fold test used to fail with under load —
/// the counter was never lost, the read simply preceded the boundary.
///
/// The second half is the discrimination against "increments are lost":
/// after the workers exit, the exit publication carries the same increment
/// exactly. So a stale read and a lost increment are distinguishable in one
/// deterministic run, with no load and no repetition.
#[test]
fn findings67_mid_turn_receipt_does_not_imply_publication() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    let _publish_min = set_publish_min_ms("0");

    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();

    // Released by the test, read by the shard: it ends the in-flight turn.
    let release = Arc::new(AtomicBool::new(false));
    let (running_tx, running_rx) = mpsc::channel();
    // The primitive's own entry signal is unused here: this task sends its own
    // receipt before it starts freezing.
    let (entered_tx, _entered_rx) = mpsc::sync_channel::<()>(1);
    let shard_release = Arc::clone(&release);
    runtime
        .start_on(0, move || async move {
            // Sent from inside the turn: the start recipe has been drained and
            // counted on this shard, and no boundary publication can have run
            // since (drain and poll are the same turn; publish is its end).
            running_tx.send(()).unwrap();
            // Freeze in slices against the gate instead of for a fixed
            // duration: the pin's ordering must not depend on how long the
            // reading thread takes, or it would be load-sensitive again (see
            // `busy_spin_poll` for the primitive itself). Each slice keeps
            // this task inside its poll, so the shard never reaches the turn
            // boundary until the test releases it. The deadline bounds a lost
            // release to a failure, never a hang.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !shard_release.load(Ordering::Acquire) && Instant::now() < deadline {
                probe::busy_spin_poll(Duration::from_millis(10), entered_tx.clone()).await;
            }
        })
        .unwrap();

    running_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Read first, release the shard second, assert third: the assertions below
    // are allowed to panic, and a panicking test thread must never leave a
    // shard spinning inside its turn.
    let mid_turn = runtime.metrics_view().unwrap();
    let mid_turn_spawned_shard_0 = mid_turn.value("miniss_tasks_spawned_total", Some(0));
    let mid_turn_spawned_total = mid_turn.value("miniss_tasks_spawned_total", None);
    release.store(true, Ordering::Release);

    assert_eq!(mid_turn.consecutive_failures, 0);
    assert_eq!(
        mid_turn_spawned_shard_0,
        Some(0),
        "a scrape inside a turn must read the previous publication round, not \
         the counters this turn already moved (finding #67)"
    );
    assert_eq!(mid_turn_spawned_total, Some(0));
    // The fold invariant is still exact in that stale round — a round is a
    // complete snapshot of every shard, so staleness never makes it incoherent.
    assert_merged_total_is_the_shard_fold(&mid_turn, "mid-turn publication");

    runtime
        .shutdown_with_timeout(Duration::from_secs(5))
        .unwrap();
    runtime.join().unwrap();

    // Nothing was lost: the exit publication carries the increment the
    // mid-turn scrape could not see yet.
    let final_view = runtime.metrics_view().unwrap();
    assert_eq!(
        final_view.value("miniss_tasks_spawned_total", Some(0)),
        Some(1)
    );
    assert_eq!(
        final_view.value("miniss_tasks_completed_total", Some(0)),
        Some(1)
    );
    assert!(
        final_view
            .value("miniss_tasks_polled_total", Some(0))
            .unwrap()
            >= 1
    );
    assert_eq!(
        final_view.value("miniss_tasks_spawned_total", None),
        Some(1)
    );
}

#[test]
fn publication_is_visible_without_any_sampler_pass() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    // This test asserts first-scrape visibility and growing `parks`, both of
    // which require turn-fresh publication: `0` publishes on every loop turn.
    // (Under the default 10 s rate limit the same assertions hold against the
    // first publication's data or after the final one — cumulative counters
    // make the stale view correct, just older.)
    let _publish_min = set_publish_min_ms("0");

    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
    let interval = runtime.metrics_interval();
    assert_eq!(
        interval,
        rust_miniss::config::metrics_interval(),
        "the runtime must use the startup-resolved metrics cadence"
    );

    // No control-plane thread and no periodic pass exists: the first scrape
    // after the settled traffic must already reflect what the workers
    // published at their own event-loop boundaries.  Nothing here waits on a
    // clock before the first scrape — the ordering below is a real
    // happens-before, not a sleep.
    //
    // The phase-1 channel receipts prove the tasks *ran*, but not that the
    // workers' end-of-turn publication landed (the task's send happens
    // mid-turn; `publish_metrics_if_due` runs at the turn boundary).  A
    // per-shard phase-2 probe recipe, enqueued only after every phase-1
    // receipt, is processed on a strictly later turn (bounded-inbox FIFO),
    // so observing the probe receipt proves the phase-1 turns published —
    // the scrape below is deterministic with no sampler and no clock.
    const TASKS: usize = 4;
    const TASKS_PER_SHARD: usize = TASKS / 2;
    let (tx, rx) = mpsc::channel();
    for core_id in 0..2 {
        for _ in 0..TASKS_PER_SHARD {
            let tx = tx.clone();
            runtime
                .start_on(core_id, move || async move {
                    tx.send(()).unwrap();
                })
                .unwrap();
        }
    }
    drop(tx);
    for _ in 0..TASKS {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    // Phase-2: turn-boundary publication proof (see comment above).
    let (probe_tx, probe_rx) = mpsc::channel();
    for core_id in 0..2 {
        let probe_tx = probe_tx.clone();
        runtime
            .start_on(core_id, move || async move {
                probe_tx.send(()).unwrap();
            })
            .unwrap();
    }
    drop(probe_tx);
    for _ in 0..2 {
        probe_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    let first = runtime.metrics_view().unwrap();
    assert_eq!(first.consecutive_failures, 0);
    assert_eq!(first.runtime.cores.len(), 2);
    let spawned: u64 = first
        .runtime
        .cores
        .iter()
        .map(|shard| shard.tasks_spawned)
        .sum();
    assert!(
        spawned >= TASKS as u64,
        "loop-boundary publication must be visible on the first scrape, got {spawned}"
    );

    // Park accounting is published by idle workers on their own loop boundary.
    // No scrape triggers it and no sampler clock exists, so growing `parks`
    // here is direct evidence of worker-side push without any reader.
    let deadline = Instant::now() + Duration::from_secs(5);
    let latest = loop {
        assert!(
            Instant::now() < deadline,
            "idle workers never published park accounting"
        );
        std::thread::sleep(Duration::from_millis(20));
        let view = runtime.metrics_view().unwrap();
        if view.runtime.cores.iter().all(|shard| shard.parks > 0) {
            break view;
        }
    };

    // Counters are monotonic across scrapes.
    for (before, after) in first.runtime.cores.iter().zip(&latest.runtime.cores) {
        assert!(after.tasks_polled >= before.tasks_polled);
        assert!(after.parks >= before.parks);
    }

    runtime
        .shutdown_with_timeout(Duration::from_secs(5))
        .unwrap();
    runtime.join().unwrap();
}

/// The final publication must ignore the minimum publication interval: with
/// the loop-boundary publish rate-limited far beyond this test's duration,
/// any post-shutdown freshness can only come from the exit path's
/// unconditional publication (`CpuCore::publish_metrics`).
#[test]
fn final_publication_fires_regardless_of_the_publication_interval() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    // One hour: no loop-boundary publish can fire during this test after the
    // worker's first turn.
    let _publish_min = set_publish_min_ms("3600000");

    const TASKS: u64 = 24;
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let (tx, rx) = mpsc::channel();
    for _ in 0..TASKS {
        let tx = tx.clone();
        runtime
            .start_on(0, move || async move {
                tx.send(()).unwrap();
            })
            .unwrap();
    }
    drop(tx);
    for _ in 0..TASKS {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    // Let the idle worker run park cycles: its park accounting accumulates
    // locally but stays unpublished while the rate limit holds.
    std::thread::sleep(Duration::from_millis(20));

    // Mid-run the slot may legitimately be stale — cumulative counters mean
    // the scrape lags behind the traffic, never lies about it.
    let stale = runtime.metrics_view().unwrap();
    assert!(stale.runtime.cores[0].tasks_spawned <= TASKS);

    runtime
        .shutdown_with_timeout(Duration::from_secs(5))
        .unwrap();
    runtime.join().unwrap();

    // The final publication ignored the interval: the frozen slot holds the
    // counters of the worker's last turn exactly.
    let final_view = runtime.metrics_view().unwrap();
    assert_eq!(
        final_view.value("miniss_tasks_spawned_total", None),
        Some(TASKS),
        "the final publication must carry the last turn's spawned count"
    );
    assert_eq!(
        final_view.value("miniss_tasks_completed_total", None),
        Some(TASKS),
        "the final publication must carry the last turn's completed count"
    );
    assert!(
        final_view.runtime.cores[0].parks > 0,
        "the final publication must carry post-park accounting despite the rate limit"
    );
}

#[test]
fn scrapes_during_shutdown_leave_no_control_state_behind() {
    let _test_lock = runtime_test_lock();
    init_tracing();

    // Repeated shutdowns while a scrape loop is running: a slot read never
    // enqueues anything into a worker inbox, so a scrape concurrent with
    // `shutdown()` must leave no control message — and no other control state
    // — behind in the post-join termination snapshot.  This is the regression
    // guard for any future change that reintroduces control-plane traffic into
    // the scrape path.
    for round in 0..8 {
        let runtime = MultiCoreRuntime::new(Some(2)).unwrap();
        let (tx, rx) = mpsc::channel();
        for core_id in 0..2 {
            let tx = tx.clone();
            runtime
                .start_on(core_id, move || async move {
                    tx.send(()).ok();
                })
                .unwrap();
        }
        drop(tx);
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        // Keep scraping right up to the shutdown cutoff so any hidden
        // control-plane round trip would be as likely as possible to be in
        // flight when `shutdown()` closes admission.
        let stop = Arc::new(AtomicBool::new(false));
        let scraper = {
            let runtime = Arc::clone(&runtime);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let _ = runtime.metrics_refresh(Duration::from_millis(200));
                }
            })
        };
        std::thread::sleep(Duration::from_millis(60));
        runtime
            .shutdown_with_timeout(Duration::from_secs(5))
            .unwrap();
        stop.store(true, Ordering::Release);
        scraper.join().unwrap();
        runtime.join().unwrap();

        let snapshot = runtime.termination_snapshot().unwrap();
        assert!(
            snapshot.all_zero(),
            "round {round} left control state behind: {snapshot:?}"
        );
        drop(runtime);
    }
}

#[test]
fn a_quiesced_runtime_keeps_answering_from_frozen_slots() {
    let _test_lock = runtime_test_lock();
    init_tracing();

    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let baseline = runtime.metrics_refresh(Duration::from_secs(2)).unwrap();
    assert_eq!(baseline.consecutive_failures, 0);

    runtime
        .shutdown_with_timeout(Duration::from_secs(5))
        .unwrap();
    runtime.join().unwrap();

    // The workers are gone and their slots are frozen at the final
    // publication, but the runtime object still owns the slots: scrapes must
    // keep answering, bounded, with identical counter values.
    let scrape_started = Instant::now();
    let frozen = runtime
        .metrics_refresh(Duration::from_millis(500))
        .unwrap_or_else(|err| panic!("frozen slots must stay readable: {err}"));
    assert!(
        scrape_started.elapsed() < Duration::from_secs(10),
        "a post-join scrape must stay bounded"
    );
    assert_eq!(frozen.consecutive_failures, 0);
    assert_eq!(frozen.runtime.cores.len(), 1);

    let frozen_again = runtime.metrics_view().unwrap();
    for descriptor in series_descriptors() {
        assert_eq!(
            frozen.value(descriptor.name, Some(0)),
            frozen_again.value(descriptor.name, Some(0)),
            "{} must be frozen after join",
            descriptor.name
        );
    }

    // Between the baseline and the freeze the workers may still have worked,
    // so counters only move forward.
    for descriptor in series_descriptors() {
        if descriptor.metric_type != MetricType::Counter {
            continue;
        }
        let before = baseline.value(descriptor.name, Some(0));
        let after = frozen.value(descriptor.name, Some(0));
        assert!(
            after >= before,
            "{} must not go backwards across shutdown",
            descriptor.name
        );
    }

    drop(runtime);
}

#[test]
fn concurrent_scrapes_during_worker_activity_stay_consistent() {
    let _test_lock = runtime_test_lock();
    init_tracing();
    // The scraper hammers the slots while workers publish at their boundary;
    // `0` keeps the publication rate high so the seqlock retry path is
    // actually stressed, and the post-quiesce convergence scrape below sees
    // the traffic's terminal state within a turn.
    let _publish_min = set_publish_min_ms("0");

    const SHARDS: usize = 2;
    const TASKS: usize = 400;
    const TASKS_PER_SHARD: usize = TASKS / SHARDS;

    let runtime = Arc::new(MultiCoreRuntime::new(Some(SHARDS)).unwrap());

    // One scraper hammering `metrics_view` while workers publish at their loop
    // boundary: this is the publication retry-path stress.  Every scrape must
    // be internally consistent (merged total == fold of the per-shard series
    // in the same view), per-shard counters must never go backwards, and no
    // shard may report more completed than spawned at a turn boundary.
    let stop = Arc::new(AtomicBool::new(false));
    let scraper = {
        let runtime = Arc::clone(&runtime);
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            let mut last: BTreeMap<usize, BTreeMap<&'static str, u64>> = BTreeMap::new();
            let mut scrapes = 0usize;
            while !stop.load(Ordering::Acquire) {
                let view = runtime.metrics_view().unwrap_or_else(|err| {
                    panic!("scrape {scrapes} must succeed under load: {err}")
                });
                for descriptor in series_descriptors() {
                    let shard_values: Vec<(usize, u64)> = view
                        .runtime
                        .cores
                        .iter()
                        .map(|shard| (shard.core_id, descriptor.read(shard)))
                        .collect();
                    let folded = match descriptor.merge {
                        Merge::Sum => shard_values
                            .iter()
                            .map(|(_, value)| *value)
                            .fold(0u64, u64::saturating_add),
                        Merge::Max => shard_values
                            .iter()
                            .map(|(_, value)| *value)
                            .max()
                            .unwrap_or(0),
                    };
                    assert_eq!(
                        view.value(descriptor.name, None),
                        Some(folded),
                        "{} total must equal the shard fold during concurrent publication",
                        descriptor.name
                    );
                    if descriptor.metric_type == MetricType::Counter {
                        for (core_id, value) in shard_values {
                            let previous = last
                                .entry(core_id)
                                .or_default()
                                .insert(descriptor.name, value);
                            if let Some(previous) = previous {
                                assert!(
                                    value >= previous,
                                    "{} on shard {core_id} went backwards: \
                                     {previous} -> {value}",
                                    descriptor.name
                                );
                            }
                        }
                    }
                }
                for shard in &view.runtime.cores {
                    assert!(
                        shard.tasks_spawned >= shard.tasks_completed,
                        "shard {} reported completed > spawned at a turn boundary",
                        shard.core_id
                    );
                }
                scrapes += 1;
            }
            scrapes
        })
    };

    let (tx, rx) = mpsc::channel();
    for index in 0..TASKS {
        let core_id = index % SHARDS;
        let tx = tx.clone();
        runtime
            .start_on(core_id, move || async move {
                tx.send(()).unwrap();
            })
            .unwrap();
    }
    drop(tx);
    for _ in 0..TASKS {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    stop.store(true, Ordering::Release);
    let scrapes = scraper.join().unwrap();
    assert!(
        scrapes > 0,
        "the scraper must have completed at least one scrape"
    );

    // Convergence: the terminal per-shard state is read from the frozen slots
    // after the workers are joined, i.e. from the exit publication that runs
    // after each worker's last turn (findings #67). A scrape taken while the
    // workers are alive can legitimately be one publication round behind the
    // receipts, so "quiesced" alone would not make this assertion exact.
    runtime
        .shutdown_with_timeout(Duration::from_secs(5))
        .unwrap();
    runtime.join().unwrap();
    let view = runtime.metrics_refresh(Duration::from_secs(2)).unwrap();
    assert_eq!(
        view.value("miniss_tasks_spawned_total", None),
        Some(TASKS as u64)
    );
    assert_eq!(
        view.value("miniss_tasks_completed_total", None),
        Some(TASKS as u64)
    );
    assert_eq!(
        view.value("miniss_tasks_spawned_total", Some(0)),
        Some(TASKS_PER_SHARD as u64)
    );
    assert_eq!(
        view.value("miniss_tasks_spawned_total", Some(1)),
        Some(TASKS_PER_SHARD as u64)
    );
}

/// Pin for the per-shard HTTP-server and io-backend counters that ride the
/// existing SPMR publication slot (`crate::http::stats`, `crate::io::stats`):
/// an `HttpServer` connection is counted on the shard that accepted it
/// (accepted, drained, active back to 0 after the graceful drain), and on
/// Linux a `kernel_timeout` expiry is counted on the shard whose backend
/// delivered it. The scrape comes after a probe task per shard, so the turns
/// that produced the traffic have provably reached their publication
/// boundaries (the same happens-before the other tests in this file use) —
/// no sleeps and no rate-limit luck.
#[test]
fn http_server_and_kernel_timeout_counters_reach_the_metrics_slot() {
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use rust_miniss::HttpServer;
    use std::cell::Cell;
    use std::convert::Infallible;
    use std::io::{Read as _, Write as _};
    use std::rc::Rc;

    let _test_lock = runtime_test_lock();
    init_tracing();
    let _publish_min = set_publish_min_ms("0");

    let runtime = MultiCoreRuntime::new(Some(2)).unwrap();

    #[cfg(target_os = "linux")]
    {
        // One kernel timeout expiry on shard 0 (a local `Runtime::new()` would
        // count on the test thread; the counter is per worker shard).
        let (kt_tx, kt_rx) = mpsc::channel();
        runtime
            .start_on(0, move || async move {
                let err = rust_miniss::fs::kernel_timeout(Duration::from_millis(10))
                    .await
                    .expect_err("kernel timeout expires with ETIME");
                assert_eq!(err.raw_os_error(), Some(libc::ETIME));
                kt_tx.send(()).unwrap();
            })
            .unwrap();
        kt_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("kernel timeout task did not complete");
    }

    let server = HttpServer::new(runtime.clone(), "127.0.0.1:0".parse().unwrap())
        .drain_timeout(Duration::from_secs(5))
        .serve(|| {
            let hits = Rc::new(Cell::new(0u64));
            service_fn(move |_req: Request<Incoming>| {
                let hits = hits.clone();
                async move {
                    hits.set(hits.get() + 1);
                    Ok::<_, Infallible>(Response::new(Full::new(bytes::Bytes::from_static(b"ok"))))
                }
            })
        })
        .expect("HttpServer::serve");
    let addr = server.local_addr();

    // Keep-alive client: read the response, then the server's graceful
    // shutdown closes this idle connection and counts it as drained.
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .expect("connect to HttpServer");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: keep-alive\r\n\r\n")
        .expect("write request");
    let mut buf = [0u8; 256];
    let mut total = Vec::new();
    while !total.windows(2).any(|window| window == b"ok") {
        let n = stream.read(&mut buf).expect("read response");
        assert!(n > 0, "connection closed before the response arrived");
        total.extend_from_slice(&buf[..n]);
    }
    let shutdown = std::thread::spawn(move || server.shutdown_with_timeout(Duration::from_secs(5)));
    // The server's graceful shutdown closes the idle keep-alive connection.
    let n = stream.read(&mut buf).expect("read EOF");
    assert_eq!(
        n, 0,
        "graceful shutdown must close the idle keep-alive connection"
    );
    assert!(
        shutdown.join().expect("shutdown thread"),
        "the connection must finish inside the drain window"
    );

    // Turn-boundary proof: a probe task per shard enqueued after the drain;
    // observing its receipt means every earlier turn (including the
    // connection task's drop) published its counters.
    let (probe_tx, probe_rx) = mpsc::channel();
    for core_id in 0..2 {
        let probe_tx = probe_tx.clone();
        runtime
            .start_on(core_id, move || async move {
                probe_tx.send(()).unwrap();
            })
            .unwrap();
    }
    drop(probe_tx);
    for _ in 0..2 {
        probe_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("turn-boundary probe did not run");
    }

    let view = runtime.metrics_view().unwrap();
    let accepted: u64 = view
        .runtime
        .cores
        .iter()
        .map(|shard| shard.http_connections_accepted)
        .sum();
    let drained_count: u64 = view
        .runtime
        .cores
        .iter()
        .map(|shard| shard.http_connections_drained)
        .sum();
    let active: u64 = view
        .runtime
        .cores
        .iter()
        .map(|shard| shard.http_connections_active as u64)
        .sum();
    assert_eq!(accepted, 1, "exactly one connection was accepted");
    assert_eq!(drained_count, 1, "the connection drained gracefully");
    assert_eq!(active, 0, "no connection task is still alive after drain");
    assert_eq!(
        view.value("miniss_http_connections_accepted_total", None),
        Some(1),
        "the accepted counter is exposed as a runtime-wide series"
    );
    assert_eq!(
        view.value("miniss_http_connections_drained_total", None),
        Some(1),
        "the drained counter is exposed as a runtime-wide series"
    );
    assert_eq!(
        view.value("miniss_http_connections_active", None),
        Some(0),
        "the active gauge is back to zero after drain"
    );

    #[cfg(target_os = "linux")]
    {
        let fired: u64 = view
            .runtime
            .cores
            .iter()
            .map(|shard| shard.io_kernel_timeouts_fired)
            .sum();
        assert_eq!(fired, 1, "one kernel timeout expiry was counted on shard 0");
        assert_eq!(
            view.value("miniss_io_kernel_timeouts_fired_total", None),
            Some(1),
            "the kernel timeout counter is exposed as a runtime-wide series"
        );
    }

    runtime
        .shutdown_with_timeout(Duration::from_secs(5))
        .unwrap();
    runtime.join().unwrap();
}

/// Pin for the HTTP/2 handshake-deadline eviction counter (UX-4 residue,
/// findings #70): an `HttpServer::http2()` connection that stalls partway
/// through the HTTP/2 preface is evicted by the handshake deadline (the peer
/// sees EOF), the eviction is counted on the shard that owned the connection,
/// and it is exposed as a Prometheus series through the same SPMR slot.
///
/// No sleeps: the read blocks until the deadline arm closes the connection,
/// and the scrape follows a probe task enqueued after the eviction (the same
/// turn-boundary happens-before the other tests in this file use).
#[test]
fn http2_handshake_deadline_evictions_reach_the_metrics_slot() {
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use rust_miniss::HttpServer;
    use std::convert::Infallible;
    use std::io::{Read as _, Write as _};

    let _test_lock = runtime_test_lock();
    init_tracing();
    let _publish_min = set_publish_min_ms("0");

    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();
    let server = HttpServer::new(runtime.clone(), "127.0.0.1:0".parse().unwrap())
        .drain_timeout(Duration::from_secs(2))
        .http2()
        .serve(|| {
            service_fn(|_req: Request<Incoming>| async move {
                Ok::<_, Infallible>(Response::new(Full::new(bytes::Bytes::from_static(b"ok"))))
            })
        })
        .expect("HttpServer::serve (h2c)");
    let addr = server.local_addr();

    // Send only the first 16 bytes of the 24-byte HTTP/2 client preface: the
    // handshake gate stays pending, so only the handshake deadline can close
    // the connection.
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .expect("connect to HttpServer");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("read timeout");
    stream
        .write_all(b"PRI * HTTP/2.0\r\n")
        .expect("write partial preface");

    // The server may send its own SETTINGS frame first; drain until the
    // deadline eviction closes the connection (EOF) inside the read timeout.
    let mut buf = [0u8; 256];
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => assert!(
                Instant::now() < deadline,
                "the unfinished handshake was not closed by the server at the deadline \
                 (findings #70/UX-4)"
            ),
            Err(error) => panic!(
                "read after the handshake deadline failed: {error} (the connection must be \
                 closed by the eviction, findings #70/UX-4)"
            ),
        }
    }

    // Turn-boundary proof: a probe task enqueued after the eviction; observing
    // its receipt means the earlier turn (including the eviction increment)
    // reached its publication boundary.
    let (probe_tx, probe_rx) = mpsc::channel();
    runtime
        .start_on(0, move || async move {
            probe_tx.send(()).unwrap();
        })
        .unwrap();
    probe_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("turn-boundary probe did not run");

    let view = runtime.metrics_view().unwrap();
    let evictions: u64 = view
        .runtime
        .cores
        .iter()
        .map(|shard| shard.http_handshake_deadline_evictions)
        .sum();
    assert_eq!(
        evictions, 1,
        "one HTTP/2 handshake-deadline eviction was counted on its shard"
    );
    assert_eq!(
        view.value("miniss_http_handshake_deadline_evictions_total", None),
        Some(1),
        "the handshake-deadline eviction counter is exposed as a runtime-wide series"
    );

    assert!(
        server.shutdown_with_timeout(Duration::from_secs(2)),
        "server drained after the eviction"
    );
    runtime
        .shutdown_with_timeout(Duration::from_secs(5))
        .unwrap();
    runtime.join().unwrap();
}
