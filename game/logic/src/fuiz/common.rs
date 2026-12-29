//! Shared traits and common functionality for slide implementations
//!
//! This module contains traits and helper functions that are common across
//! different question types (multiple_choice, type_answer, order), reducing
//! code duplication and providing consistent behavior.

use std::{
    collections::{HashMap, hash_map::Keys},
    iter::Copied,
    time::Duration,
};

use itertools::Itertools;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};

use crate::tick::Tick;
use crate::{
    fuiz::config::{ScheduleMessageFn, SlideAction},
    leaderboard::Leaderboard,
    recap::{GivenAnswer, SlideRecap, Verdict},
    session::TunnelFinder,
    teams::TeamManager,
    time::Timestamp,
    watcher::{Id, ValueKind, Watchers},
};

/// A slide's phase enum. Each slide type owns its own `Phase`; common dispatch
/// is generic over this trait so the state machine isn't hard-coded.
///
/// `Default` yields the initial (pre-play) phase; [`Self::next`] returns the
/// successor phase in sequence, or `None` for a terminal phase (from which
/// the host's "Next" command advances to the next slide).
pub trait Phase: Copy + Eq + std::fmt::Debug + Default + Serialize + serde::de::DeserializeOwned + 'static {
    /// Next phase in sequence, or `None` if this is the terminal phase.
    fn next(self) -> Option<Self>;
}

/// Default duration of the slide-announcement intro when the config omits the
/// field. `Some` means auto-advance after this long; an explicit `null` in the
/// config maps to `None` (host-paced). Used as the `serde(default)` for each
/// slide type's `introduce_slide`, so it must return the field type
/// (`Option<Duration>`) even though it's always `Some`.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn default_introduce_slide() -> Option<Duration> {
    Some(Duration::from_secs(2))
}

/// Runtime state shared by every slide type: phase, timer, live-answered tally.
///
/// Embedded in each slide's `State` as `core: SlideCore<Self::Phase>` (with
/// `#[serde(flatten)]` to keep the wire format flat). Slide types implement
/// [`HasSlideCore`] to opt into the blanket impls of [`SlideStateManager`] /
/// [`SlideTimer`] and the defaulted `live_answered_count` accessors on
/// [`AnswerHandler`].
#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "serializable", derive(Serialize, Deserialize))]
#[cfg_attr(
    feature = "serializable",
    serde(bound(serialize = "P: Phase", deserialize = "P: Phase"))
)]
pub struct SlideCore<P: Phase> {
    /// Current phase of the slide presentation.
    pub state: P,
    /// Time when answers were first accepted, or `None` if not yet started.
    pub answer_start: Option<Timestamp>,
    /// Distinct live players who have answered. Maintained incrementally by
    /// [`AnswerHandler::record_answer_at`], [`AnswerHandler::mark_watcher_left`],
    /// and [`AnswerHandler::mark_watcher_returned`].
    #[cfg_attr(feature = "serializable", serde(default))]
    pub live_answered_count: usize,
}

impl<P: Phase> Default for SlideCore<P> {
    fn default() -> Self {
        Self {
            state: P::default(),
            answer_start: None,
            live_answered_count: 0,
        }
    }
}

/// Alarm payload used by every slide type to schedule a phase transition.
///
/// The outer [`crate::AlarmMessage`] discriminates which slide-type the
/// payload belongs to (and therefore which `Phase` type to decode).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProceedFromSlideIntoSlide<P> {
    /// Index of the slide being transitioned.
    pub index: usize,
    /// Target phase to transition into.
    pub to: P,
}

/// Accessor trait that lets each slide expose its [`SlideCore`] so the
/// state/timer/count traits get free blanket implementations.
pub trait HasSlideCore {
    /// The phase enum this slide uses.
    type Phase: Phase;
    /// Shared read access to the slide's runtime core.
    fn slide_core(&self) -> &SlideCore<Self::Phase>;
    /// Shared write access to the slide's runtime core.
    fn slide_core_mut(&mut self) -> &mut SlideCore<Self::Phase>;
}

/// Implements [`HasSlideCore`] for a slide whose runtime core lives in `self.core`.
///
/// The body is the same eleven lines of field access for every slide type, so
/// the macro keeps the one thing that varies, the phase enum, in plain sight.
macro_rules! impl_slide_core {
    ($state:ty, $phase:ty) => {
        impl $crate::fuiz::common::HasSlideCore for $state {
            type Phase = $phase;

            fn slide_core(&self) -> &$crate::fuiz::common::SlideCore<$phase> {
                &self.core
            }

            fn slide_core_mut(&mut self) -> &mut $crate::fuiz::common::SlideCore<$phase> {
                &mut self.core
            }
        }
    };
}

pub(crate) use impl_slide_core;

/// Trait for basic slide state management functionality
pub trait SlideStateManager: HasSlideCore {
    /// Get the current slide state
    fn state(&self) -> Self::Phase;

    /// Attempt to change state from one to another
    /// Returns true if successful, false if current state doesn't match expected
    fn change_state(&mut self, before: Self::Phase, after: Self::Phase) -> bool;
}

impl<T: HasSlideCore> SlideStateManager for T {
    fn state(&self) -> Self::Phase {
        self.slide_core().state
    }

    fn change_state(&mut self, before: Self::Phase, after: Self::Phase) -> bool {
        let core = self.slide_core_mut();
        if core.state == before {
            core.state = after;
            true
        } else {
            false
        }
    }
}

/// Trait for slide timer management
pub trait SlideTimer {
    /// Get the answer start time, or None if not started
    fn answer_start(&self) -> Option<Timestamp>;

    /// Set the answer start time, or None if not started
    fn set_answer_start(&mut self, time: Option<Timestamp>);

    /// Start the timer at the tick's instant. State-mutating, so the caller
    /// supplies the reading rather than the clock being read here.
    fn start_timer_at(&mut self, now: Timestamp) {
        self.set_answer_start(Some(now));
    }

    /// Get the timer start time, falling back to `now` if it never started.
    fn timer_at(&self, now: Timestamp) -> Timestamp {
        self.answer_start().unwrap_or(now)
    }

    /// Time between the timer starting and `now`, or zero if it never started.
    fn elapsed(&self, now: Timestamp) -> Duration {
        now.duration_since(self.timer_at(now))
    }
}

impl<T: HasSlideCore> SlideTimer for T {
    fn answer_start(&self) -> Option<Timestamp> {
        self.slide_core().answer_start
    }

    fn set_answer_start(&mut self, time: Option<Timestamp>) {
        self.slide_core_mut().answer_start = time;
    }
}

/// Calculate score based on timing - shared function used by all slide types
///
/// When `full_duration` is `None` (host-paced mode), full points are awarded
/// regardless of how long the player took to answer.
pub fn calculate_slide_score(
    full_duration: Option<Duration>,
    taken_duration: Duration,
    full_points_awarded: u64,
) -> u64 {
    match full_duration {
        Some(full) => {
            // An answer can beat a timer that fires late. It still earns the
            // half that the last moment is worth.
            let taken_duration = taken_duration.min(full);
            (full_points_awarded as f64 * (1. - (taken_duration.as_secs_f64() / full.as_secs_f64() / 2.))) as u64
        }
        None => full_points_awarded,
    }
}

/// Trait for slides that handle answers and scoring
pub trait AnswerHandler<AnswerType>: HasSlideCore {
    /// Get user answers with timestamps
    fn user_answers(&self) -> &FxHashMap<Id, (AnswerType, Timestamp)>;

    /// Get mutable access to user answers with timestamps
    fn user_answers_mut(&mut self) -> &mut FxHashMap<Id, (AnswerType, Timestamp)>;

    /// Number of distinct *live* players who have answered.
    ///
    /// Maintained incrementally by [`Self::record_answer_at`],
    /// [`Self::mark_watcher_left`], and [`Self::mark_watcher_returned`] so
    /// that "all answered" / "answered count" checks are O(1) instead of
    /// scanning the watcher set per answer.
    fn live_answered_count(&self) -> usize {
        self.slide_core().live_answered_count
    }

    /// Mutable handle to the live-answered counter.
    fn live_answered_count_mut(&mut self) -> &mut usize {
        &mut self.slide_core_mut().live_answered_count
    }

    /// Get the IDs of players who have answered
    fn ids_of_who_answered(&self) -> Copied<Keys<'_, Id, (AnswerType, Timestamp)>> {
        self.user_answers().keys().copied()
    }

    /// Pre-allocates answer-map buckets for an upcoming round.
    ///
    /// Call when the slide transitions into the answer-accepting state so the
    /// map's growth from 0 to live-player-count doesn't trigger rawtable
    /// rehashes on the answer hot path.
    fn reserve_for_players(&mut self, live_player_count: usize) {
        self.user_answers_mut().reserve(live_player_count);
    }

    /// Records a player's answer stamped at `now`.
    ///
    /// The stamp is what the slide is scored on, so it comes from the caller's
    /// tick rather than the clock: a replay has to reproduce the same score.
    ///
    /// Updates the live-answered counter when this is the first answer from
    /// `id` (so a player overwriting their own answer doesn't double-count).
    ///
    /// The same answer again keeps its first time: a page that lost its
    /// connection sends its answer once more, not knowing that it arrived.
    fn record_answer_at(&mut self, id: Id, answer: AnswerType, now: Timestamp)
    where
        AnswerType: PartialEq,
    {
        let transformed_answer = self.transform_answer(answer);
        if self
            .user_answers()
            .get(&id)
            .is_some_and(|(known, _)| *known == transformed_answer)
        {
            return;
        }
        let was_new = self.user_answers_mut().insert(id, (transformed_answer, now)).is_none();
        if was_new {
            *self.live_answered_count_mut() += 1;
        }
    }

    /// Records a player's answer stamped with the current time, for tests;
    /// message paths use [`Self::record_answer_at`].
    #[cfg(test)]
    fn record_answer(&mut self, id: Id, answer: AnswerType)
    where
        AnswerType: PartialEq,
    {
        self.record_answer_at(id, answer, crate::time::test_now());
    }

    /// Notify the slide that a watcher has gone offline.
    ///
    /// If the watcher had already answered, decrement the live-answered count
    /// (their answer stays in `user_answers` so it still scores at slide end).
    fn mark_watcher_left(&mut self, id: Id) {
        if self.user_answers().contains_key(&id) {
            let c = self.live_answered_count_mut();
            *c = c.saturating_sub(1);
        }
    }

    /// Notify the slide that a watcher has reconnected.
    ///
    /// If they had previously answered (and were de-counted by
    /// [`Self::mark_watcher_left`]), put them back in the live-answered tally.
    fn mark_watcher_returned(&mut self, id: Id) {
        if self.user_answers().contains_key(&id) {
            *self.live_answered_count_mut() += 1;
        }
    }

    /// Drop everything a player answered on this slide, once they have been
    /// removed from the game. Call [`Self::mark_watcher_left`] first if they
    /// were still live, so that the tally loses them too.
    fn forget_answer(&mut self, id: Id) {
        self.user_answers_mut().remove(&id);
    }

    /// Transforms the player's answer before recording it
    fn transform_answer(&self, answer: AnswerType) -> AnswerType {
        answer
    }

    /// Get the counts of each unique answer
    fn answer_counts(&self) -> HashMap<AnswerType, usize>
    where
        AnswerType: Clone + Eq + std::hash::Hash,
    {
        self.user_answers()
            .iter()
            .map(|(_, (answer, _))| answer.to_owned())
            .counts()
    }

    /// Get the count of correct answers
    fn correct_count(&self) -> usize {
        self.user_answers()
            .iter()
            .filter(|(_, (answer, _))| self.is_correct_answer(answer))
            .count()
    }

    /// Check if an answer is correct
    fn is_correct_answer(&self, answer: &AnswerType) -> bool;

    /// How this slide phrases one answer for the host's response list.
    ///
    /// Only the phrasing belongs to the slide: an index means nothing without
    /// the option it points at, so the walk over the answers is defaulted
    /// below rather than written out ten times.
    fn describe_answer(&self, answer: &AnswerType) -> String;

    /// Every answer on file, as display text against the id that gave it.
    /// Keyed by watcher id because the slide has no name table; the game does.
    fn player_answers(&self) -> Vec<(Id, String)> {
        self.user_answers()
            .iter()
            .map(|(id, (answer, _))| (*id, self.describe_answer(answer)))
            .collect()
    }

    /// What the slide asks, for the player's recap.
    fn question_text(&self) -> &str;

    /// One answer as the player's recap shows it, or `None` when words would
    /// mislead more than they tell.
    fn recap_answer(&self, answer: &AnswerType) -> Option<String> {
        Some(self.describe_answer(answer))
    }

    /// Whether answers on this slide are right or wrong. Opinion slides have
    /// nothing to be right about.
    fn is_graded(&self) -> bool {
        false
    }

    /// The right answer as display text for the player's recap, or `None` when
    /// the slide has no right answer that words can name.
    fn describe_correct_answer(&self) -> Option<String> {
        None
    }

    /// This slide as the recap keeps it once the slide is over. The game
    /// numbers it, since only the game knows which slides came before.
    fn recap(&self, index: usize) -> SlideRecap {
        let graded = self.is_graded();
        SlideRecap {
            index,
            number: 0,
            question: self.question_text().to_owned(),
            correct_answer: self.describe_correct_answer(),
            graded,
            answers: self
                .user_answers()
                .iter()
                .map(|(id, (answer, answered_at))| {
                    let multiplier = self.score_multiplier(answer);
                    let verdict = if !graded {
                        Verdict::Recorded
                    } else if multiplier >= 1.0 {
                        Verdict::Correct
                    } else if multiplier > 0.0 {
                        Verdict::Partial
                    } else {
                        Verdict::Incorrect
                    };
                    (
                        *id,
                        GivenAnswer {
                            answer: self.recap_answer(answer),
                            answered_at: *answered_at,
                            verdict,
                        },
                    )
                })
                .collect(),
        }
    }

    /// Returns a score multiplier for the given answer (0.0 to 1.0).
    /// Default implementation returns 1.0 for correct, 0.0 for incorrect.
    fn score_multiplier(&self, answer: &AnswerType) -> f64 {
        if self.is_correct_answer(answer) { 1.0 } else { 0.0 }
    }

    /// Get the maximum points for this slide
    fn max_points(&self) -> u64;

    /// Get the time limit for answers, or `None` for host-paced (no timer)
    fn time_limit(&self) -> Option<Duration>;

    /// Wrap `count` in this slide-type's `AnswersCount` variant of the
    /// outer [`crate::UpdateMessage`] enum. Each impl is a one-liner,
    /// `UpdateMessage::AnswersCount(count).into()`, and the trait machinery
    /// handles the fan-out.
    fn answers_count_message(count: usize) -> crate::UpdateMessage<'static>;

    /// Transition the slide into `AnswersResults` state and announce results.
    fn send_answers_results<F: TunnelFinder>(&mut self, watchers: &Watchers, tunnel_finder: F);

    /// Send the per-slide `AnswersCount` tick to the host using
    /// [`Self::answers_count_message`] for the per-type message construction.
    fn send_answers_count<F: TunnelFinder>(&self, count: usize, watchers: &Watchers, tunnel_finder: F)
    where
        Self: Sized,
    {
        watchers.announce_specific(ValueKind::Host, &Self::answers_count_message(count), tunnel_finder);
    }

    /// Default flow run after a player answer has been recorded: if everyone
    /// has now answered, finalize the slide; otherwise emit a throttled
    /// `AnswersCount` tick to the host.
    fn handle_post_answer<F: TunnelFinder>(&mut self, watchers: &Watchers, tunnel_finder: F)
    where
        Self: Sized,
    {
        if all_players_answered(self, watchers) {
            self.send_answers_results(watchers, tunnel_finder);
        } else {
            let count = get_answered_count(self);
            if should_announce_answered_count(count) {
                self.send_answers_count(count, watchers, tunnel_finder);
            }
        }
    }
}

/// Helper function to add scores to leaderboard (common across all slide types)
///
/// Walks every recorded answer once and folds it into a per-leaderboard-id map
/// keeping the earliest-instant winner per group (team, or player when there
/// are no teams). The grouping map is an explicit `FxHashMap` rather than an
/// `itertools::into_grouping_map_by`, whose internal `HashMap` would hash with
/// the default SipHash and cost ~5% of full-game CPU at 4000 players.
pub(crate) fn add_scores_to_leaderboard<F: TunnelFinder, AnswerType: Clone, A: AnswerHandler<AnswerType>>(
    slide: &A,
    leaderboard: &mut Leaderboard,
    watchers: &Watchers,
    team_manager: Option<&TeamManager<crate::names::NameStyle>>,
    now: Timestamp,
    tunnel_finder: F,
) {
    let starting_instant = slide.timer_at(now);

    let leaderboard_id = |player_id: Id| match &team_manager {
        Some(tm) => tm.get_team(player_id).unwrap_or(player_id),
        None => player_id,
    };

    // Pre-size to the answerer count: there's at most one map entry per
    // distinct group, and the answer set bounds that. Avoids 0-to-N rawtable
    // rehashes, which would cost ~3% of full_game at 4000 players.
    let mut earliest_per_group: FxHashMap<Id, (u64, (Timestamp, Id))> =
        FxHashMap::with_capacity_and_hasher(slide.user_answers().len(), FxBuildHasher);
    for (id, (answer, instant)) in slide.user_answers() {
        let multiplier = slide.score_multiplier(answer);
        let time_score = calculate_slide_score(
            slide.time_limit(),
            instant.duration_since(starting_instant),
            slide.max_points(),
        );
        let score = (time_score as f64 * multiplier) as u64;
        // Teammates may well answer in the same instant: the worker's clock
        // stands still between messages. The recap breaks that tie by id too.
        let turn = (*instant, *id);
        let key = leaderboard_id(*id);
        earliest_per_group
            .entry(key)
            .and_modify(|(existing_score, existing_turn)| {
                if turn < *existing_turn {
                    *existing_score = score;
                    *existing_turn = turn;
                }
            })
            .or_insert((score, turn));
    }

    let mut scores: Vec<(Id, u64)> = earliest_per_group
        .iter()
        .map(|(id, (score, _))| (*id, *score))
        .collect();

    let all_ids = match &team_manager {
        Some(team_manager) => team_manager.all_ids(),
        None => watchers
            .specific_iter(ValueKind::Player, tunnel_finder)
            .map(|(id, _, _)| id)
            .collect_vec(),
    };
    for id in all_ids {
        if !earliest_per_group.contains_key(&id) {
            scores.push((id, 0));
        }
    }

    leaderboard.add_scores(&scores);
}

/// True when every currently-live player has answered.
///
/// O(1): reads counters maintained by the slide and the watcher map. Relies
/// on `reverse_mapping[Player]` reflecting only live watchers (see
/// [`Watchers::watcher_left`](crate::watcher::Watchers::watcher_left) and
/// [`Watchers::watcher_returned`](crate::watcher::Watchers::watcher_returned)).
pub fn all_players_answered<AnswerType, A: AnswerHandler<AnswerType>>(slide: &A, watchers: &Watchers) -> bool {
    let live_players = watchers.specific_count(ValueKind::Player);
    live_players > 0 && slide.live_answered_count() >= live_players
}

/// Number of live players who have answered. O(1).
pub fn get_answered_count<AnswerType, A: AnswerHandler<AnswerType>>(slide: &A) -> usize {
    slide.live_answered_count()
}

/// True when the host should receive an `AnswersCount` tick for this `count`.
///
/// Logarithmic throttle: keeps ~5 bits of precision in `count`, so the host
/// sees every answer up to 31 and then progressively coarser updates (step ~
/// 3-6% of current value). For a 4000-player lobby this drops ~4000 ticks per
/// slide to ~144 without losing perceptual smoothness on the progress bar.
pub fn should_announce_answered_count(count: usize) -> bool {
    const SIGNIFICANT_BITS: u32 = 5;
    count.leading_zeros() + count.trailing_zeros() >= usize::BITS - SIGNIFICANT_BITS
}

/// Phase-driven slide lifecycle. Each slide impls `enter_phase` (side
/// effects when arriving at a phase: announce, schedule next alarm, etc.);
/// the defaulted methods then provide host-next and alarm dispatch by
/// walking [`Phase::next`].
///
/// The generic `enter_phase` signature is the union of every slide's needs
/// (e.g. `team_manager` is only consumed by [`crate::fuiz::multiple_choice`]
/// but appears here so the trait is uniform). Slides that don't need a
/// parameter just bind it as `_`.
pub(crate) trait PhasedSlide<AnswerType: Clone>: AnswerHandler<AnswerType> + SlideStateManager + Sized {
    /// Enter `phase`: change state, announce the per-phase payload, and
    /// schedule the alarm for the *next* phase if applicable.
    ///
    /// If the current state doesn't match the phase's expected predecessor
    /// (i.e. `change_state` would fail), implementations must short-circuit
    /// and do nothing, which preserves idempotence under racing alarms /
    /// host-next clicks.
    fn enter_phase<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        phase: Self::Phase,
        team_manager: Option<&TeamManager<crate::names::NameStyle>>,
        watchers: &Watchers,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        index: usize,
        count: usize,
    );

    /// Default host-next: walks to the next phase, or scores and advances
    /// the slide when the current phase is terminal.
    fn default_receive_host_next<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        leaderboard: &mut Leaderboard,
        watchers: &Watchers,
        team_manager: Option<&TeamManager<crate::names::NameStyle>>,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        index: usize,
        count: usize,
    ) -> SlideAction<S> {
        if let Some(next) = self.state().next() {
            self.enter_phase(
                next,
                team_manager,
                watchers,
                schedule_message,
                tick,
                tunnel_finder,
                index,
                count,
            );
            SlideAction::Stay
        } else {
            add_scores_to_leaderboard(self, leaderboard, watchers, team_manager, tick.now(), &tunnel_finder);
            SlideAction::Next { schedule_message }
        }
    }

    /// Default alarm handler: just enters the target phase. Stays on the
    /// slide; alarms never auto-advance past the terminal phase.
    fn default_receive_alarm<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        phase: Self::Phase,
        team_manager: Option<&TeamManager<crate::names::NameStyle>>,
        watchers: &Watchers,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        index: usize,
        count: usize,
    ) -> SlideAction<S> {
        self.enter_phase(
            phase,
            team_manager,
            watchers,
            schedule_message,
            tick,
            tunnel_finder,
            index,
            count,
        );
        SlideAction::Stay
    }
}

/// Common interface for all question types to handle incoming messages
///
/// This trait abstracts the message handling logic that is common across
/// all question types, allowing for uniform treatment of different slide types.
pub(crate) trait QuestionReceiveMessage {
    /// Handle host "Next" command
    ///
    /// This method processes the host's request to advance to the next phase
    /// or complete the slide.
    ///
    /// # Arguments
    ///
    /// * `leaderboard` - Mutable reference to the game leaderboard
    /// * `watchers` - Connection manager for all participants
    /// * `team_manager` - Optional team manager for team-based games
    /// * `schedule_message` - Function to schedule delayed messages for timing
    /// * `tunnel_finder` - Function to find communication tunnels for participants
    /// * `index` - Current slide index in the game
    /// * `count` - Total number of slides in the game
    ///
    /// # Returns
    ///
    /// A `SlideAction` indicating whether to stay on the current slide or advance
    ///
    /// # Type Parameters
    ///
    /// * `T` - Type implementing the Tunnel trait for participant communication
    /// * `F` - Function type for finding tunnels by participant ID
    /// * `S` - Function type for scheduling alarm messages
    fn receive_host_next<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        leaderboard: &mut Leaderboard,
        watchers: &Watchers,
        team_manager: Option<&TeamManager<crate::names::NameStyle>>,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        index: usize,
        count: usize,
    ) -> SlideAction<S>;

    /// Handle player messages
    ///
    /// This method processes player-specific messages like answer submissions
    /// and other player interactions.
    ///
    /// # Arguments
    ///
    /// * `watcher_id` - ID of the player sending the message
    /// * `message` - The player message to process
    /// * `watchers` - Connection manager for all participants
    /// * `tunnel_finder` - Function to find communication tunnels for participants
    ///
    /// # Type Parameters
    ///
    /// * `T` - Type implementing the Tunnel trait for participant communication
    /// * `F` - Function type for finding tunnels by participant ID
    fn receive_player_message<F: TunnelFinder>(
        &mut self,
        watcher_id: Id,
        message: crate::game::IncomingPlayerMessage,
        watchers: &Watchers,
        tick: impl Tick,
        tunnel_finder: F,
    );

    /// Combined message handler that delegates to specific handlers
    ///
    /// This method provides a unified interface for handling both host and player
    /// messages by delegating to the appropriate specific handler method.
    ///
    /// # Arguments
    ///
    /// * `watcher_id` - ID of the participant sending the message
    /// * `message` - The incoming message to process
    /// * `leaderboard` - Mutable reference to the game leaderboard
    /// * `watchers` - Connection manager for all participants
    /// * `team_manager` - Optional team manager for team-based games
    /// * `schedule_message` - Function to schedule delayed messages for timing
    /// * `tunnel_finder` - Function to find communication tunnels for participants
    /// * `index` - Current slide index in the game
    /// * `count` - Total number of slides in the game
    ///
    /// # Returns
    ///
    /// A `SlideAction` indicating whether to stay on the current slide or advance
    ///
    /// # Type Parameters
    ///
    /// * `T` - Type implementing the Tunnel trait for participant communication
    /// * `F` - Function type for finding tunnels by participant ID
    /// * `S` - Function type for scheduling alarm messages
    fn receive_message<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        watcher_id: Id,
        message: crate::game::IncomingMessage,
        leaderboard: &mut Leaderboard,
        watchers: &Watchers,
        team_manager: Option<&TeamManager<crate::names::NameStyle>>,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        index: usize,
        count: usize,
    ) -> SlideAction<S> {
        match message {
            crate::game::IncomingMessage::Host(crate::game::IncomingHostMessage::Next(_)) => self.receive_host_next(
                leaderboard,
                watchers,
                team_manager,
                schedule_message,
                tick,
                tunnel_finder,
                index,
                count,
            ),
            crate::game::IncomingMessage::Player(player_message) => {
                self.receive_player_message(watcher_id, player_message, watchers, tick, tunnel_finder);
                SlideAction::Stay
            }
            crate::game::IncomingMessage::Host(
                crate::game::IncomingHostMessage::Index(_)
                | crate::game::IncomingHostMessage::Lock(_)
                | crate::game::IncomingHostMessage::AutoAdvance(_)
                | crate::game::IncomingHostMessage::Kick(_)
                | crate::game::IncomingHostMessage::RequestResponses
                | crate::game::IncomingHostMessage::RequestTeamRosters
                | crate::game::IncomingHostMessage::End,
            )
            | crate::game::IncomingMessage::Ghost(_)
            | crate::game::IncomingMessage::Unassigned(_) => SlideAction::Stay,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::watcher::{PlayerValue, Value, Watchers};

    /// Phase enum used only by the in-module unit tests.
    #[derive(Copy, Clone, Eq, PartialEq, Debug, Default, Serialize, Deserialize)]
    enum MockPhase {
        #[default]
        Unstarted,
        Done,
    }

    impl Phase for MockPhase {
        fn next(self) -> Option<Self> {
            match self {
                Self::Unstarted => Some(Self::Done),
                Self::Done => None,
            }
        }
    }

    /// Minimal `AnswerHandler` for exercising the trait's defaulted methods.
    /// Uses `bool` as the answer type: `true` = correct, `false` = incorrect.
    /// `Cell` fields capture trait-method dispatch so `handle_post_answer` can
    /// be tested without a real `Watchers` fan-out.
    struct MockSlide {
        answers: FxHashMap<Id, (bool, Timestamp)>,
        core: SlideCore<MockPhase>,
        time_limit: Option<Duration>,
        max_points: u64,
        last_count_tick: Cell<Option<usize>>,
        results_sent: Cell<bool>,
    }

    impl MockSlide {
        fn new() -> Self {
            Self {
                answers: FxHashMap::default(),
                core: SlideCore::default(),
                time_limit: Some(Duration::from_secs(10)),
                max_points: 1000,
                last_count_tick: Cell::new(None),
                results_sent: Cell::new(false),
            }
        }
    }

    impl HasSlideCore for MockSlide {
        type Phase = MockPhase;
        fn slide_core(&self) -> &SlideCore<MockPhase> {
            &self.core
        }
        fn slide_core_mut(&mut self) -> &mut SlideCore<MockPhase> {
            &mut self.core
        }
    }

    impl AnswerHandler<bool> for MockSlide {
        fn user_answers(&self) -> &FxHashMap<Id, (bool, Timestamp)> {
            &self.answers
        }
        fn user_answers_mut(&mut self) -> &mut FxHashMap<Id, (bool, Timestamp)> {
            &mut self.answers
        }
        fn is_correct_answer(&self, answer: &bool) -> bool {
            *answer
        }
        fn describe_answer(&self, answer: &bool) -> String {
            answer.to_string()
        }
        fn question_text(&self) -> &'static str {
            "Mock question"
        }
        fn max_points(&self) -> u64 {
            self.max_points
        }
        fn time_limit(&self) -> Option<Duration> {
            self.time_limit
        }
        fn answers_count_message(_count: usize) -> crate::UpdateMessage<'static> {
            // Unit-test shim: pick any existing variant so the type checks;
            // the test asserts on the dispatcher via `send_answers_count`
            // override below, not by inspecting the constructed message.
            crate::UpdateMessage::Game(crate::game::UpdateMessage::IdAssign(Id::new()))
        }
        fn send_answers_count<F: TunnelFinder>(&self, count: usize, _watchers: &Watchers, _tunnel_finder: F) {
            self.last_count_tick.set(Some(count));
        }
        fn send_answers_results<F: TunnelFinder>(&mut self, _watchers: &Watchers, _tunnel_finder: F) {
            self.results_sent.set(true);
        }
    }

    // ---------- should_announce_answered_count ----------

    #[test]
    fn small_counts_under_threshold_always_send() {
        for count in 0..32 {
            assert!(
                should_announce_answered_count(count),
                "count {count} should send (below 2^5 shortcut)"
            );
        }
    }

    #[test]
    fn boundary_between_bands_sends_or_skips_as_expected() {
        // Band 32..63 -> step 2 (send on even).
        assert!(should_announce_answered_count(32));
        assert!(!should_announce_answered_count(33));
        assert!(should_announce_answered_count(34));
        assert!(!should_announce_answered_count(63));
        // Band 64..127 -> step 4.
        assert!(should_announce_answered_count(64));
        assert!(!should_announce_answered_count(65));
        assert!(!should_announce_answered_count(66));
        assert!(should_announce_answered_count(68));
        // Band 128..255 -> step 8.
        assert!(should_announce_answered_count(128));
        assert!(!should_announce_answered_count(129));
        assert!(should_announce_answered_count(136));
        assert!(!should_announce_answered_count(132));
    }

    #[test]
    fn larger_counts_follow_log_pattern() {
        // Band 1024..2047 -> step 64.
        assert!(should_announce_answered_count(1024));
        assert!(should_announce_answered_count(1088)); // 1024 + 64
        assert!(!should_announce_answered_count(1065));
        // Band 2048..4095 -> step 128.
        assert!(should_announce_answered_count(2048));
        assert!(should_announce_answered_count(2176)); // 2048 + 128
        assert!(!should_announce_answered_count(2050));
    }

    #[test]
    fn send_count_matches_log_total() {
        // For values 0..4096 the predicate should fire roughly log-many times.
        // Exact count: 32 (band 0..31) + 16 per band x 7 bands = 144.
        let sent: usize = (0..4096).filter(|&n| should_announce_answered_count(n)).count();
        assert_eq!(sent, 144);
    }

    // ---------- calculate_slide_score ----------

    #[test]
    fn score_is_full_in_host_paced_mode() {
        assert_eq!(calculate_slide_score(None, Duration::ZERO, 1000), 1000);
        assert_eq!(
            calculate_slide_score(None, Duration::from_mins(1), 1000),
            1000,
            "host-paced mode ignores how long the player took"
        );
    }

    #[test]
    fn instant_answer_earns_full_points() {
        let limit = Some(Duration::from_secs(10));
        assert_eq!(calculate_slide_score(limit, Duration::ZERO, 1000), 1000);
    }

    #[test]
    fn half_time_answer_earns_three_quarter_points() {
        // formula: pts * (1 - taken/full/2) -> 1 - 0.5/2 = 0.75
        let limit = Some(Duration::from_secs(10));
        assert_eq!(calculate_slide_score(limit, Duration::from_secs(5), 1000), 750);
    }

    #[test]
    fn end_of_window_answer_earns_half_points() {
        // 1 - 1.0/2 = 0.5
        let limit = Some(Duration::from_secs(10));
        assert_eq!(calculate_slide_score(limit, Duration::from_secs(10), 1000), 500);
    }

    // ---------- AnswerHandler default methods ----------

    #[test]
    fn record_answer_increments_live_count_only_on_first_submission() {
        let mut slide = MockSlide::new();
        let id = Id::new();

        slide.record_answer(id, true);
        assert_eq!(slide.live_answered_count(), 1);
        assert!(slide.user_answers().contains_key(&id));

        // Second answer from the same player must not double-count.
        slide.record_answer(id, false);
        assert_eq!(slide.live_answered_count(), 1, "overwrite should not bump counter");
        assert_eq!(slide.user_answers().get(&id).map(|(a, _)| *a), Some(false));
    }

    #[test]
    fn mark_watcher_left_decrements_only_for_answered_players() {
        let mut slide = MockSlide::new();
        let answered = Id::new();
        let absent = Id::new();

        slide.record_answer(answered, true);
        assert_eq!(slide.live_answered_count(), 1);

        // Leaving without having answered is a no-op.
        slide.mark_watcher_left(absent);
        assert_eq!(slide.live_answered_count(), 1);

        // Leaving after answering decrements.
        slide.mark_watcher_left(answered);
        assert_eq!(slide.live_answered_count(), 0);

        // Saturating: another leave doesn't underflow.
        slide.mark_watcher_left(answered);
        assert_eq!(slide.live_answered_count(), 0);
    }

    #[test]
    fn mark_watcher_returned_only_credits_back_if_answer_is_on_file() {
        let mut slide = MockSlide::new();
        let answered = Id::new();
        let absent = Id::new();

        slide.record_answer(answered, true);
        slide.mark_watcher_left(answered);
        assert_eq!(slide.live_answered_count(), 0);

        // Returning a player who had answered restores the count.
        slide.mark_watcher_returned(answered);
        assert_eq!(slide.live_answered_count(), 1);

        // Returning a player who never answered is a no-op.
        slide.mark_watcher_returned(absent);
        assert_eq!(slide.live_answered_count(), 1);
    }

    #[test]
    fn correct_count_filters_via_is_correct_answer() {
        let mut slide = MockSlide::new();
        slide.record_answer(Id::new(), true);
        slide.record_answer(Id::new(), false);
        slide.record_answer(Id::new(), true);
        slide.record_answer(Id::new(), false);

        assert_eq!(slide.correct_count(), 2);
    }

    #[test]
    fn answer_counts_groups_by_answer_value() {
        let mut slide = MockSlide::new();
        slide.record_answer(Id::new(), true);
        slide.record_answer(Id::new(), true);
        slide.record_answer(Id::new(), true);
        slide.record_answer(Id::new(), false);

        let counts = slide.answer_counts();
        assert_eq!(counts.get(&true).copied(), Some(3));
        assert_eq!(counts.get(&false).copied(), Some(1));
    }

    #[test]
    fn ids_of_who_answered_returns_exactly_the_submitters() {
        let mut slide = MockSlide::new();
        let a = Id::new();
        let b = Id::new();

        slide.record_answer(a, true);
        slide.record_answer(b, false);

        let mut ids: Vec<_> = slide.ids_of_who_answered().collect();
        ids.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(ids, want);
    }

    #[test]
    fn score_multiplier_defaults_to_binary_correctness() {
        let slide = MockSlide::new();
        assert!((slide.score_multiplier(&true) - 1.0).abs() < f64::EPSILON);
        assert!((slide.score_multiplier(&false) - 0.0).abs() < f64::EPSILON);
    }

    // ---------- all_players_answered / get_answered_count ----------

    fn populate_watchers(count: usize) -> Watchers {
        let mut watchers = Watchers::new(count.max(1));
        for _ in 0..count {
            watchers
                .add_watcher(Id::new(), Value::Player(PlayerValue::Individual))
                .expect("under capacity");
        }
        watchers
    }

    #[test]
    fn all_players_answered_is_false_with_no_players() {
        let slide = MockSlide::new();
        let watchers = Watchers::new(10);
        assert!(!all_players_answered(&slide, &watchers));
    }

    #[test]
    fn all_players_answered_is_false_when_some_havent_submitted() {
        let mut slide = MockSlide::new();
        let watchers = populate_watchers(3);

        slide.record_answer(Id::new(), true); // not in watchers, just increments counter
        slide.record_answer(Id::new(), true);

        assert!(!all_players_answered(&slide, &watchers));
    }

    #[test]
    fn all_players_answered_is_true_once_count_meets_live_player_total() {
        let mut slide = MockSlide::new();
        let watchers = populate_watchers(3);

        for _ in 0..3 {
            slide.record_answer(Id::new(), true);
        }

        assert!(all_players_answered(&slide, &watchers));
    }

    #[test]
    fn get_answered_count_mirrors_live_answered_count() {
        let mut slide = MockSlide::new();
        assert_eq!(get_answered_count(&slide), 0);

        slide.record_answer(Id::new(), true);
        slide.record_answer(Id::new(), false);
        assert_eq!(get_answered_count(&slide), 2);
    }

    // ---------- handle_post_answer (the consolidated post-answer flow) ----------

    fn noop_tunnel_finder() -> impl Fn(Id) -> Option<NoopTunnel> + Copy {
        |_| None
    }

    #[derive(Clone, Default)]
    struct NoopTunnel;
    impl crate::session::Tunnel for NoopTunnel {
        fn send_message(&self, _message: &crate::UpdateMessage) {}
        fn send_state(&self, _state: &crate::SyncMessage) {}
        fn close(self) {}
    }

    #[test]
    fn handle_post_answer_finalizes_when_all_have_answered() {
        let mut slide = MockSlide::new();
        let watchers = populate_watchers(3);

        for _ in 0..3 {
            slide.record_answer(Id::new(), true);
        }

        slide.handle_post_answer(&watchers, noop_tunnel_finder());

        assert!(slide.results_sent.get(), "results should fire when everyone answered");
        assert_eq!(
            slide.last_count_tick.get(),
            None,
            "count tick must not fire on completion"
        );
    }

    #[test]
    fn handle_post_answer_ticks_on_throttle_boundary() {
        let mut slide = MockSlide::new();
        let watchers = populate_watchers(100);

        // Drive the live-answered count to 32, the first boundary above the
        // small-value shortcut, so the throttle should fire here.
        slide.core.live_answered_count = 32;

        slide.handle_post_answer(&watchers, noop_tunnel_finder());

        assert!(!slide.results_sent.get());
        assert_eq!(slide.last_count_tick.get(), Some(32));
    }

    #[test]
    fn handle_post_answer_skips_tick_between_boundaries() {
        let mut slide = MockSlide::new();
        let watchers = populate_watchers(100);

        // 33 falls inside the 32..63 band (step 2) but isn't a multiple of 2.
        slide.core.live_answered_count = 33;

        slide.handle_post_answer(&watchers, noop_tunnel_finder());

        assert!(!slide.results_sent.get());
        assert_eq!(slide.last_count_tick.get(), None, "33 is between throttle ticks");
    }
}
