use std::task::Waker;
use std::time::Instant;

/// Represents an entry in the TimerWheel.
pub struct Entry {
    pub waker: Waker,
    pub remaining_rounds: u64,
    /// Earliest instant this entry's wheel tick can fire (used by the
    /// deterministic simulator's multi-shard scheduler; production paths do not
    /// read it).
    pub(crate) due_at: Instant,
}
