//! The nondeterministic inputs a single message handler is allowed to consume.
//!
//! Game logic never reads a clock or a random generator. It receives a
//! [`Tick`] instead, and the server running the game records every such value
//! next to the message it accompanied. Feeding the same message and the same
//! `Tick` back in therefore produces the same state and the same outgoing
//! messages, which is what makes log replay a faithful reconstruction rather
//! than an approximation.
//!
//! The crate defines what a tick provides but not where it comes from. It has
//! no random generator of its own, and `clippy.toml` forbids it the clocks
//! `std` offers, so the time and randomness a handler sees can only arrive
//! through a tick. Each server implements [`Tick`] and [`Rng`] over its own
//! sources.

use std::ops::Range;

use crate::time::Timestamp;

/// A clock reading plus a source of randomness, for one message.
///
/// Copy, and small enough to pass by value through the slide dispatch chain.
pub trait Tick: Copy {
    /// The generator [`Self::rng`] hands out.
    type Rng: Rng;

    /// The instant every timestamp written during this message should carry.
    fn now(self) -> Timestamp;

    /// A generator seeded for this message. Two calls must yield generators
    /// that produce the same sequence, so a handler drawing randomness twice
    /// must reuse one generator rather than asking for a second.
    fn rng(self) -> Self::Rng;
}

/// The random draws game logic makes, all reproducible from the tick that
/// supplied the generator.
pub trait Rng {
    /// A uniformly random index in `range`, which must not be empty.
    fn usize(&mut self, range: Range<usize>) -> usize;

    /// Fills `bytes` with random data.
    fn fill(&mut self, bytes: &mut [u8]);

    /// Shuffles `slice` in place, swapping each element with one at or before it.
    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in 1..slice.len() {
            slice.swap(i, self.usize(0..i + 1));
        }
    }

    /// A uniformly random element of `items`, or `None` if it is empty.
    fn choice<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() {
            return None;
        }
        items.get(self.usize(0..items.len()))
    }
}

/// A sampled tick for the crate's own tests, which may use a dev-only
/// generator that game logic itself cannot reach.
#[cfg(test)]
pub(crate) mod testing {
    use super::{Rng, Tick, Timestamp};

    /// The real clock and a fresh seed, like a server's live tick.
    #[derive(Clone, Copy, Debug)]
    pub struct TestTick {
        now: Timestamp,
        seed: u64,
    }

    impl Default for TestTick {
        fn default() -> Self {
            Self {
                now: crate::time::test_now(),
                seed: fastrand::u64(..),
            }
        }
    }

    impl Tick for TestTick {
        type Rng = TestRng;

        fn now(self) -> Timestamp {
            self.now
        }

        fn rng(self) -> TestRng {
            TestRng::seeded(self.seed)
        }
    }

    /// A seeded generator for tests.
    pub struct TestRng(fastrand::Rng);

    impl TestRng {
        /// A generator with a fresh random seed.
        pub fn new() -> Self {
            Self(fastrand::Rng::new())
        }

        /// A generator producing a fixed sequence.
        pub fn seeded(seed: u64) -> Self {
            Self(fastrand::Rng::with_seed(seed))
        }
    }

    impl Rng for TestRng {
        fn usize(&mut self, range: std::ops::Range<usize>) -> usize {
            self.0.usize(range)
        }

        fn fill(&mut self, bytes: &mut [u8]) {
            self.0.fill(bytes);
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::{Rng, testing::TestRng};

    // Logs written while the generator was called directly hold seeds whose
    // draws a replay must reproduce, so the provided methods have to consume
    // the generator exactly as fastrand's own versions do.
    #[test]
    fn shuffle_and_choice_draw_like_fastrand() {
        for seed in 0..200 {
            let mut items: Vec<u32> = (0..17).collect();
            let mut expected = items.clone();
            TestRng::seeded(seed).shuffle(&mut items);
            fastrand::Rng::with_seed(seed).shuffle(&mut expected);
            assert_eq!(items, expected, "shuffle with seed {seed}");

            let words = ["a", "b", "c", "d", "e"];
            assert_eq!(
                TestRng::seeded(seed).choice(&words),
                fastrand::Rng::with_seed(seed).choice(&words),
                "choice with seed {seed}"
            );
        }
    }
}
