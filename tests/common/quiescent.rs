//! Integration-test shutdown-quiescence oracle (`assert_quiescent!`).
//!
//! Mirror of the `#[cfg(test)]` `QuiescenceGuard` in `src/multicore.rs`
//! (`mod tests`) — integration tests cannot see lib `#[cfg(test)]` items, so
//! the small helper is duplicated here. Keep both copies under 60 code lines
//! and cross-referenced.
//!
//! **Single source of truth.** The oracle is exactly one thing: the owning
//! runtime's own termination snapshot (`termination_snapshot().all_zero()`),
//! which accounts every shard-local resource of *this* runtime — tasks,
//! timers, inbox, pending ops, retained descriptors, and the acquire/release
//! ledger (`ResourceBalanceSnapshot::is_balanced_and_empty`). That snapshot
//! is attributable by construction: it counts only state this runtime owns.
//!
//! The process-wide open-fd count is **not** part of the oracle (demoted
//! 2026-12-13, findings "QUIC props parallel-sensitive failures"). It is
//! process-global, so under parallel test execution sibling tests' live
//! runtimes inflate it and no per-test baseline can attribute growth to the
//! runtime under test — the count that "grew" was mostly siblings' fds
//! (baselines of 38 observed). Making it pass previously required a
//! binary-wide lock serializing every real-network leg, i.e. slowing the
//! whole suite to protect a measurement that cannot be attributed. The fd
//! count remains available as an *observation* (`open_fd_count`, sampled and
//! reported, never asserted here); chaos harnesses that own their whole
//! process window may still assert on it in their own gated scenarios.
//! A real per-runtime descriptor leak still fails this oracle: retained
//! descriptors and unbalanced leases are snapshot fields.

use rust_miniss::MultiCoreRuntime;
use std::sync::Arc;
use std::time::Duration;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Observation-only tolerance for the reported fd count; see module doc.
const FD_OBSERVATION_TOLERANCE: usize = 2;

/// Process-wide open descriptor count.
///
/// `pub` for the chaos harness (`tests/common/chaos.rs`), whose churn scenarios
/// sample descriptor growth *while* a runtime is alive; the end-state oracle is
/// still the termination snapshot asserted below.
pub fn open_fd_count() -> usize {
    #[cfg(target_os = "linux")]
    let dir = "/proc/self/fd";
    #[cfg(not(target_os = "linux"))]
    let dir = "/dev/fd";
    std::fs::read_dir(dir)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

/// Own the runtime under test; `finish_quiescent` applies the snapshot oracle.
/// Drop bounds cleanup so an assertion panic cannot hang the suite.
pub struct QuiescenceGuard {
    runtime: Option<Arc<MultiCoreRuntime>>,
    baseline_fds: usize,
}

impl QuiescenceGuard {
    /// Captures the process fd count as an observation baseline only (see
    /// module doc: reported, never asserted — it cannot be attributed to
    /// this runtime under parallel execution).
    pub fn start(workers: Option<usize>) -> Self {
        Self {
            runtime: Some(MultiCoreRuntime::new(workers).expect("quiescence runtime")),
            baseline_fds: open_fd_count(),
        }
    }

    pub fn runtime(&self) -> &Arc<MultiCoreRuntime> {
        self.runtime.as_ref().expect("quiescence guard is active")
    }

    pub fn finish_quiescent(mut self, context: &'static str) {
        let runtime = self.runtime.take().expect("quiescence guard is active");
        runtime
            .shutdown_with_timeout(SHUTDOWN_TIMEOUT)
            .expect("shutdown request");
        runtime.join().expect("quiescence workers joined");
        let snapshot = runtime
            .termination_snapshot()
            .expect("termination snapshot");
        assert!(
            snapshot.all_zero(),
            "{context}: non-zero snapshot: {snapshot:?}"
        );
        drop(runtime);
        // Observation only (module doc): report process fd drift relative to
        // the start baseline. Under parallel execution this mostly measures
        // siblings; it is evidence for a human, never a verdict.
        let after = open_fd_count();
        if after > self.baseline_fds + FD_OBSERVATION_TOLERANCE {
            eprintln!(
                "{context}: process fd observation {} -> {}                  (process-global, not attributed; snapshot above is the oracle)",
                self.baseline_fds, after
            );
        }
    }
}

impl Drop for QuiescenceGuard {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            let _ = runtime.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
            let _ = runtime.join();
        }
    }
}

/// `assert_quiescent!(workers, "context", |runtime| { ... });` — run a body
/// against a fresh runtime, then apply the full shutdown-quiescence oracle.
/// `runtime` binds as `&Arc<MultiCoreRuntime>`. Requires the including file
/// to expose this module as `mod quiescent`.
#[allow(unused_macros)] // used by some test binaries, not all
macro_rules! assert_quiescent {
    ($workers:expr, $context:expr, |$runtime:ident| $body:block) => {{
        let guard = $crate::quiescent::QuiescenceGuard::start($workers);
        let $runtime: &std::sync::Arc<rust_miniss::MultiCoreRuntime> = guard.runtime();
        $body
        guard.finish_quiescent($context);
    }};
}

#[allow(unused_imports)]
pub(crate) use assert_quiescent;
