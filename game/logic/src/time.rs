//! Timing primitives for game state.
//!
//! [`Timestamp`] is the single timestamp type the rest of the crate works
//! with: a wall-clock reading in nanoseconds since the UNIX epoch, the same in
//! every build and on every target. Its serde shape is that one number, so
//! persisted state survives Cloudflare KV / DO / fs round-trips.
//!
//! The crate never reads a clock. A `Timestamp` is built by the server from
//! its own clock reading and reaches game logic through
//! [`crate::tick::Tick::now`], so every instant the game acts on is one the
//! server recorded. Readings that step backwards (a wall clock corrected
//! under a running game) measure as zero elapsed rather than wrapping.

use serde::{Deserialize, Serialize};

pub use std::time::Duration;

/// Wall-clock timestamp, nanoseconds since the UNIX epoch.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct Timestamp {
    nanos_since_epoch: u64,
}

impl Timestamp {
    /// The instant `nanos_since_epoch` nanoseconds after the UNIX epoch, as
    /// read from the server's wall clock.
    #[inline]
    #[must_use]
    pub fn from_nanos_since_epoch(nanos_since_epoch: u64) -> Self {
        Self { nanos_since_epoch }
    }

    /// `self - earlier`, saturating at zero.
    #[inline]
    #[must_use]
    pub fn duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.nanos_since_epoch.saturating_sub(earlier.nanos_since_epoch))
    }
}

/// The current instant, for the crate's own tests: the one place in it that
/// reads a clock.
#[cfg(test)]
#[allow(clippy::disallowed_methods)]
pub(crate) fn test_now() -> Timestamp {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Timestamp::from_nanos_since_epoch(u64::try_from(since_epoch.as_nanos()).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn duration_since_is_zero_for_self() {
        let a = test_now();
        assert_eq!(a.duration_since(a), Duration::ZERO);
    }

    #[test]
    fn duration_since_measures_forward() {
        let earlier = Timestamp::from_nanos_since_epoch(1_000);
        let later = Timestamp::from_nanos_since_epoch(250_001_000);
        assert_eq!(later.duration_since(earlier), Duration::from_millis(250));
    }

    #[test]
    fn duration_since_saturates_when_earlier_is_later() {
        let earlier = Timestamp::from_nanos_since_epoch(1_000);
        let later = Timestamp::from_nanos_since_epoch(250_001_000);
        // Subtracting a later stamp from an earlier one saturates rather
        // than panicking.
        assert_eq!(earlier.duration_since(later), Duration::ZERO);
    }

    #[test]
    fn timestamp_serde_roundtrip() {
        let t = Timestamp::from_nanos_since_epoch(123_456_789);
        let json = serde_json::to_string(&t).expect("serialize");
        let back: Timestamp = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(t, back);
    }
}
