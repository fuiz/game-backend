//! Where this object's game logic gets its clock and its randomness.
//!
//! A tick is logged with every event it accompanied, so its stored shape is
//! part of the journal's format: the fields keep the names and order logs on
//! disk already use.

use fuiz::{
    tick::{Rng, Tick},
    time::Timestamp,
};
use serde::{Deserialize, Serialize};

/// The real clock and a fresh seed, sampled as each event is recorded.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SampledTick {
    now: Timestamp,
    seed: u64,
}

impl SampledTick {
    /// Reads the clock and draws a seed.
    pub fn sample() -> Self {
        Self {
            // `Date.now()`: the Workers runtime's wall clock, in milliseconds.
            now: Timestamp::from_nanos_since_epoch(worker::Date::now().as_millis().saturating_mul(1_000_000)),
            seed: fastrand::u64(..),
        }
    }
}

impl Tick for SampledTick {
    type Rng = SeededRng;

    fn now(self) -> Timestamp {
        self.now
    }

    fn rng(self) -> SeededRng {
        SeededRng::new(self.seed)
    }
}

/// A generator replaying the sequence its seed determines.
pub struct SeededRng(fastrand::Rng);

impl SeededRng {
    /// A generator seeded with `seed`.
    pub fn new(seed: u64) -> Self {
        Self(fastrand::Rng::with_seed(seed))
    }
}

impl Rng for SeededRng {
    fn usize(&mut self, range: std::ops::Range<usize>) -> usize {
        self.0.usize(range)
    }

    fn fill(&mut self, bytes: &mut [u8]) {
        self.0.fill(bytes);
    }
}

/// The operating system's cryptographically secure generator, for ids a
/// client later presents to prove who it is. A seeded generator would let
/// anyone who learned the seed predict them.
pub struct SecureRng;

impl Rng for SecureRng {
    fn usize(&mut self, range: std::ops::Range<usize>) -> usize {
        let span = u64::try_from(range.end - range.start).expect("a range that fits in u64");
        assert!(span > 0, "drawing from an empty range");
        // Draws above the last whole multiple of `span` would favour the low
        // end of the range, so they are thrown back.
        let limit = u64::MAX - u64::MAX % span;
        loop {
            let draw = getrandom::u64().expect("the system generator is available");
            if draw < limit {
                let offset = usize::try_from(draw % span).expect("an offset below the range's width");
                return range.start + offset;
            }
        }
    }

    fn fill(&mut self, bytes: &mut [u8]) {
        getrandom::fill(bytes).expect("the system generator is available");
    }
}
