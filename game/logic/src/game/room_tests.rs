//! Whole games played over fake connections: a host and players who join,
//! answer, drop off and come back.

use std::{cell::RefCell, sync::Arc, sync::Mutex, time::Duration};

use rustc_hash::FxHashMap;
use serde_json::Value as Json;

use super::*;
use crate::{session::Tunnel, tick::testing::TestRng, time::Timestamp};

/// A clock that stands where the test puts it.
#[derive(Clone, Copy)]
struct At(u64);

impl Tick for At {
    type Rng = TestRng;

    fn now(self) -> Timestamp {
        Timestamp::from_nanos_since_epoch(self.0)
    }

    fn rng(self) -> TestRng {
        TestRng::seeded(7)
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
            .add_unassigned(id, At(self.now), |id| lines.get(&id).cloned())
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
            .rejoin(id, At(self.now), |id| lines.get(&id).cloned())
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
            At(self.now),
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
            At(self.now),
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
        .add_unassigned(id, At(room.now), |id| lines.get(&id).cloned())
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

    let shown = serde_json::to_string(&room.heard(ada, "AnswersResults")).unwrap();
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
