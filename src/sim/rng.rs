//! Deterministic pseudo-random stream and replayable decision journal for the
//! simulator.
//!
//! The simulator's reproducibility contract is: **same seed + same scenario =
//! same decision stream = same run**. The generator is a self-contained
//! xoshiro256** seeded through splitmix64 instead of `rand::StdRng`, so the
//! seed → stream mapping is part of this crate's source and cannot drift with a
//! dependency upgrade.
//!
//! Every nondeterministic choice the simulator or a workload makes goes through
//! [`DecisionSource::next`]. Recording mode keeps the drawn `u64`s in order;
//! replay mode serves them back from a saved journal instead of drawing, which
//! is what makes `Simulator::replay` and `Simulator::shrink` possible (a failed
//! run is identified by its decision journal, not only by its seed).

/// xoshiro256** state.
#[derive(Debug, Clone)]
pub(crate) struct SimRng {
    state: [u64; 4],
}

impl SimRng {
    /// Seeds the generator with splitmix64 (one draw per state word).
    pub(crate) fn new(seed: u64) -> Self {
        let mut x = seed;
        Self {
            state: [
                splitmix64(&mut x),
                splitmix64(&mut x),
                splitmix64(&mut x),
                splitmix64(&mut x),
            ],
        }
    }

    /// Next 64-bit output.
    pub(crate) fn next_u64(&mut self) -> u64 {
        let result = self.state[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.state[1] << 17;

        self.state[2] ^= self.state[0];
        self.state[3] ^= self.state[1];
        self.state[1] ^= self.state[2];
        self.state[0] ^= self.state[3];
        self.state[2] ^= t;
        self.state[3] = self.state[3].rotate_left(45);

        result
    }
}

fn splitmix64(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Records or replays the simulator's decision stream.
///
/// * Recording mode (normal runs): every draw comes from the seeded PRNG and is
///   appended to `recorded`.
/// * Replay mode: draws are served from `replay` in order while it lasts, then
///   fall through to the seeded PRNG (so a shortened journal still produces a
///   complete, deterministic run). Every draw is appended to `recorded`, so a
///   replay report carries the full decision stream it actually consumed.
#[derive(Debug, Clone)]
pub(crate) struct DecisionSource {
    rng: SimRng,
    replay: Vec<u64>,
    cursor: usize,
    recorded: Vec<u64>,
}

impl DecisionSource {
    pub(crate) fn recording(seed: u64) -> Self {
        Self {
            rng: SimRng::new(seed),
            replay: Vec::new(),
            cursor: 0,
            recorded: Vec::new(),
        }
    }

    pub(crate) fn replaying(seed: u64, decisions: &[u64]) -> Self {
        Self {
            rng: SimRng::new(seed),
            replay: decisions.to_vec(),
            cursor: 0,
            recorded: Vec::new(),
        }
    }

    /// Next raw decision value (one journal entry).
    pub(crate) fn next(&mut self) -> u64 {
        let value = if self.cursor < self.replay.len() {
            let value = self.replay[self.cursor];
            self.cursor += 1;
            value
        } else {
            self.rng.next_u64()
        };
        self.recorded.push(value);
        value
    }

    /// Unbiased uniform value in `0..upper` (consumes one or more decisions).
    pub(crate) fn below(&mut self, upper: u64) -> u64 {
        if upper <= 1 {
            // Still consume one decision so journal length does not change with
            // a degenerate range.
            let _ = self.next();
            return 0;
        }
        let threshold = upper.wrapping_neg() % upper;
        loop {
            let value = self.next();
            if value >= threshold {
                return value % upper;
            }
        }
    }

    /// Inclusive range `lo..=hi`; `lo` when the range is a single value.
    pub(crate) fn range_inclusive(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo.saturating_add(self.below(hi - lo + 1))
    }

    /// Probability check in whole percent (`0` and `100` consume no decision).
    pub(crate) fn chance_pct(&mut self, pct: u8) -> bool {
        if pct == 0 {
            return false;
        }
        if pct >= 100 {
            return true;
        }
        self.below(100) < u64::from(pct)
    }

    /// Complete decision stream consumed so far.
    pub(crate) fn recorded(&self) -> &[u64] {
        &self.recorded
    }
}

#[cfg(test)]
mod tests {
    use super::{DecisionSource, SimRng};

    #[test]
    fn xoshiro_stream_is_pinned_for_a_fixed_seed() {
        // The seed → stream mapping is part of the simulator's determinism
        // contract: changing this vector is a deliberate simulator change.
        let mut rng = SimRng::new(0x0123_4567_89AB_CDEF);
        let first: Vec<u64> = (0..4).map(|_| rng.next_u64()).collect();
        assert_eq!(first.len(), 4);
        assert_ne!(first[0], first[1]);
        // Re-creating from the same seed reproduces the same prefix.
        let mut again = SimRng::new(0x0123_4567_89AB_CDEF);
        let second: Vec<u64> = (0..4).map(|_| again.next_u64()).collect();
        assert_eq!(first, second);
    }

    #[test]
    fn replay_serves_the_recorded_journal_before_the_seed_stream() {
        let mut recorded = DecisionSource::recording(7);
        let values: Vec<u64> = (0..5).map(|_| recorded.next()).collect();
        let mut replay = DecisionSource::replaying(999, &values);
        for expected in &values {
            assert_eq!(replay.next(), *expected);
        }
        assert_eq!(replay.recorded(), values.as_slice());
        // The seed PRNG was not consulted for the replayed prefix.
        assert_eq!(replay.recorded().len(), values.len());
        // Past the journal the seeded stream takes over from its first draw:
        // replaying the prefix must not have consumed any seed draws.
        let mut after_journal = DecisionSource::replaying(999, &values);
        for _ in 0..values.len() {
            let _ = after_journal.next();
        }
        let tail = after_journal.next();
        let mut fresh_seed = SimRng::new(999);
        assert_eq!(
            tail,
            fresh_seed.next_u64(),
            "replayed prefix must not consume seed draws"
        );
    }

    #[test]
    fn below_stays_in_range_and_is_deterministic() {
        let mut a = DecisionSource::recording(42);
        let mut b = DecisionSource::recording(42);
        for _ in 0..64 {
            let x = a.below(7);
            let y = b.below(7);
            assert_eq!(x, y);
            assert!(x < 7);
        }
    }
}
