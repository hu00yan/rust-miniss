//! Runtime clock seam for deterministic simulation.
//!
//! Production code reaches time through [`now`] inside the timer path
//! (`SleepFuture`, `Interval`, `TimerWheel`). A worker thread has no virtual
//! clock installed, so [`now`] is exactly `Instant::now()` there. The
//! deterministic simulator (`crate::sim`) installs a virtual instant with
//! [`VirtualClockGuard`] around every simulated turn, so timer deadlines,
//! expiration checks and the timer wheel's idle fast-forward all share one
//! timeline that only advances when the simulator advances it.
//!
//! Scope: this seam deliberately covers the timer path only. Wall-clock reads
//! that feed metrics (`Instant::now()` around a park or flush) do not affect
//! behaviour and stay on the real clock. A runtime thread sees at most one
//! virtual clock at a time; the guard restores the previous value on drop so
//! nested installs are safe.

use std::cell::Cell;
use std::time::Instant;

thread_local! {
    /// Virtual instant installed by the simulator for the current thread.
    /// `None` means the real wall clock.
    static VIRTUAL_NOW: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Returns the runtime's current time (`Instant::now()` unless a virtual clock
/// is installed on this thread).
#[inline]
pub(crate) fn now() -> Instant {
    VIRTUAL_NOW
        .with(|cell| cell.get())
        .unwrap_or_else(Instant::now)
}

/// Scoped virtual-time installation for [`now`].
///
/// Installs a fixed instant for the guard's lifetime and restores the previous
/// value on drop (nesting supported). The simulator re-enters a fresh guard
/// with the current virtual instant before each simulated turn.
pub(crate) struct VirtualClockGuard {
    previous: Option<Instant>,
}

impl VirtualClockGuard {
    /// Installs `at` as this thread's current time until the guard drops.
    pub(crate) fn enter(at: Instant) -> Self {
        let previous = VIRTUAL_NOW.with(|cell| cell.replace(Some(at)));
        Self { previous }
    }

    /// Moves the installed virtual instant forward.
    ///
    /// The simulator's driver advances kernel time *inside* a turn (a park
    /// delivers completions and timer wakeups and those tasks are polled
    /// before the turn returns). The turn's clock guard must follow, or a task
    /// woken by that park would read the pre-park time and schedule its next
    /// deadline in the past. A no-op when no virtual clock is installed.
    pub(crate) fn set_virtual_now(at: Instant) {
        VIRTUAL_NOW.with(|cell| {
            if cell.get().is_some() {
                cell.set(Some(at));
            }
        });
    }
}

impl Drop for VirtualClockGuard {
    fn drop(&mut self) {
        VIRTUAL_NOW.with(|cell| cell.set(self.previous));
    }
}
