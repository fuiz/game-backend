//! Whole games played over fake connections: a host and players who join,
//! answer, drop off and come back.

use std::{cell::RefCell, sync::Arc, sync::Mutex, time::Duration};

use rustc_hash::FxHashMap;
use serde_json::Value as Json;

use super::*;
use crate::{session::Tunnel, tick::testing::TestRng, time::Timestamp};

/// A clock that stands where the test puts it.
#[derive(Clone, Copy)]
struct At(u64, u64);

impl Tick for At {
    type Rng = TestRng;

    fn now(self) -> Timestamp {
        Timestamp::from_nanos_since_epoch(self.0)
    }

    fn rng(self) -> TestRng {
        TestRng::seeded(self.1)
    }
}

#[derive(Clone, Default)]
struct Line {
    sent: Arc<Mutex<Vec<Json>>>,
    closed: Arc<Mutex<bool>>,
}

impl Tunnel for Line {
    fn send_message(&self, message: &crate::UpdateMessage) {
        self.sent.lock().unwrap().push(serde_json::to_value(message).unwrap());
    }

    fn send_state(&self, message: &crate::SyncMessage) {
        self.sent.lock().unwrap().push(serde_json::to_value(message).unwrap());
    }

    fn close(self) {
        *self.closed.lock().unwrap() = true;
    }
}

struct Room {
    game: Game,
    host: Id,
    lines: FxHashMap<Id, Line>,
    /// Nanoseconds since the epoch.
    now: u64,
    seed: u64,
    alarm: RefCell<Option<(crate::AlarmMessage, Duration)>>,
}

impl Room {
    fn new(slides: &[Json], options: Options) -> Self {
        let fuiz = serde_json::from_value(serde_json::json!({ "title": "Quiz", "slides": slides })).unwrap();
        let host = Id::new();
        let mut room = Self {
            game: Game::new(fuiz, options, host, &crate::settings::Settings::default()),
            host,
            lines: FxHashMap::default(),
            now: 1_700_000_000_000_000_000,
            seed: 7,
            alarm: RefCell::default(),
        };
        room.lines.insert(host, Line::default());
        room
    }

    fn wait(&mut self, milliseconds: u64) {
        self.now += milliseconds * 1_000_000;
    }

    /// Opens a connection for someone new, who is asked for a name.
    fn open(&mut self) -> Id {
        let id = Id::new();
        self.lines.insert(id, Line::default());
        let lines = &self.lines;
        self.game
            .add_unassigned(id, At(self.now, self.seed), |id| lines.get(&id).cloned())
            .unwrap();
        id
    }

    fn join(&mut self, name: &str) -> Id {
        let id = self.open();
        self.send(
            id,
            IncomingMessage::Unassigned(IncomingUnassignedMessage::NameRequest(name.to_owned())),
        );
        id
    }

    /// The server notices that a connection is gone.
    fn leave(&mut self, id: Id) {
        self.lines.remove(&id);
        let lines = &self.lines;
        self.game.watcher_left(id, |id| lines.get(&id).cloned());
    }

    /// Connects again. Returns what the game sends for it.
    fn come_back(&mut self, id: Id) -> Vec<Json> {
        self.lines.insert(id, Line::default());
        let lines = &self.lines;
        self.game
            .rejoin(id, At(self.now, self.seed), |id| lines.get(&id).cloned())
            .unwrap();
        self.sent(id)
    }

    fn send(&mut self, id: Id, message: IncomingMessage) {
        let lines = &self.lines;
        let alarm = &self.alarm;
        self.game.receive_message(
            id,
            message,
            |message, delay| *alarm.borrow_mut() = Some((message, delay)),
            At(self.now, self.seed),
            |id| lines.get(&id).cloned(),
        );
    }

    fn answer(&mut self, id: Id, answer: IncomingPlayerMessage) {
        self.send(id, IncomingMessage::Player(answer));
    }

    fn tell(&mut self, message: IncomingHostMessage) {
        self.send(self.host, IncomingMessage::Host(message));
    }

    fn next(&mut self) {
        self.tell(IncomingHostMessage::Next(self.game.current_host_screen()));
    }

    /// Fires the last alarm that was set, late or not.
    fn ring(&mut self) {
        let (message, _) = self.alarm.take().expect("an alarm is set");
        let lines = &self.lines;
        let alarm = &self.alarm;
        self.game.receive_alarm(
            &message,
            |message, delay| *alarm.borrow_mut() = Some((message, delay)),
            At(self.now, self.seed),
            |id| lines.get(&id).cloned(),
        );
    }

    fn phase(&self) -> String {
        match self.game.current_host_screen() {
            HostScreen::Slide(position) => serde_json::to_value(position)
                .unwrap()
                .as_object()
                .and_then(|kinds| kinds.values().next())
                .map_or_default(|slide| slide["phase"].as_str().unwrap_or_default().to_owned()),
            screen => format!("{screen:?}"),
        }
    }

    /// Presses "Next" until the slide on screen is at `phase`.
    fn go_to(&mut self, phase: &str) {
        for _ in 0..10 {
            if self.phase() == phase {
                return;
            }
            self.next();
        }
        panic!("never got to {phase}, stuck at {}", self.phase());
    }

    fn sent(&self, id: Id) -> Vec<Json> {
        self.lines[&id].sent.lock().unwrap().clone()
    }

    fn forget_sent(&self) {
        for line in self.lines.values() {
            line.sent.lock().unwrap().clear();
        }
    }

    /// Every message to `id` holding `key`, whatever it is nested in.
    fn heard(&self, id: Id, key: &str) -> Vec<Json> {
        self.sent(id).iter().filter_map(|message| find(message, key)).collect()
    }
}

fn find(message: &Json, key: &str) -> Option<Json> {
    match message {
        Json::Object(fields) => fields
            .get(key)
            .cloned()
            .or_else(|| fields.values().find_map(|value| find(value, key))),
        Json::String(name) if name == key => Some(Json::Null),
        _ => None,
    }
}

fn slide(kind: &str, extra: &Json) -> Json {
    let mut fields = serde_json::json!({
        "title": "Question", "media": null, "introduce_slide": 1000, "introduce_question": 1000,
        "time_limit": 10_000, "points_awarded": 1000,
    });
    for (key, value) in extra.as_object().unwrap() {
        fields[key] = value.clone();
    }
    serde_json::json!({ kind: fields })
}

fn choice() -> Json {
    slide(
        "MultipleChoice",
        &serde_json::json!({ "answers": [
            { "correct": true, "content": { "Text": "Right" } },
            { "correct": false, "content": { "Text": "Wrong" } },
        ] }),
    )
}

fn order() -> Json {
    slide(
        "Order",
        &serde_json::json!({ "answers": ["a", "b", "c", "d"], "axis_labels": { "from": null, "to": null } }),
    )
}

fn type_answer() -> Json {
    slide("TypeAnswer", &serde_json::json!({ "answers": ["yes"] }))
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|&item| item.to_owned()).collect()
}

fn teams_of(size: usize) -> Options {
    serde_json::from_value(serde_json::json!({
        "random_names": null, "show_answers": true, "no_leaderboard": false,
        "teams": { "size": size, "assign_random": true },
    }))
    .unwrap()
}

const RIGHT: IncomingPlayerMessage = IncomingPlayerMessage::IndexAnswer(0);

#[test]
fn a_second_connection_does_not_count_an_answer_twice() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    let _cy = room.join("Cy");
    room.go_to("Answers");
    room.answer(ada, RIGHT);

    // Ada's phone connects again before the old connection is seen to close.
    room.come_back(ada);
    room.answer(bea, RIGHT);

    assert_eq!(room.phase(), "Answers", "Cy has yet to answer");
}

#[test]
fn a_connection_reported_gone_twice_takes_one_answer_off_the_count() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    let cy = room.join("Cy");
    room.go_to("Answers");
    room.answer(ada, RIGHT);
    room.answer(bea, RIGHT);

    room.leave(ada);
    room.leave(ada);
    room.answer(cy, RIGHT);

    assert_eq!(room.phase(), "AnswersResults", "everyone still here has answered");
}

#[test]
fn removing_a_player_who_had_left_leaves_the_count_alone() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    let cy = room.join("Cy");
    room.go_to("Answers");
    room.answer(ada, RIGHT);
    room.answer(bea, RIGHT);
    room.leave(ada);

    room.tell(IncomingHostMessage::Kick("Ada".to_owned()));
    room.answer(cy, RIGHT);

    assert_eq!(room.phase(), "AnswersResults");
}

#[test]
fn the_lobby_hears_of_a_player_once_per_arrival() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    room.forget_sent();

    room.come_back(ada);
    assert_eq!(room.heard(room.host, "PlayerJoined"), [] as [Json; 0]);

    room.leave(ada);
    room.leave(ada);
    room.tell(IncomingHostMessage::Kick("Ada".to_owned()));
    assert_eq!(room.heard(room.host, "PlayerLeft"), ["Ada"]);
}

#[test]
fn pages_closed_before_a_name_was_given_free_their_place() {
    let mut settings = crate::settings::Settings::default();
    settings.fuiz.max_player_count = 3;
    let mut room = Room::new(&[choice()], Options::default());
    let fuiz = serde_json::from_value(serde_json::json!({ "title": "Quiz", "slides": [] })).unwrap();
    room.game = Game::new(fuiz, Options::default(), room.host, &settings);

    for _ in 0..5 {
        let id = room.open();
        room.leave(id);
    }
    room.join("Ada");
}

#[test]
fn joining_again_under_a_known_id_keeps_the_player() {
    let options = Options {
        random_names: Some(names::NameStyle::default()),
        ..Options::default()
    };
    let mut room = Room::new(&[choice()], options);
    let id = room.open();
    let name = room.game.names.get_name(&id).unwrap().to_owned();

    let lines = &room.lines;
    room.game
        .add_unassigned(id, At(room.now, room.seed), |id| lines.get(&id).cloned())
        .unwrap();

    assert_eq!(room.game.names.get_name(&id), Some(name.as_str()));
    assert_eq!(room.game.watchers.specific_count(ValueKind::Player), 1);
}

#[test]
fn a_removed_player_is_off_the_standings() {
    let mut room = Room::new(&[choice(), choice()], Options::default());
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    room.go_to("Answers");
    room.answer(ada, RIGHT);
    room.answer(bea, IncomingPlayerMessage::IndexAnswer(1));
    room.next();
    assert_eq!(room.heard(bea, "Score")[0]["score"]["position"], 1);

    room.tell(IncomingHostMessage::Kick("Ada".to_owned()));

    let score = room.come_back(bea).iter().find_map(|m| find(m, "Score")).unwrap();
    assert_eq!(score["score"]["position"], 0, "nobody is ahead any more: {score}");
    let host = room.come_back(room.host);
    let shown = serde_json::to_string(&host).unwrap();
    assert!(!shown.contains("Unknown"), "{shown}");

    room.tell(IncomingHostMessage::End);
    let summary = &room.heard(room.host, "Summary")[0];
    assert_eq!(summary["Host"]["player_count"], 1);
}

#[test]
fn a_player_removed_after_answering_is_not_scored() {
    for options in [Options::default(), teams_of(2)] {
        let mut room = Room::new(&[choice()], options);
        let ada = room.join("Ada");
        let bea = room.join("Bea");
        room.join("Cy");
        room.go_to("Answers");
        room.answer(ada, RIGHT);
        room.answer(bea, RIGHT);

        room.tell(IncomingHostMessage::Kick("Ada".to_owned()));
        room.go_to("AnswersResults");
        room.next();

        let board = serde_json::to_string(&room.heard(room.host, "Leaderboard")).unwrap();
        assert!(!board.contains("Unknown"), "{board}");
    }
}

#[test]
fn a_player_away_while_teams_form_gets_one_on_return() {
    let mut room = Room::new(&[choice()], teams_of(2));
    let ada = room.join("Ada");
    room.join("Bea");
    room.leave(ada);
    room.next();

    let sent = room.come_back(ada);

    let team = sent.iter().find_map(|m| find(m, "FindTeam"));
    assert!(team.is_some_and(|name| name != ""), "{sent:?}");
    assert!(room.game.team_manager.as_ref().unwrap().get_team(ada).is_some());
}

#[test]
fn an_answer_only_counts_while_answers_are_open() {
    let right = |kind: usize| match kind {
        0 => RIGHT,
        1 => IncomingPlayerMessage::StringAnswer("yes".to_owned()),
        _ => IncomingPlayerMessage::StringArrayAnswer(strings(&["a", "b", "c", "d"])),
    };
    for (kind, slide) in [choice(), type_answer(), order()].into_iter().enumerate() {
        let mut room = Room::new(&[slide], Options::default());
        let ada = room.join("Ada");
        let bea = room.join("Bea");
        room.go_to("Question");
        room.answer(ada, right(kind));
        room.go_to("AnswersResults");
        // The right answer is on the screen by now.
        room.answer(bea, right(kind));
        room.next();

        for player in [ada, bea] {
            assert_eq!(room.heard(player, "Score")[0]["score"]["points"], 0, "slide {kind}");
        }
    }
}

#[test]
fn an_answer_ahead_of_a_late_timer_keeps_half_the_points() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    room.join("Bea");
    room.go_to("Answers");

    room.wait(14_000);
    room.answer(ada, RIGHT);
    room.ring();
    room.next();

    assert_eq!(room.heard(ada, "Score")[0]["score"]["points"], 500);
}

#[test]
fn a_slow_right_answer_earns_in_full_when_speed_is_ignored() {
    let mut room = Room::new(&[choice(), choice()], Options::default().with_ignore_speed(true));
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    // The second slide starts from another place in the code than the first.
    for total in [1000, 2000] {
        room.go_to("Answers");
        room.answer(bea, IncomingPlayerMessage::IndexAnswer(1));
        room.wait(9000);
        room.answer(ada, RIGHT);
        room.forget_sent();
        room.next();
        assert_eq!(room.heard(ada, "Score")[0]["score"]["points"], total);
        assert_eq!(room.heard(bea, "Score")[0]["score"]["points"], 0);
    }
}

/// A player reading what their phone is sent must not find the answer in it.
#[test]
fn an_explanation_is_kept_until_the_results() {
    const WHY: &str = "because of the moon";
    let mut explained = 0;
    for (mut question, open, first, _) in answers_to_everything() {
        let kind = question.as_object().unwrap().keys().next().unwrap().clone();
        if !["MultipleChoice", "TypeAnswer", "Order", "Slider", "Pin"].contains(&kind.as_str()) {
            continue;
        }
        explained += 1;
        question[&kind]["explanation"] = WHY.into();
        let mut room = Room::new(&[question], Options::default());
        let ada = room.join("Ada");
        let bea = room.join("Bea");
        room.go_to(open);
        room.answer(ada, first);
        room.come_back(bea);
        room.come_back(room.host);
        for id in [room.host, ada, bea] {
            assert!(!format!("{:?}", room.sent(id)).contains(WHY), "{kind} gives it away");
        }

        room.go_to("AnswersResults");
        for id in [room.host, ada] {
            assert_eq!(room.heard(id, "explanation"), [WHY], "{kind}");
        }
        let again = room.come_back(ada);
        assert_eq!(
            again.iter().find_map(|m| find(m, "explanation")),
            Some(WHY.into()),
            "{kind}"
        );

        room.next();
        assert_eq!(room.heard(ada, "RecapEntry")[0]["explanation"], WHY, "{kind}");
    }
    assert_eq!(explained, 6);
}

#[test]
fn a_question_without_an_explanation_says_nothing_of_it() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    room.go_to("AnswersResults");
    assert_eq!(room.heard(ada, "explanation"), Vec::<Json>::new());
}

#[test]
fn an_answers_picture_is_checked_like_the_questions() {
    let quiz = |id: &str| -> crate::fuiz::config::Fuiz {
        let picture = serde_json::json!({ "Media": { "Image": { "Corkboard": { "id": id, "alt": "A cat" } } } });
        let answers = serde_json::json!({ "answers": [{ "correct": true, "content": picture }] });
        serde_json::from_value(serde_json::json!({ "title": "", "slides": [slide("MultipleChoice", &answers)] }))
            .unwrap()
    };
    let settings = crate::settings::Settings::default();
    let id = "a".repeat(settings.corkboard.id_length);
    assert!(garde::Validate::validate_with(&quiz(&id), &settings).is_ok());
    assert!(garde::Validate::validate_with(&quiz("short"), &settings).is_err());
}

#[test]
fn a_partly_right_choice_reads_as_partly_right() {
    let question = slide(
        "MultipleChoice",
        &serde_json::json!({
            "answer_mode": "MultipleAnswers",
            "answers": [
                { "correct": true, "content": { "Text": "One" } },
                { "correct": true, "content": { "Text": "Two" } },
                { "correct": false, "content": { "Text": "Three" } },
            ],
        }),
    );
    let mut room = Room::new(&[question], Options::default());
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    room.go_to("Answers");
    room.answer(ada, IncomingPlayerMessage::IndexArrayAnswer(vec![0]));
    room.answer(bea, IncomingPlayerMessage::IndexArrayAnswer(vec![0, 1]));
    room.next();

    assert_eq!(room.heard(ada, "RecapEntry")[0]["verdict"], "Partial");
    assert_eq!(room.heard(bea, "RecapEntry")[0]["verdict"], "Correct");
}

#[test]
fn a_returning_host_hears_how_many_have_answered() {
    let answers = [
        (type_answer(), IncomingPlayerMessage::StringAnswer("no".to_owned())),
        (
            order(),
            IncomingPlayerMessage::StringArrayAnswer(strings(&["b", "a", "c", "d"])),
        ),
    ];
    for (slide, answer) in answers {
        let mut room = Room::new(&[slide], Options::default());
        let ada = room.join("Ada");
        room.join("Bea");
        room.go_to("Answers");
        room.answer(ada, answer);

        let sent = room.come_back(room.host);
        assert_eq!(sent.iter().find_map(|m| find(m, "answered_count")), Some(1.into()));
    }
}

#[test]
fn a_returning_host_gets_the_order_items_were_dealt_in() {
    let mut room = Room::new(&[order()], Options::default());
    room.join("Ada");
    room.go_to("Answers");
    let dealt = room.heard(room.host, "AnswersAnnouncement")[0]["answers"].clone();
    assert!(dealt.is_array());
    room.go_to("AnswersResults");

    let sent = room.come_back(room.host);
    assert_eq!(sent.iter().find_map(|m| find(m, "shown")), Some(dealt));
}

#[test]
fn an_order_answer_has_to_be_an_arrangement_of_the_items() {
    let mut room = Room::new(&[order()], Options::default());
    let ada = room.join("Ada");
    room.join("Bea");
    room.go_to("Answers");
    for answer in [&["a", "b", "c"][..], &["a", "a", "b", "c"], &["a", "b", "c", "x"]] {
        room.answer(ada, IncomingPlayerMessage::StringArrayAnswer(strings(answer)));
    }

    let sent = room.come_back(room.host);
    assert_eq!(sent.iter().find_map(|m| find(m, "answered_count")), Some(0.into()));
}

#[test]
fn a_typed_answer_is_kept_to_a_sensible_length() {
    let mut room = Room::new(&[type_answer()], Options::default());
    let ada = room.join("Ada");
    room.go_to("Answers");
    room.answer(ada, IncomingPlayerMessage::StringAnswer("ä".repeat(100_000)));

    let shown = serde_json::to_string(&room.heard(room.host, "AnswersResults")).unwrap();
    assert!(shown.contains('ä'));
    assert!(shown.len() < 2000, "{} bytes", shown.len());
}

#[test]
fn a_returning_player_hears_what_they_put_in() {
    let mut room = Room::new(
        &[
            slide("FreeText", &serde_json::json!({ "max_entries": 3 })),
            slide("Brainstorm", &serde_json::json!({ "max_ideas_per_player": 3 })),
        ],
        Options::default(),
    );
    let ada = room.join("Ada");
    let bea = room.join("Bea");

    room.go_to("Answers");
    room.answer(ada, IncomingPlayerMessage::StringArrayAnswer(strings(&["sun", "sea"])));
    let sent = room.come_back(ada);
    let own = sent.iter().find_map(|m| find(m, "own_entries"));
    assert_eq!(own, Some(serde_json::json!(["sun", "sea"])));
    let sent = room.come_back(bea);
    assert_eq!(sent.iter().find_map(|m| find(m, "own_entries")), None);

    room.go_to("Ideas");
    room.answer(ada, IncomingPlayerMessage::StringArrayAnswer(strings(&["swim", "run"])));
    let sent = room.come_back(ada);
    assert_eq!(sent.iter().find_map(|m| find(m, "own_ideas")), Some(2.into()));
    let sent = room.come_back(bea);
    assert_eq!(sent.iter().find_map(|m| find(m, "own_ideas")), None);
}

#[test]
fn an_idea_someone_else_had_first_still_counts_as_a_turn() {
    let mut room = Room::new(&[slide("Brainstorm", &serde_json::json!({}))], Options::default());
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    room.go_to("Ideas");
    room.answer(ada, IncomingPlayerMessage::StringArrayAnswer(strings(&["swim"])));
    room.answer(bea, IncomingPlayerMessage::StringArrayAnswer(strings(&["Swim"])));

    assert_ne!(room.phase(), "Ideas", "both have had their say");
}

#[test]
fn the_limit_on_ideas_holds_across_messages() {
    let mut room = Room::new(
        &[slide("Brainstorm", &serde_json::json!({ "max_ideas_per_player": 2 }))],
        Options::default(),
    );
    let ada = room.join("Ada");
    room.join("Bea");
    room.go_to("Ideas");
    for idea in ["one", "two", "three", "four"] {
        room.answer(ada, IncomingPlayerMessage::StringArrayAnswer(strings(&[idea])));
    }

    let sent = room.come_back(room.host);
    assert_eq!(
        sent.iter().find_map(|m| find(m, "ideas")),
        Some(serde_json::json!(["one", "two"]))
    );
}

#[test]
fn a_page_loaded_during_an_introduction_gets_the_time_that_is_left() {
    let kinds = [
        choice(),
        order(),
        type_answer(),
        slide("FreeText", &serde_json::json!({})),
        slide("Brainstorm", &serde_json::json!({})),
        slide(
            "Poll",
            &serde_json::json!({ "answers": [{ "Text": "a" }, { "Text": "b" }] }),
        ),
        slide("Scale", &serde_json::json!({})),
        slide("Slider", &serde_json::json!({ "correct": 1.0 })),
        slide("Pin", &serde_json::json!({})),
    ];
    for kind in kinds {
        let mut room = Room::new(std::slice::from_ref(&kind), Options::default());
        let ada = room.join("Ada");
        room.next();
        room.wait(600);

        let sent = room.come_back(ada);
        let left = sent.iter().find_map(|m| find(m, "duration"));
        assert_eq!(left, Some(400.into()), "{kind}");
    }
}

#[test]
fn a_page_loaded_while_a_question_is_introduced_gets_the_time_that_is_left() {
    for kind in [choice(), order()] {
        let mut room = Room::new(std::slice::from_ref(&kind), Options::default());
        let ada = room.join("Ada");
        room.next();
        room.wait(1000);
        room.ring();
        room.wait(600);

        let sent = room.come_back(ada);
        assert_eq!(
            sent.iter().find_map(|m| find(m, "duration")),
            Some(400.into()),
            "{kind}"
        );
    }
}

#[test]
fn results_leave_a_name_form_alone() {
    for kind in [
        slide("Pin", &serde_json::json!({})),
        slide("FreeText", &serde_json::json!({})),
    ] {
        let mut room = Room::new(&[kind], Options::default());
        room.join("Ada");
        let late = room.open();
        room.go_to("AnswersResults");
        assert_eq!(room.heard(late, "AnswersResults"), [] as [Json; 0]);
    }
}

#[test]
fn ending_a_game_shows_everyone_the_questions_that_were_played() {
    let mut room = Room::new(&[choice(), choice(), choice()], Options::default());
    let ada = room.join("Ada");
    let late = room.open();
    room.go_to("Answers");
    room.answer(ada, RIGHT);
    assert_eq!(room.phase(), "AnswersResults");

    room.tell(IncomingHostMessage::End);

    let summary = &room.heard(ada, "Summary")[0]["Player"];
    assert_eq!(summary["points"].as_array().unwrap().len(), 1);
    assert_eq!(summary["config"]["slides"].as_array().unwrap().len(), 1, "no spoilers");
    assert!(summary["score"]["points"].as_u64().unwrap() > 0);
    let summary = &room.heard(room.host, "Summary")[0]["Host"];
    assert_eq!(summary["stats"], serde_json::json!([[1, 0]]));
    assert_eq!(room.heard(ada, "RecapEntry").len(), 1);
    assert_eq!(room.heard(late, "NotAllowed").len(), 1);
    assert_eq!(room.phase(), "Summary");

    // A second press, or an alarm still on its way, changes nothing.
    room.forget_sent();
    room.tell(IncomingHostMessage::End);
    assert_eq!(room.sent(ada), [] as [Json; 0]);
}

#[test]
fn ending_a_game_drops_the_question_under_way() {
    let mut room = Room::new(&[choice(), choice()], Options::default());
    let ada = room.join("Ada");
    room.join("Bea");
    room.go_to("AnswersResults");
    room.next();
    room.next();
    room.go_to("Answers");
    room.answer(ada, RIGHT);

    room.tell(IncomingHostMessage::End);
    let summary = &room.heard(ada, "Summary")[0]["Player"];
    assert_eq!(summary["points"], serde_json::json!([0]));
    assert_eq!(summary["config"]["slides"].as_array().unwrap().len(), 1);

    // The timer of the dropped question still goes off.
    room.ring();
    assert_eq!(room.phase(), "Summary");
}

#[test]
fn ending_a_game_in_the_lobby_sends_everyone_home() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    room.tell(IncomingHostMessage::End);
    assert_eq!(room.heard(ada, "NotAllowed").len(), 1);
    assert_eq!(room.heard(ada, "Summary"), [] as [Json; 0]);

    let sent = room.come_back(ada);
    assert!(sent.iter().any(|m| find(m, "NotAllowed").is_some()), "{sent:?}");
}

#[test]
fn only_the_host_can_end_a_game() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    room.send(ada, IncomingMessage::Host(IncomingHostMessage::End));
    assert_eq!(room.phase(), "Lobby");
}

#[test]
fn the_team_screen_moves_on_by_itself_when_asked_to() {
    let mut options = teams_of(2);
    options.auto_advance = AutoAdvance {
        enabled: true,
        team_display: Some(Duration::from_secs(3)),
        ..AutoAdvance::default()
    };
    let mut room = Room::new(&[choice()], options);
    room.join("Ada");
    room.join("Bea");
    room.next();
    assert!(matches!(room.game.state, State::TeamDisplay));
    assert_eq!(room.heard(room.host, "AutoAdvance")[0]["next"]["remaining"], 3000);

    room.ring();
    assert_eq!(room.phase(), "Unstarted");
}

#[test]
fn teammates_answering_at_once_get_the_points_of_the_answer_they_are_shown() {
    for _ in 0..20 {
        let mut room = Room::new(&[choice()], teams_of(2));
        let ada = room.join("Ada");
        let bea = room.join("Bea");
        room.go_to("Answers");
        room.answer(ada, RIGHT);
        room.answer(bea, IncomingPlayerMessage::IndexAnswer(1));
        room.go_to("AnswersResults");
        room.next();

        let entry = &room.heard(ada, "RecapEntry")[0];
        assert_eq!(entry["points"] != 0, entry["verdict"] == "Correct", "{entry}");
        assert_eq!(entry["answer"], room.heard(bea, "RecapEntry")[0]["answer"]);
    }
}

#[test]
fn a_team_keeps_the_answer_of_someone_removed_since() {
    let mut room = Room::new(&[choice(), choice()], teams_of(2));
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    room.go_to("Answers");
    room.answer(ada, RIGHT);
    room.go_to("AnswersResults");
    room.next();
    room.tell(IncomingHostMessage::Kick("Ada".to_owned()));

    let sent = room.come_back(bea);
    let recap = sent.iter().find_map(|m| find(m, "Recap")).unwrap();
    assert_eq!(recap[0]["verdict"], "Correct", "{recap}");
    assert_eq!(recap[0]["points"], 1000);
}

#[test]
fn someone_removed_from_the_team_screen_is_off_their_teammates_lists() {
    let mut room = Room::new(&[choice()], teams_of(2));
    room.join("Ada");
    let bea = room.join("Bea");
    room.next();
    assert_eq!(room.heard(bea, "Teammates"), [serde_json::json!(["Ada"])]);
    room.forget_sent();

    room.tell(IncomingHostMessage::Kick("Ada".to_owned()));
    assert_eq!(room.heard(bea, "Teammates"), [serde_json::json!([])]);
}

#[test]
fn a_letter_counts_the_same_however_the_keyboard_wrote_it() {
    let (whole, in_parts) = ("caf\u{e9}", "cafe\u{301}");
    for (accepted, typed) in [(whole, in_parts), (in_parts, whole), (in_parts, in_parts)] {
        let question = slide("TypeAnswer", &serde_json::json!({ "answers": [accepted] }));
        let mut room = Room::new(&[question], Options::default());
        let ada = room.join("Ada");
        room.go_to("Answers");
        room.answer(ada, IncomingPlayerMessage::StringAnswer(typed.to_owned()));
        room.go_to("AnswersResults");
        // Pages look for the right answers among the results by the host's spelling.
        let results = &room.heard(room.host, "AnswersResults")[0]["results"];
        assert_eq!(results, &serde_json::json!([[accepted, 1]]));
        room.next();
        assert_eq!(room.heard(ada, "RecapEntry")[0]["verdict"], "Correct");
    }

    let cloud = serde_json::json!({ "mode": "WordCloud", "max_entries": 3, "max_entry_length": 40 });
    let mut room = Room::new(&[slide("FreeText", &cloud)], Options::default());
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    room.go_to("Answers");
    for (player, word) in [(ada, whole), (bea, in_parts)] {
        room.answer(player, IncomingPlayerMessage::StringArrayAnswer(strings(&[word])));
    }
    let results = room.heard(room.host, "AnswersResults")[0]["results"].to_string();
    assert_eq!(results.matches("caf").count(), 1, "{results}");
}

#[test]
fn what_everyone_typed_is_told_to_the_host_alone() {
    let mut room = Room::new(&[type_answer()], Options::default());
    let ada = room.join("Ada");
    let bea = room.join("Bea");
    room.go_to("Answers");
    room.answer(ada, IncomingPlayerMessage::StringAnswer("no".to_owned()));
    room.answer(bea, IncomingPlayerMessage::StringAnswer("yes".to_owned()));

    let everything = serde_json::json!([["no", 1], ["yes", 1]]);
    for again in [false, true] {
        for (id, results) in [(room.host, everything.clone()), (ada, serde_json::json!([]))] {
            if again {
                room.come_back(id);
            }
            let shown = &room.heard(id, "AnswersResults")[0];
            assert_eq!(shown["results"], results);
            assert_eq!(shown["answers"], serde_json::json!(["yes"]));
        }
    }
}

/// Every type of question, the phase that takes its answers, and two answers.
fn answers_to_everything() -> [(Json, &'static str, IncomingPlayerMessage, IncomingPlayerMessage); 10] {
    use IncomingPlayerMessage::{IndexAnswer, IndexArrayAnswer, NumberAnswer, StringAnswer, StringArrayAnswer};

    let several = serde_json::json!({ "answer_mode": "MultipleAnswers", "answers": [
        { "correct": true, "content": { "Text": "a" } },
        { "correct": true, "content": { "Text": "b" } },
        { "correct": false, "content": { "Text": "c" } },
    ] });
    let circle =
        serde_json::json!({ "Ellipse": { "center": { "x": 0.5, "y": 0.5 }, "radius_x": 0.3, "radius_y": 0.3 } });
    let point = |x| IncomingPlayerMessage::PointAnswer { x, y: 0.5 };
    let texts = |items: &[&str]| StringArrayAnswer(strings(items));
    [
        (
            slide("MultipleChoice", &several),
            "Answers",
            IndexArrayAnswer(vec![1, 0]),
            IndexArrayAnswer(vec![0]),
        ),
        (choice(), "Answers", RIGHT, IndexAnswer(1)),
        (
            type_answer(),
            "Answers",
            StringAnswer(" Yes ".to_owned()),
            StringAnswer("no".to_owned()),
        ),
        (
            order(),
            "Answers",
            texts(&["a", "b", "c", "d"]),
            texts(&["b", "a", "c", "d"]),
        ),
        (
            slide(
                "Slider",
                &serde_json::json!({ "range": { "min": 0, "max": 10, "step": 1 }, "correct": 3, "tolerance": 1 }),
            ),
            "Answers",
            NumberAnswer(3.0),
            NumberAnswer(4.0),
        ),
        (
            slide("Pin", &serde_json::json!({ "correct_area": circle })),
            "Answers",
            point(0.5),
            point(0.6),
        ),
        (
            slide(
                "Poll",
                &serde_json::json!({ "answers": [{ "Text": "a" }, { "Text": "b" }], "points_awarded": 0 }),
            ),
            "Answers",
            IndexAnswer(0),
            IndexAnswer(1),
        ),
        (
            slide("Scale", &serde_json::json!({ "scale": "Nps", "points_awarded": 0 })),
            "Answers",
            NumberAnswer(3.0),
            NumberAnswer(4.0),
        ),
        (
            slide(
                "FreeText",
                &serde_json::json!({ "max_entries": 3, "points_awarded": 0 }),
            ),
            "Answers",
            texts(&["sun", " sea "]),
            texts(&["sun"]),
        ),
        (
            slide(
                "Brainstorm",
                &serde_json::json!({ "vote_time_limit": 10_000, "points_awarded": 0 }),
            ),
            "Voting",
            IndexArrayAnswer(vec![0, 1]),
            IndexArrayAnswer(vec![1]),
        ),
    ]
}

/// A page that lost its connection sends its answer again, not knowing that the
/// first copy arrived.
#[test]
fn the_same_answer_again_keeps_its_first_time() {
    for (question, open, first, second) in answers_to_everything() {
        let answered_at = |later: Option<&IncomingPlayerMessage>| {
            let mut room = Room::new(std::slice::from_ref(&question), Options::default());
            let ada = room.join("Ada");
            let bea = room.join("Bea");
            if open == "Voting" {
                room.go_to("Ideas");
                room.answer(bea, IncomingPlayerMessage::StringArrayAnswer(strings(&["swim", "run"])));
            }
            room.go_to(open);
            room.wait(1000);
            room.answer(ada, first.clone());
            room.wait(4000);
            if let Some(later) = later {
                room.leave(ada);
                room.come_back(ada);
                room.answer(ada, later.clone());
            }
            let counted = room.come_back(room.host);
            assert_eq!(
                counted.iter().find_map(|m| find(m, "answered_count")),
                Some(1.into()),
                "{question}"
            );
            let shown = match &room.game.state {
                State::Slide(current) => current.state.player_answers(),
                _ => unreachable!(),
            };
            room.go_to("AnswersResults");
            room.next();
            let given = room.game.recap[0].answers[&ada].clone();
            let points = room.game.score(ada).map(|score| score.points);
            (
                given.answered_at,
                points,
                shown.into_iter().find(|(id, _)| *id == ada).unwrap().1,
            )
        };

        let once = answered_at(None);
        assert_eq!(answered_at(Some(&first)), once, "{question}");
        let changed = answered_at(Some(&second));
        assert!(changed.0 > once.0, "{question}");
        assert_ne!(changed.2, once.2, "{question}");
    }
}

#[test]
fn ideas_sent_again_are_not_added_twice() {
    let mut room = Room::new(
        &[slide(
            "Brainstorm",
            &serde_json::json!({ "max_ideas_per_player": 3, "points_awarded": 0 }),
        )],
        Options::default(),
    );
    let ada = room.join("Ada");
    room.join("Bea");
    room.go_to("Ideas");
    for _ in 0..2 {
        room.answer(ada, IncomingPlayerMessage::StringArrayAnswer(strings(&["swim", "run"])));
        room.wait(1000);
    }
    let sent = room.come_back(room.host);
    assert_eq!(
        sent.iter().find_map(|m| find(m, "ideas")),
        Some(serde_json::json!(["swim", "run"]))
    );
    assert_eq!(sent.iter().find_map(|m| find(m, "answered_count")), Some(1.into()));
}

#[test]
fn whoever_gave_ideas_without_voting_has_answered() {
    let mut room = Room::new(
        &[slide(
            "Brainstorm",
            &serde_json::json!({ "max_ideas_per_player": 3, "points_awarded": 0 }),
        )],
        Options::default(),
    );
    let [ada, bea, cal, dan] = ["Ada", "Bea", "Cal", "Dan"].map(|name| room.join(name));
    room.go_to("Ideas");
    room.answer(
        ada,
        IncomingPlayerMessage::StringArrayAnswer(strings(&["swim", " run "])),
    );
    // An idea that was on the board already is still what this player said.
    room.answer(bea, IncomingPlayerMessage::StringArrayAnswer(strings(&["Swim"])));
    room.go_to("Voting");
    room.answer(bea, IncomingPlayerMessage::IndexArrayAnswer(vec![1]));
    room.answer(cal, IncomingPlayerMessage::IndexArrayAnswer(vec![0]));
    room.go_to("AnswersResults");

    room.tell(IncomingHostMessage::RequestResponses);
    assert_eq!(
        room.heard(room.host, "PlayerResponses"),
        [serde_json::json!([
            { "name": "Ada", "answer": "swim, run", "brainstorm": { "ideas": ["swim", "run"], "votes": [] } },
            { "name": "Bea", "answer": "run", "brainstorm": { "ideas": ["Swim"], "votes": ["run"] } },
            { "name": "Cal", "answer": "swim", "brainstorm": { "ideas": [], "votes": ["swim"] } },
        ])]
    );

    room.next();
    for (id, answer, verdict) in [
        (ada, serde_json::json!("swim, run"), "Recorded"),
        (bea, serde_json::json!("Swim"), "Recorded"),
        (cal, serde_json::json!("swim"), "Recorded"),
        (dan, Json::Null, "Unanswered"),
    ] {
        let entry = &room.heard(id, "RecapEntry")[0];
        assert_eq!((&entry["answer"], &entry["verdict"]), (&answer, &verdict.into()));
    }
}

#[test]
fn only_a_brainstorm_tells_ideas_from_votes() {
    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    room.go_to("Answers");
    room.answer(ada, RIGHT);
    room.tell(IncomingHostMessage::RequestResponses);
    assert_eq!(
        room.heard(room.host, "PlayerResponses"),
        [serde_json::json!([{ "name": "Ada", "answer": "Right" }])]
    );
}

/// The clock on the phones says ten seconds; the server waits a little longer
/// for what was sent just before it ran out.
#[test]
fn an_answer_given_in_the_last_moment_has_time_to_arrive() {
    for (question, open, answer, _) in answers_to_everything() {
        let mut room = Room::new(std::slice::from_ref(&question), Options::default());
        let ada = room.join("Ada");
        let bea = room.join("Bea");
        if open == "Voting" {
            room.go_to("Ideas");
            room.answer(bea, IncomingPlayerMessage::StringArrayAnswer(strings(&["swim", "run"])));
        }
        room.go_to(open);
        let closes = room.alarm.borrow().as_ref().expect("an alarm is set").1;
        let shown = room.come_back(ada).iter().find_map(|m| find(m, "duration")).unwrap();
        let shown = Duration::from_millis(shown.as_u64().unwrap());
        assert_eq!(closes, shown + Duration::from_millis(500), "{question}");

        room.wait(u64::try_from(shown.as_millis()).unwrap() + 200);
        room.answer(ada, answer);
        room.ring();
        assert_eq!(room.phase(), "AnswersResults", "{question}");
        let State::Slide(current) = &room.game.state else {
            unreachable!()
        };
        assert!(
            current.state.player_answers().iter().any(|(id, _)| *id == ada),
            "{question}"
        );
    }

    let mut room = Room::new(&[choice()], Options::default());
    let ada = room.join("Ada");
    room.join("Bea");
    room.go_to("Answers");
    room.wait(10_200);
    room.answer(ada, RIGHT);
    room.ring();
    room.next();
    assert_eq!(
        room.game.score(ada).unwrap().points,
        500,
        "as much as at the last moment"
    );
}

#[test]
fn removing_the_only_one_who_has_not_answered_ends_the_question() {
    for (question, open, answer, _) in answers_to_everything() {
        let mut room = Room::new(std::slice::from_ref(&question), Options::default());
        let ada = room.join("Ada");
        room.join("Bea");
        room.join("Cy");
        if open == "Voting" {
            room.go_to("Ideas");
            room.answer(ada, IncomingPlayerMessage::StringArrayAnswer(strings(&["swim", "run"])));
            // Two are still thinking.
            room.tell(IncomingHostMessage::Kick("Cy".to_owned()));
            assert_eq!(room.phase(), "Ideas");
            room.tell(IncomingHostMessage::Kick("Bea".to_owned()));
            assert_eq!(room.phase(), "Voting");
            room.join("Bea");
        } else {
            room.go_to(open);
            room.tell(IncomingHostMessage::Kick("Cy".to_owned()));
        }
        room.answer(ada, answer);
        assert_eq!(room.phase(), open, "{question}");
        room.tell(IncomingHostMessage::Kick("Bea".to_owned()));
        assert_eq!(room.phase(), "AnswersResults", "{question}");

        // The results are the host's to leave, whoever goes.
        room.join("Dee");
        room.tell(IncomingHostMessage::Kick("Dee".to_owned()));
        assert_eq!(room.phase(), "AnswersResults", "{question}");
    }
}

#[test]
fn things_to_put_in_order_are_not_dealt_in_order() {
    for (answers, may_be_in_order) in [(vec!["a", "b", "c"], false), (vec!["a", "b"], true)] {
        let question = slide(
            "Order",
            &serde_json::json!({ "answers": answers, "axis_labels": { "from": null, "to": null } }),
        );
        let mut in_order = 0;
        for seed in 0..60 {
            let mut room = Room::new(std::slice::from_ref(&question), Options::default());
            room.seed = seed;
            room.join("Ada");
            room.go_to("Answers");
            let dealt = &room.heard(room.host, "AnswersAnnouncement")[0]["answers"];
            in_order += usize::from(*dealt == serde_json::json!(answers));
        }
        assert_eq!(in_order > 0, may_be_in_order, "{answers:?}: {in_order}");
    }
}

#[test]
fn several_choices_are_told_in_the_order_shown() {
    let (question, _, backwards, _) = answers_to_everything()[0].clone();
    let mut room = Room::new(&[question], Options::default());
    let ada = room.join("Ada");
    room.go_to("Answers");
    room.answer(ada, backwards);
    room.tell(IncomingHostMessage::RequestResponses);
    assert_eq!(room.heard(room.host, "PlayerResponses")[0][0]["answer"], "a, b");
}

#[test]
fn ideas_that_look_alike_are_one_idea() {
    let mut room = Room::new(
        &[slide("Brainstorm", &serde_json::json!({ "points_awarded": 0 }))],
        Options::default(),
    );
    let players = ["Ada", "Bea", "Cal", "Dan"].map(|name| room.join(name));
    room.go_to("Ideas");
    for (player, idea) in players
        .into_iter()
        .zip(["Don\u{2019}t  litter", "don't litter", "\u{200B}"])
    {
        room.answer(player, IncomingPlayerMessage::StringArrayAnswer(strings(&[idea])));
    }
    let board = room.come_back(room.host).iter().find_map(|m| find(m, "ideas"));
    assert_eq!(board, Some(serde_json::json!(["Don\u{2019}t  litter"])));
}

/// Letters outside English take two bytes or more, and count as one all the same.
#[test]
fn a_question_may_be_as_long_in_any_alphabet() {
    let settings = crate::settings::Settings::default();
    let title = "\u{9898}".repeat(settings.question.max_title_length);
    let answer = "\u{0639}".repeat(settings.answer_text.max_length);
    let content = |text: &str| serde_json::json!({ "correct": true, "content": { "Text": text } });
    let quiz = |title: &str, answer: &str| -> crate::fuiz::config::Fuiz {
        serde_json::from_value(serde_json::json!({ "title": "Quiz", "slides": [
            slide("MultipleChoice", &serde_json::json!({ "title": title, "answers": [content(answer), content("b")] })),
            slide("Poll", &serde_json::json!({ "answers": [{ "Text": answer }, { "Text": "b" }], "points_awarded": 0 })),
        ] }))
        .unwrap()
    };
    let check = |quiz: crate::fuiz::config::Fuiz| garde::Validate::validate_with(&quiz, &settings);
    check(quiz(&title, &answer)).unwrap();
    assert!(check(quiz(&format!("{title}!"), &answer)).is_err());
    assert!(check(quiz(&title, &format!("{answer}!"))).is_err());
}
