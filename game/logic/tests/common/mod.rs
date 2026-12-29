//! A live-style tick for the integration tests, which may use a dev-only
//! generator that game logic itself cannot reach.

// Each test binary compiles this module and uses a different part of it.
#![allow(dead_code)]

use fuiz::{
    fuiz::{common::SlideStateManager, config::SlideState},
    game::{Game, HostScreen, SlidePosition, State},
    tick::{Rng, Tick},
    time::Timestamp,
    watcher::Id,
};

/// The real clock and a fresh seed, like a server's live tick.
#[derive(Clone, Copy, Debug)]
pub struct SampledTick {
    now: Timestamp,
    seed: u64,
}

impl SampledTick {
    /// Reads the clock and draws a seed.
    pub fn sample() -> Self {
        Self::at(now(), fastrand::u64(..))
    }

    /// A tick with the given reading and seed, for a test that has to replay.
    pub fn at(now: Timestamp, seed: u64) -> Self {
        Self { now, seed }
    }
}

impl Tick for SampledTick {
    type Rng = SeededRng;

    fn now(self) -> Timestamp {
        self.now
    }

    fn rng(self) -> SeededRng {
        SeededRng(fastrand::Rng::with_seed(self.seed))
    }
}

/// A fresh random id, as a server would mint for a new connection.
pub fn new_id() -> Id {
    Id::from_rng(&mut SeededRng(fastrand::Rng::new()))
}

/// The generator a [`SampledTick`] hands out.
pub struct SeededRng(fastrand::Rng);

impl Rng for SeededRng {
    fn usize(&mut self, range: std::ops::Range<usize>) -> usize {
        self.0.usize(range)
    }

    fn fill(&mut self, bytes: &mut [u8]) {
        self.0.fill(bytes);
    }
}

/// The current wall-clock instant, read the way a server reads it.
#[allow(clippy::disallowed_methods)]
pub fn now() -> Timestamp {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Timestamp::from_nanos_since_epoch(u64::try_from(since_epoch.as_nanos()).unwrap_or(u64::MAX))
}

/// The screen a host looking at `game` names in its "Next".
pub fn host_screen(game: &Game) -> HostScreen {
    match &game.state {
        State::WaitingScreen | State::TeamDisplay => HostScreen::Lobby,
        State::Leaderboard(index) => HostScreen::Leaderboard { index: *index },
        State::Done => HostScreen::Summary,
        State::Slide(current) => {
            let index = current.index;
            HostScreen::Slide(match &current.state {
                SlideState::MultipleChoice(s) => SlidePosition::MultipleChoice {
                    index,
                    phase: s.state(),
                },
                SlideState::TypeAnswer(s) => SlidePosition::TypeAnswer {
                    index,
                    phase: s.state(),
                },
                SlideState::Order(s) => SlidePosition::Order {
                    index,
                    phase: s.state(),
                },
                SlideState::Slider(s) => SlidePosition::Slider {
                    index,
                    phase: s.state(),
                },
                SlideState::Scale(s) => SlidePosition::Scale {
                    index,
                    phase: s.state(),
                },
                SlideState::Poll(s) => SlidePosition::Poll {
                    index,
                    phase: s.state(),
                },
                SlideState::Pin(s) => SlidePosition::Pin {
                    index,
                    phase: s.state(),
                },
                SlideState::FreeText(s) => SlidePosition::FreeText {
                    index,
                    phase: s.state(),
                },
                SlideState::Brainstorm(s) => SlidePosition::Brainstorm {
                    index,
                    phase: s.state(),
                },
                SlideState::InfoSlide(s) => SlidePosition::InfoSlide {
                    index,
                    phase: s.state(),
                },
            })
        }
    }
}
