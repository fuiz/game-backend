//! Type answer (free text) question implementation
//!
//! This module implements the type answer question type for Fuiz games.
//! Type answer questions present a question and allow players to submit
//! free text responses. The system supports multiple acceptable answers
//! and uses fuzzy matching to determine correctness.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use crate::tick::Tick;
use crate::time::Timestamp;
use garde::Validate;
use itertools::Itertools;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_with::DurationMilliSeconds;
use unicode_normalization::UnicodeNormalization;

use crate::{
    fuiz::config::{ScheduleMessageFn, SlideAction},
    leaderboard::Leaderboard,
    session::TunnelFinder,
    teams::TeamManager,
    text::{plain, tidy_dashes},
    watcher::{Id, ValueKind, Watchers},
};

use super::{
    super::game::IncomingPlayerMessage,
    common::{
        ANSWER_GRACE, AnswerHandler, PhasedSlide, ProceedFromSlideIntoSlide, QuestionReceiveMessage, SlideCore,
        SlideStateManager, SlideTimer, get_answered_count, impl_slide_core,
    },
    media::Media,
};

/// Lifecycle phases for a type-answer slide.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum Phase {
    /// Initial state before the slide has started.
    #[default]
    Unstarted,
    /// Displaying the question without accepting answers.
    Question,
    /// Accepting answers from players.
    Answers,
    /// Displaying results with correct answers and statistics.
    AnswersResults,
}

impl super::common::Phase for Phase {
    fn next(self) -> Option<Self> {
        match self {
            Self::Unstarted => Some(Self::Question),
            Self::Question => Some(Self::Answers),
            Self::Answers => Some(Self::AnswersResults),
            Self::AnswersResults => None,
        }
    }
}

/// Configuration for a type answer slide
///
/// Contains all the settings and content for a single type answer question,
/// including the question text, media, timing, and acceptable answers.
#[derive(Debug, Clone, Serialize, serde::Deserialize, Validate)]
#[garde(context(crate::settings::Settings as ctx))]
pub struct SlideConfig {
    /// The question title, represents what's being asked
    #[garde(length(chars, min = ctx.question.min_title_length, max = ctx.question.max_title_length))]
    title: String,
    /// Accompanying media
    #[garde(dive)]
    media: Option<Media>,
    /// Why the right answer is right, shown with the results. It is only ever
    /// sent along with them, so a player can't read it early.
    #[garde(length(chars, max = ctx.question.max_explanation_length))]
    #[serde(default)]
    explanation: Option<String>,
    /// Duration of the slide-announcement intro shown before the question: an
    /// animation naming the question type and its scoring. Absent means a
    /// default duration; `null` is host-paced (skip manually); a value auto-advances
    /// after it. The host can always skip early.
    #[garde(custom(|val, ctx: &crate::settings::Settings| ctx.question.validate_introduce_slide(val)))]
    #[serde(
        default = "crate::fuiz::common::default_introduce_slide",
        with = "serde_with::As::<Option<DurationMilliSeconds<u64>>>"
    )]
    introduce_slide: Option<Duration>,
    /// Time before the answers are displayed.
    /// `None` means host-paced: the host must manually advance.
    #[garde(custom(|val, ctx: &crate::settings::Settings| ctx.question.validate_introduce_question(val)))]
    #[serde(default, with = "serde_with::As::<Option<DurationMilliSeconds<u64>>>")]
    introduce_question: Option<Duration>,
    /// Time where players can answer the question.
    /// `None` means host-paced: no timer, host advances manually.
    #[garde(custom(|val, ctx: &crate::settings::Settings| ctx.question.validate_time_limit(val)))]
    #[serde(default, with = "serde_with::As::<Option<DurationMilliSeconds<u64>>>")]
    time_limit: Option<Duration>,
    /// Maximum number of points awarded the question, decreases linearly to half the amount by the end of the slide
    #[garde(skip)]
    points_awarded: u64,
    /// List of acceptable text answers for this question
    #[garde(length(max = ctx.type_answer.max_answer_count),
        inner(length(chars, max = ctx.answer_text.max_length))
    )]
    answers: Vec<String>,
    /// Whether answer matching should be case-sensitive
    #[garde(skip)]
    #[serde(default)]
    case_sensitive: bool,
}

/// Runtime state for a type answer slide
///
/// Tracks the current state of the slide including player answers,
/// timing information, and the current phase of the question.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serializable", derive(Serialize, serde::Deserialize))]
pub struct State {
    /// The configuration this state was created from
    config: SlideConfig,

    // Runtime State
    /// Player text answers with submission timestamps
    user_answers: FxHashMap<Id, (String, Timestamp)>,
    /// Shared runtime core: slide phase, answer-start timestamp, live-answered tally.
    #[cfg_attr(feature = "serializable", serde(flatten))]
    core: SlideCore<Phase>,
    /// The set of cleaned player answers
    cleaned_answers: HashSet<String>,
}

impl SlideConfig {
    /// Creates a new runtime state from this configuration
    ///
    /// This method initializes a fresh state for gameplay, setting up
    /// empty answer tracking and the initial unstarted phase.
    ///
    /// # Returns
    ///
    /// A new `State` ready for gameplay
    pub fn to_state(&self) -> State {
        State {
            config: self.clone(),
            user_answers: HashMap::default(),
            core: SlideCore::default(),
            cleaned_answers: self
                .answers
                .iter()
                .map(|a| clean_answer(a, self.case_sensitive))
                // A line the host left blank is no answer to get right.
                .filter(|a| !a.is_empty())
                .collect(),
        }
    }
}

/// Messages sent to the listeners to update their pre-existing state with the slide state
#[derive(Debug, Serialize, Clone)]
pub enum UpdateMessage<'a> {
    /// Announces the upcoming question's type and scoring before the question
    /// itself is shown (the `Unstarted` phase). Players see an intro animation.
    SlideAnnouncement {
        /// Index of the current slide (0-based)
        index: usize,
        /// Total number of slides in the game
        count: usize,
        /// Maximum points awarded for a correct answer
        points_awarded: u64,
        /// Duration of the intro before the question is shown, or `None` for
        /// host-paced (the host must advance manually)
        #[serde(with = "serde_with::As::<Option<DurationMilliSeconds<u64>>>")]
        duration: Option<Duration>,
    },
    /// Announcement of the question without its answers
    QuestionAnnouncement {
        /// Index of the slide (0-indexing)
        index: usize,
        /// Total count of slides
        count: usize,
        /// Question text (i.e. what's being asked)
        question: &'a str,
        /// Accompanying media
        media: Option<&'a Media>,
        /// Time before answers will be released, or `None` for host-paced
        #[serde(with = "serde_with::As::<Option<DurationMilliSeconds<u64>>>")]
        duration: Option<Duration>,
        /// Accept answers from players
        accept_answers: bool,
    },
    /// (HOST ONLY): Number of players who answered the question
    AnswersCount(usize),
    /// Results of the game including correct answers and statistics of how many they got chosen
    AnswersResults {
        /// Correct answers
        answers: Vec<String>,
        /// Statistics of how many times each answer was chosen
        results: Vec<(&'a str, usize)>,
        /// Case-sensitive check for answers
        case_sensitive: bool,
        /// Why the right answer is right, absent when the host wrote nothing
        #[serde(skip_serializing_if = "Option::is_none")]
        explanation: Option<&'a str>,
    },
}

/// Scheduled phase-transition alarm for type-answer slides.
pub type AlarmMessage = ProceedFromSlideIntoSlide<Phase>;

/// Messages sent to the listeners who lack preexisting state to synchronize their state.
///
/// See [`UpdateMessage`] for explaination of these fields.
#[derive(Debug, Serialize, Clone)]
pub enum SyncMessage<'a> {
    /// Synchronizes the slide-announcement intro phase (`Unstarted`)
    SlideAnnouncement {
        /// Index of the current slide
        index: usize,
        /// Total number of slides in the game
        count: usize,
        /// Maximum points awarded for a correct answer
        points_awarded: u64,
        /// Duration of the intro before the question is shown, or `None` for
        /// host-paced
        #[serde(with = "serde_with::As::<Option<DurationMilliSeconds<u64>>>")]
        duration: Option<Duration>,
    },
    /// Announcement of the question without its answers
    QuestionAnnouncement {
        /// Index of the current slide
        index: usize,
        /// Total number of slides in the game
        count: usize,
        /// The question text being asked
        question: &'a str,
        /// Optional media content accompanying the question
        media: Option<&'a Media>,
        /// Remaining time for the question to be displayed without its answers, or `None` for host-paced
        #[serde(with = "serde_with::As::<Option<DurationMilliSeconds<u64>>>")]
        duration: Option<Duration>,
        /// Whether to accept text answers from players
        accept_answers: bool,
        /// Number of players who have answered so far, once answers are open
        #[serde(skip_serializing_if = "Option::is_none")]
        answered_count: Option<usize>,
    },
    /// Results of the game including correct answers and statistics of how many they got chosen
    AnswersResults {
        /// Index of the current slide
        index: usize,
        /// Total number of slides in the game
        count: usize,
        /// The question text that was asked
        question: &'a str,
        /// Optional media content that accompanied the question
        media: Option<&'a Media>,
        /// Correct answers for this question
        answers: Vec<String>,
        /// Statistics of player submissions: (answer_text, count)
        results: Vec<(&'a str, usize)>,
        /// Whether the answer matching was case-sensitive
        case_sensitive: bool,
        /// Why the right answer is right, absent when the host wrote nothing
        #[serde(skip_serializing_if = "Option::is_none")]
        explanation: Option<&'a str>,
    },
}

/// Characters kept of a player's answer, unless an accepted answer is longer.
const MAX_ANSWER_LENGTH: usize = 500;

/// Normalizes an answer string for comparison
///
/// # Arguments
/// * `answer` - The answer string to clean
/// * `case_sensitive` - Whether to preserve case sensitivity
///
/// # Returns
/// * Cleaned answer string (see [`plain`], and optionally lowercased)
fn clean_answer(answer: &str, case_sensitive: bool) -> String {
    let answer = plain(answer);
    if case_sensitive { answer } else { answer.to_lowercase() }
}

impl State {
    /// The accepted answers as the host wrote them, one per spelling the slide
    /// tells apart: "Paris" and "paris" are one answer to a case-insensitive
    /// slide, so it is shown once, in the host's first wording. Pages compare
    /// what was typed with these, and older ones know nothing of odd spaces and
    /// dashes, so those are put right here.
    fn shown_answers(&self) -> Vec<String> {
        self.config
            .answers
            .iter()
            .unique_by(|answer| clean_answer(answer, self.config.case_sensitive))
            .map(|answer| tidy_dashes(answer))
            .filter(|answer| !answer.is_empty())
            .collect_vec()
    }

    /// Each distinct answer given and how many gave it, most common first and
    /// ties in text order, so every message about the slide lists them alike.
    fn results(&self) -> Vec<(&str, usize)> {
        self.user_answers
            .values()
            .map(|(answer, _)| answer.as_str())
            .counts()
            .into_iter()
            .sorted_by_key(|(answer, count)| (std::cmp::Reverse(*count), *answer))
            .collect_vec()
    }
}

impl State {
    /// What everyone typed goes on the host's screen alone. Sent to all of a
    /// thousand players, their thousand answers would be a million.
    fn results_for(&self, kind: ValueKind) -> Vec<(&str, usize)> {
        if matches!(kind, ValueKind::Host) {
            self.results()
        } else {
            Vec::new()
        }
    }
}

impl_slide_core!(State, Phase);

impl AnswerHandler<String> for State {
    fn user_answers(&self) -> &FxHashMap<Id, (String, Timestamp)> {
        &self.user_answers
    }

    fn user_answers_mut(&mut self) -> &mut FxHashMap<Id, (String, Timestamp)> {
        &mut self.user_answers
    }

    fn transform_answer(&self, answer: String) -> String {
        // The results list every answer to the whole room, so one player can't
        // be let to send pages of text. One character over the longest accepted
        // answer keeps a cut answer from turning into a right one.
        let longest = self
            .cleaned_answers
            .iter()
            .map(|accepted| accepted.chars().count())
            .max();
        let limit = MAX_ANSWER_LENGTH.max(longest.unwrap_or(0) + 1);
        let answer = clean_answer(&answer, self.config.case_sensitive);
        // Some keyboards write "é" as one character and others as "e" and an
        // accent. A right answer is kept the way the host wrote it, as pages
        // look for it among the results by that.
        self.cleaned_answers
            .iter()
            .filter(|accepted| {
                // Cleaned once more for games saved when cleaning did less.
                let accepted = clean_answer(accepted, self.config.case_sensitive);
                !accepted.is_empty() && accepted.nfc().eq(answer.nfc())
            })
            .min()
            .cloned()
            .unwrap_or_else(|| answer.nfc().take(limit).collect())
    }

    fn is_correct_answer(&self, answer: &String) -> bool {
        self.cleaned_answers.contains(answer)
    }

    fn describe_answer(&self, answer: &String) -> String {
        answer.clone()
    }

    fn question_text(&self) -> &str {
        &self.config.title
    }

    fn is_graded(&self) -> bool {
        true
    }

    fn explanation(&self) -> Option<&str> {
        self.config.explanation.as_deref()
    }

    fn describe_correct_answer(&self) -> Option<String> {
        // Every accepted spelling would read as a list of alternatives, so the
        // first one the host wrote stands for them.
        self.shown_answers().into_iter().next()
    }

    fn max_points(&self) -> u64 {
        self.config.points_awarded
    }

    fn time_limit(&self) -> Option<Duration> {
        self.config.time_limit
    }

    fn answers_count_message(count: usize) -> crate::UpdateMessage<'static> {
        UpdateMessage::AnswersCount(count).into()
    }

    fn send_answers_results<F: TunnelFinder>(&mut self, watchers: &Watchers, tunnel_finder: F) {
        if self.change_state(Phase::Answers, Phase::AnswersResults) {
            let answers = self.shown_answers();
            for kind in [ValueKind::Host, ValueKind::Player] {
                watchers.announce_specific(
                    kind,
                    &UpdateMessage::AnswersResults {
                        answers: answers.clone(),
                        results: self.results_for(kind),
                        case_sensitive: self.config.case_sensitive,
                        explanation: self.config.explanation.as_deref(),
                    }
                    .into(),
                    &tunnel_finder,
                );
            }
        }
    }
}

impl PhasedSlide<String> for State {
    fn enter_phase<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        phase: Phase,
        _team_manager: Option<&TeamManager<crate::names::NameStyle>>,
        watchers: &Watchers,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        index: usize,
        count: usize,
    ) {
        match phase {
            Phase::Unstarted => {
                self.announce_slide(watchers, schedule_message, tick, tunnel_finder, index, count);
            }
            Phase::Question => {
                if !self.change_state(Phase::Unstarted, Phase::Question) {
                    return;
                }
                if let Some(duration) = self.config.introduce_question
                    && duration.is_zero()
                {
                    self.enter_phase(
                        Phase::Answers,
                        None,
                        watchers,
                        schedule_message,
                        tick,
                        tunnel_finder,
                        index,
                        count,
                    );
                    return;
                }

                self.start_timer_at(tick.now());

                watchers.announce(
                    &UpdateMessage::QuestionAnnouncement {
                        index,
                        count,
                        question: &self.config.title,
                        media: self.config.media.as_ref(),
                        duration: self.config.introduce_question,
                        accept_answers: false,
                    }
                    .into(),
                    tunnel_finder,
                );

                if let Some(duration) = self.config.introduce_question {
                    schedule_message(
                        AlarmMessage {
                            index,
                            to: Phase::Answers,
                        }
                        .into(),
                        duration,
                    );
                }
                // None = host-paced: no timer, host must press Next.
            }
            Phase::Answers => {
                if !self.change_state(Phase::Question, Phase::Answers) {
                    return;
                }
                self.start_timer_at(tick.now());
                self.reserve_for_players(watchers.specific_count(ValueKind::Player));

                watchers.announce(
                    &UpdateMessage::QuestionAnnouncement {
                        index,
                        count,
                        question: &self.config.title,
                        media: self.config.media.as_ref(),
                        duration: self.config.time_limit,
                        accept_answers: true,
                    }
                    .into(),
                    tunnel_finder,
                );

                if let Some(time_limit) = self.config.time_limit {
                    schedule_message(
                        AlarmMessage {
                            index,
                            to: Phase::AnswersResults,
                        }
                        .into(),
                        time_limit + ANSWER_GRACE,
                    );
                }
            }
            Phase::AnswersResults => {
                self.send_answers_results(watchers, tunnel_finder);
            }
        }
    }
}

impl State {
    /// Announces the upcoming question's type and scoring (the `Unstarted`
    /// phase), then auto-advances to the question after `introduce_slide`:
    /// immediately if zero, never if `None` (host-paced).
    fn announce_slide<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        watchers: &Watchers,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        index: usize,
        count: usize,
    ) {
        self.start_timer_at(tick.now());
        watchers.announce(
            &UpdateMessage::SlideAnnouncement {
                index,
                count,
                points_awarded: self.config.points_awarded,
                duration: self.config.introduce_slide,
            }
            .into(),
            &tunnel_finder,
        );
        match self.config.introduce_slide {
            Some(duration) if duration.is_zero() => self.enter_phase(
                Phase::Question,
                None,
                watchers,
                schedule_message,
                tick,
                tunnel_finder,
                index,
                count,
            ),
            Some(duration) => schedule_message(
                AlarmMessage {
                    index,
                    to: Phase::Question,
                }
                .into(),
                duration,
            ),
            None => {}
        }
    }

    /// Starts the type answer slide by entering the [`Phase::Question`] phase.
    pub fn play<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        watchers: &Watchers,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        index: usize,
        count: usize,
    ) {
        self.enter_phase(
            Phase::Unstarted,
            None,
            watchers,
            schedule_message,
            tick,
            tunnel_finder,
            index,
            count,
        );
    }

    /// Synchronization message for a newly connected watcher, derived from the
    /// current phase.
    pub fn state_message(
        &self,
        now: Timestamp,
        watcher_kind: ValueKind,
        index: usize,
        count: usize,
    ) -> SyncMessage<'_> {
        match self.state() {
            Phase::Unstarted => SyncMessage::SlideAnnouncement {
                index,
                count,
                points_awarded: self.config.points_awarded,
                duration: self
                    .config
                    .introduce_slide
                    .map(|duration| duration.saturating_sub(self.elapsed(now))),
            },
            Phase::Question => SyncMessage::QuestionAnnouncement {
                index,
                count,
                question: &self.config.title,
                media: self.config.media.as_ref(),
                duration: self
                    .config
                    .introduce_question
                    .map(|duration| duration.saturating_sub(self.elapsed(now))),
                accept_answers: false,
                answered_count: None,
            },
            Phase::Answers => SyncMessage::QuestionAnnouncement {
                index,
                count,
                question: &self.config.title,
                media: self.config.media.as_ref(),
                duration: self
                    .config
                    .time_limit
                    .map(|duration| duration.saturating_sub(self.elapsed(now))),
                accept_answers: true,
                answered_count: Some(get_answered_count(self)),
            },
            Phase::AnswersResults => SyncMessage::AnswersResults {
                index,
                count,
                question: &self.config.title,
                media: self.config.media.as_ref(),
                answers: self.shown_answers(),
                results: self.results_for(watcher_kind),
                case_sensitive: self.config.case_sensitive,
                explanation: self.config.explanation.as_deref(),
            },
        }
    }

    /// Forwards a phase-transition alarm to [`PhasedSlide::default_receive_alarm`].
    pub(crate) fn receive_alarm<F: TunnelFinder, S: ScheduleMessageFn>(
        &mut self,
        watchers: &Watchers,
        schedule_message: S,
        tick: impl Tick,
        tunnel_finder: F,
        message: &crate::AlarmMessage,
        index: usize,
        count: usize,
    ) -> SlideAction<S> {
        if let crate::AlarmMessage::TypeAnswer(inner) = message {
            self.default_receive_alarm(
                inner.to,
                None,
                watchers,
                schedule_message,
                tick,
                tunnel_finder,
                index,
                count,
            )
        } else {
            SlideAction::Stay
        }
    }
}

impl QuestionReceiveMessage for State {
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
    ) -> SlideAction<S> {
        self.default_receive_host_next(
            leaderboard,
            watchers,
            team_manager,
            schedule_message,
            tick,
            tunnel_finder,
            index,
            count,
        )
    }

    fn receive_player_message<F: TunnelFinder>(
        &mut self,
        watcher_id: Id,
        message: IncomingPlayerMessage,
        watchers: &Watchers,
        tick: impl Tick,
        tunnel_finder: F,
    ) {
        if self.state() != Phase::Answers {
            return;
        }
        if let IncomingPlayerMessage::StringAnswer(v) = message {
            self.record_answer_at(watcher_id, v, tick.now());
            self.handle_post_answer(watchers, &tunnel_finder);
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn state(answers: &[&str], case_sensitive: bool) -> State {
        serde_json::from_value::<SlideConfig>(serde_json::json!({
            "title": "Capital of France?",
            "media": null,
            "points_awarded": 1000,
            "answers": answers,
            "case_sensitive": case_sensitive,
        }))
        .expect("valid config")
        .to_state()
    }

    #[test]
    fn spellings_the_slide_treats_as_one_are_shown_once() {
        let state = state(&["Paris", "paris", " Paris ", "Lutetia"], false);
        assert_eq!(state.shown_answers(), vec!["Paris", "Lutetia"]);
    }

    #[test]
    fn a_case_sensitive_slide_keeps_each_case() {
        let state = state(&["Paris", "paris"], true);
        assert_eq!(state.shown_answers(), vec!["Paris", "paris"]);
    }

    #[test]
    fn any_apostrophe_is_right() {
        for case_sensitive in [false, true] {
            for accepted in ["Don't", "Don\u{2019}t"] {
                let state = state(&[accepted], case_sensitive);
                for typed in ["Don't", "Don\u{2019}t", "Don\u{2018}t", "Don\u{02BC}t"] {
                    let answer = state.transform_answer(typed.to_owned());
                    assert!(state.is_correct_answer(&answer), "{typed} for {accepted}");
                }
                let missing = state.transform_answer("Dont".to_owned());
                assert!(!state.is_correct_answer(&missing));
            }
        }
    }

    #[test]
    fn any_dash_or_space_is_right() {
        for (spellings, other) in [
            (["-5", "\u{2212}5", "\u{2013}5\u{200B}"], "5"),
            (["New York", "New  York", "New\u{A0}York "], "NewYork"),
        ] {
            for accepted in spellings {
                let state = state(&[accepted], false);
                assert_eq!(state.shown_answers(), [spellings[0]]);
                for typed in spellings {
                    let answer = state.transform_answer(typed.to_owned());
                    assert!(state.is_correct_answer(&answer), "{typed:?} for {accepted:?}");
                }
                let wrong = state.transform_answer(other.to_owned());
                assert!(!state.is_correct_answer(&wrong));
            }
        }
    }

    #[test]
    fn a_question_open_while_the_server_was_updated_still_takes_its_answers() {
        let mut state = state(&["\u{2212}5"], false);
        state.cleaned_answers = HashSet::from(["\u{2212}5".to_owned()]);
        let answer = state.transform_answer("-5".to_owned());
        assert!(state.is_correct_answer(&answer));
    }

    #[test]
    fn a_blank_line_among_the_answers_is_not_an_answer() {
        let state = state(&[" ", "Paris"], false);
        assert_eq!(state.shown_answers(), ["Paris"]);
        assert_eq!(state.describe_correct_answer().as_deref(), Some("Paris"));
        let blank = state.transform_answer("  ".to_owned());
        assert!(!state.is_correct_answer(&blank));
    }
}
