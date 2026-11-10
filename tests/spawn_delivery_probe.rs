//! Deterministic probes for the delivery discipline (owner verdict:
//! "那个一秒写死超时肯定是错的"). Pins the contract that foreign-thread task
//! admission returns its definitive delivery outcome **without** waiting for
//! the owner shard to process its inbox — the old admission-ack wait
//! (`recv_timeout(1s)`, timeouts misreported as `RuntimeStopping`) must stay
//! dead.
//!
//! The cancel facet is gone with the retired cross-core cancel API (MUST NOT
//! #11): `start_on`/`spawn_detached` deliver a construction recipe whose
//! `try_send` success is the whole contract — `Full`/`Disconnected` are
//! definitive errors — so delivery semantics are enforced by construction and
//! no `CancelOutcome` enumeration remains to probe.

#[path = "common/probe.rs"]
mod probe;

use probe::busy_spin_poll;
use rust_miniss::MultiCoreRuntime;
use std::time::{Duration, Instant};

#[test]
fn foreign_start_on_returns_while_owner_shard_is_busy() {
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    runtime
        .start_on(0, move || {
            busy_spin_poll(Duration::from_millis(300), entered_tx)
        })
        .expect("spawn spin task");
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("owner did not enter blocking poll");

    // The shard is now stuck inside the spin's single poll for ~300ms.
    let start = Instant::now();
    runtime
        .start_on(0, || async {})
        .expect("foreign start_on must deliver");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(100),
        "foreign spawn blocked for {elapsed:?} waiting for shard admission: \
         the invented admission-ack deadline came back",
    );

    runtime
        .shutdown_with_timeout(Duration::from_secs(3))
        .expect("shutdown");
    runtime.join().expect("join");
}
