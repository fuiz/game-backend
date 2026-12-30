//! Random games, held after every step to what must be true of any game.
//!
//! People join, leave and come back, answer out of turn or with nonsense, alarms
//! ring late or twice, and the game is saved and restored in between. Whatever
//! happens, everyone has to be looking at the screen the game is on, and the
//! scores told to players, to the host and in the recap have to agree.
//!
//! `GAMES`, `GAME_STEPS` and `GAME_SEED` widen or pin the search, e.g.
//! `GAMES=20000 cargo test --release --features serializable --test random_games`.

mod common;

use std::{cell::RefCell, collections::BTreeMap, rc::Rc, time::Duration};

use common::{SampledTick, host_screen};
use fuiz::{
    AlarmMessage, SyncMessage, UpdateMessage,
    game::{Game, IncomingHostMessage, IncomingMessage, State},
    session::Tunnel,
    settings::Settings,
    time::Timestamp,
    wal::{Event, apply},
    watcher::{Id, ValueKind},
};
use serde_json::{Value as Json, json};

/// What each open connection was sent, in order.
type Lines = Rc<RefCell<BTreeMap<Id, Vec<Json>>>>;

#[derive(Clone)]
struct Line {
    id: Id,
    lines: Lines,
}

impl Line {
    fn push(&self, message: Json) {
        if let Some(line) = self.lines.borrow_mut().get_mut(&self.id) {
            line.push(message);
        }
    }
}

impl Tunnel for Line {
    fn send_message(&self, message: &UpdateMessage) {
        self.push(serde_json::to_value(message).expect("update messages serialize"));
    }

    fn send_state(&self, message: &SyncMessage) {
        self.push(serde_json::to_value(message).expect("sync messages serialize"));
    }

    fn close(self) {
        self.push(json!("closed"));
    }
}

/// Splits `{"Game": {"Score": {..}}}` into its two names and what is inside.
fn parts(message: &Json) -> (&str, &str, &Json) {
    const NOTHING: &Json = &Json::Null;
    let Some((kind, inner)) = message.as_object().and_then(|fields| fields.iter().next()) else {
        return ("", message.as_str().unwrap_or_default(), NOTHING);
    };
    match inner.as_object().and_then(|fields| fields.iter().next()) {
        Some((name, body)) => (kind, name, body),
        None => (kind, inner.as_str().unwrap_or_default(), NOTHING),
    }
}

/// What a page shows after everything it heard, the way the website works it out.
#[derive(Debug, Default, Clone)]
struct Page {
    screen: String,
    body: Json,
    name: Option<String>,
    team: Option<String>,
    teammates: Vec<String>,
    recap: BTreeMap<u64, Json>,
    out: bool,
    /// Someone was removed since: what the screen says of them stays until the next.
    outdated: bool,
}

impl Page {
    fn hear(&mut self, message: &Json) {
        let (kind, what, body) = parts(message);
        match (kind, what) {
            ("", "closed") | ("Game", "Kicked" | "CannotJoin") => self.out = true,
            ("Game", "NameAssign") => self.name = body.as_str().map(str::to_owned),
            ("Game", "Teammates") => self.teammates = strings(body),
            ("Game", "Recap") => {
                self.recap = body
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|entry| (entry["index"].as_u64().unwrap(), entry.clone()))
                    .collect();
            }
            ("Game", "RecapEntry") => {
                self.recap.insert(body["index"].as_u64().unwrap(), body.clone());
            }
            ("Game", "PlayerJoined") => {
                let roster = self.body.as_array_mut().expect("the host has a roster");
                roster.retain(|name| name != body);
                roster.push(body.clone());
            }
            ("Game", "PlayerLeft") => {
                let roster = self.body.as_array_mut().expect("the host has a roster");
                roster.retain(|name| name != body);
            }
            ("Game", "TeammateSelected") => {
                let selected = self.body["selected"].as_array_mut().expect("the picker is up");
                selected.retain(|name| *name != body["name"]);
                selected.push(body["name"].clone());
            }
            ("Game", "TeammateDeselected") => {
                let selected = self.body["selected"].as_array_mut().expect("the picker is up");
                selected.retain(|name| *name != body["name"]);
            }
            (
                "Game",
                "NameError"
                | "TeammateSuggestions"
                | "IdAssign"
                | "PlayerResponses"
                | "TeamRosters"
                | "AutoAdvance"
                | "Metainfo"
                | "Presentation",
            )
            | (_, "AnswersCount" | "IdeaAdded") => {}
            _ => {
                if what == "FindTeam" {
                    self.team = body.as_str().map(str::to_owned);
                }
                self.screen = format!("{kind} {what}");
                self.body = body.clone();
                self.outdated = false;
            }
        }
    }
}

fn strings(list: &Json) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

fn pick<'a, T>(rng: &mut fastrand::Rng, from: &'a [T]) -> &'a T {
    &from[rng.usize(..from.len())]
}

fn random_slide(rng: &mut fastrand::Rng) -> Json {
    let points = *pick(rng, &[0, 1, 999, 1000, 2000]);
    let step = *pick(rng, &[0.1, 0.5, 1.0, 3.0]);
    let (kind, own) = match rng.u8(..11) {
        0 | 1 => {
            let answers: Vec<Json> = (0..rng.usize(1..=8))
                .map(|i| json!({ "content": { "Text": format!("choice {i}") }, "correct": rng.bool() }))
                .collect();
            ("MultipleChoice", json!({ "answers": answers }))
        }
        2 | 3 => (
            "TypeAnswer",
            json!({ "case_sensitive": rng.bool(), "answers": ["Straße", "hello", " é "] }),
        ),
        4 => (
            "Slider",
            json!({ "range": { "min": -1.5, "max": 7.0, "step": step }, "correct": 3.0, "tolerance": 0.7, "unit": "km" }),
        ),
        5 => {
            let circle = json!({ "Ellipse": { "center": { "x": 0.5, "y": 0.5 }, "radius_x": 0.3, "radius_y": 0.3 } });
            let area = if points > 0 { circle } else { Json::Null };
            ("Pin", json!({ "correct_area": area }))
        }
        6 => (
            "Order",
            json!({ "axis_labels": { "from": "", "to": null }, "answers": ["a", "b", "b", "c"] }),
        ),
        7 => (
            "Poll",
            json!({ "answers": [{ "Text": "yes" }, { "Text": "no" }], "points_awarded": 0 }),
        ),
        8 => (
            "FreeText",
            json!({ "mode": *pick(rng, &["WordCloud", "OpenEnded"]), "max_entries": 2, "max_entry_length": 20,
                "points_awarded": 0 }),
        ),
        9 => (
            "Brainstorm",
            json!({ "idea_time_limit": 10_000, "vote_time_limit": null, "max_ideas_per_player": 2,
                "max_votes_per_player": 2, "max_idea_length": 20, "points_awarded": 0 }),
        ),
        _ => {
            let duration = if rng.bool() { json!(5000) } else { Json::Null };
            return json!({ "InfoSlide": { "title": "info", "duration": duration } });
        }
    };
    let times = [Json::Null, json!(0), json!(3000)];
    let mut slide = json!({
        "title": "question", "points_awarded": points,
        "introduce_slide": pick(rng, &times), "introduce_question": pick(rng, &times),
    });
    if kind != "Brainstorm" {
        slide["time_limit"] = pick(rng, &[Json::Null, json!(5000), json!(30_000)]).clone();
    }
    for (key, value) in own.as_object().unwrap() {
        slide[key] = value.clone();
    }
    json!({ kind: slide })
}

const WORDS: &[&str] = &[
    "",
    " ",
    "a",
    "b",
    "c",
    "é",
    "e\u{301}",
    "HELLO",
    "hello",
    "STRASSE",
    "straße",
    "\u{202e}abc",
    "👨‍👩‍👧‍👦",
    "\0",
    "’",
    "Ⅷ",
    "ﬁ",
    "مرحبا",
];

/// Something a page, or whoever pretends to be one, may send.
fn random_message(rng: &mut fastrand::Rng, names: &[String], game: &Game) -> String {
    let word = |rng: &mut fastrand::Rng| (*pick(rng, WORDS)).to_owned();
    let name = |rng: &mut fastrand::Rng| match rng.u8(..5) {
        0 => word(rng),
        1 => format!("{}{}", word(rng), rng.u8(..20)),
        _ => names.get(rng.usize(..names.len().max(1))).cloned().unwrap_or_default(),
    };
    let number = |rng: &mut fastrand::Rng| {
        pick(
            rng,
            &[
                json!(0),
                json!(3),
                json!(3.04),
                json!(-1.5),
                json!(1e308),
                json!(-1e308),
                json!(5e-324),
                Json::Null,
            ],
        )
        .clone()
    };
    let index = |rng: &mut fastrand::Rng| if rng.u8(..20) == 0 { usize::MAX } else { rng.usize(..9) };
    let many = |rng: &mut fastrand::Rng| 0..rng.usize(..6);
    match rng.u8(..12) {
        0..3 => json!({ "Player": { "IndexAnswer": index(rng) } }),
        3 => json!({ "Player": { "IndexArrayAnswer": many(rng).map(|_| index(rng)).collect::<Vec<_>>() } }),
        4 => json!({ "Player": { "StringAnswer": word(rng) } }),
        5 => {
            let order = if rng.bool() {
                vec!["a".to_owned(), "b".to_owned(), "b".to_owned(), "c".to_owned()]
            } else {
                many(rng).map(|_| word(rng)).collect()
            };
            json!({ "Player": { "StringArrayAnswer": order } })
        }
        6 => json!({ "Player": { "NumberAnswer": number(rng) } }),
        7 => json!({ "Player": { "PointAnswer": { "x": number(rng), "y": number(rng) } } }),
        8 => json!({ "Player": { "SearchTeammate": name(rng) } }),
        9 => json!({ "Player": { "DeselectTeammate": name(rng) } }),
        10 => json!({ "Unassigned": { "NameRequest": name(rng) } }),
        _ => json!({ "Host": match rng.u8(..7) {
            0 => json!({ "Kick": name(rng) }),
            1 => json!({ "Lock": rng.u8(..4) == 0 }),
            2 => json!("RequestResponses"),
            3 => json!("RequestTeamRosters"),
            4 => json!({ "AutoAdvance": rng.bool() }),
            5 if rng.u8(..8) == 0 => json!("End"),
            _ => json!({ "Next": host_screen(game) }),
        } }),
    }
    .to_string()
}

struct Table {
    game: Game,
    lines: Lines,
    pages: BTreeMap<Id, Page>,
    host: Id,
    now: u64,
    alarm: Option<(AlarmMessage, u64)>,
}

impl Table {
    fn apply(&mut self, event: &Event, seed: u64) {
        let lines = Rc::clone(&self.lines);
        let mut alarm = None;
        let tick = SampledTick::at(Timestamp::from_nanos_since_epoch(self.now), seed);
        let admitted = apply(
            &mut self.game,
            event,
            tick,
            |message: AlarmMessage, delay: Duration| {
                assert!(alarm.is_none(), "two alarms from one event");
                alarm = Some((message, delay));
            },
            |id: Id| {
                lines.borrow().contains_key(&id).then(|| Line {
                    id,
                    lines: Rc::clone(&lines),
                })
            },
        );
        if let Some((message, delay)) = alarm {
            self.alarm = Some((message, self.now + u64::try_from(delay.as_nanos()).unwrap()));
        }
        for (id, sent) in self.lines.borrow_mut().iter_mut() {
            let page = self.pages.get_mut(id).unwrap();
            for message in sent.drain(..) {
                page.hear(&message);
            }
        }
        if admitted.is_err()
            && let Event::Joined(id) | Event::Rejoined(id) = event
        {
            self.disconnect(*id);
        }
        // The page gives up on a game that turned it away.
        let out: Vec<Id> = self
            .pages
            .iter()
            .filter(|(_, page)| page.out)
            .map(|(id, _)| *id)
            .collect();
        for id in out {
            self.pages.remove(&id);
            self.lines.borrow_mut().remove(&id);
            self.apply(&Event::Left(id), seed);
        }
    }

    fn connect(&mut self, id: Id) {
        self.lines.borrow_mut().insert(id, Vec::new());
        self.pages.insert(id, Page::default());
    }

    fn disconnect(&mut self, id: Id) {
        self.lines.borrow_mut().remove(&id);
        self.pages.remove(&id);
    }

    /// What `id` would be shown on connecting again, taken without doing so.
    fn fresh(&self, id: Id, kind: ValueKind) -> (String, Json) {
        let lines = Rc::clone(&self.lines);
        let state = self
            .game
            .state_message(Timestamp::from_nanos_since_epoch(self.now), id, kind, |id: Id| {
                lines.borrow().contains_key(&id).then(|| Line {
                    id,
                    lines: Rc::clone(&lines),
                })
            });
        let state = serde_json::to_value(&state).unwrap();
        let (kind, what, body) = parts(&state);
        (format!("{kind} {what}"), body.clone())
    }

    fn check(&self) {
        let players: Vec<(&Id, &Page)> = self
            .pages
            .iter()
            .filter(|(id, page)| **id != self.host && page.name.is_some())
            .collect();

        for (&id, page) in &self.pages {
            let kind = if id == self.host {
                ValueKind::Host
            } else if page.name.is_some() {
                ValueKind::Player
            } else {
                assert!(
                    matches!(page.screen.as_str(), "Game NameChoose" | "Game NotAllowed"),
                    "without a name: {page:?}"
                );
                continue;
            };
            let (screen, body) = self.fresh(id, kind);
            assert_eq!(page.screen, screen, "{kind:?} is on another screen: {page:?}");
            // The host's page is done with the game once it has the summary.
            if page.outdated || id == self.host && screen == "Game Summary" {
                continue;
            }
            // An update leaves out what the page knows; what it does say has to hold.
            if let (Some(shown), Some(now)) = (page.body.as_object(), body.as_object()) {
                for (key, value) in shown {
                    // These run on, or are counted live.
                    if matches!(
                        key.as_str(),
                        "duration" | "answered_count" | "ideas" | "own_ideas" | "own_entries"
                    ) {
                        continue;
                    }
                    // Who on a team sees which answer depends on who is connected.
                    if key == "answers" && page.team.is_some() && screen.ends_with("AnswersAnnouncement") {
                        continue;
                    }
                    assert_eq!(Some(value), now.get(key), "{kind:?} sees another {key} on {screen}");
                }
            } else if screen == "Game WaitingScreen" {
                let sorted = |list: &Json| {
                    let mut names = strings(list);
                    names.sort();
                    names
                };
                assert_eq!(sorted(&page.body), sorted(&body), "the lobby lists other people");
            } else if screen != "Game WaitingCount" {
                assert_eq!(page.body, body, "{kind:?} on {screen}");
            }
        }

        // Without the alarm that ends a countdown the game would stand still at zero.
        let (screen, body) = self.fresh(self.host, ValueKind::Host);
        if let Some(left) = body["duration"].as_u64() {
            let (_, due) = self.alarm.as_ref().unwrap_or_else(|| panic!("nothing ends {screen}"));
            // Answers sent just before zero get half a second more to arrive.
            let due = due.saturating_sub(self.now) / 1_000_000;
            assert!(
                (left..=left + 500).contains(&due),
                "{screen}: {left} left, over in {due}"
            );
        }

        if !matches!(self.game.state, State::WaitingScreen) {
            Self::check_teams(&players);
        }
        self.check_scores(&players);
    }

    fn check_teams(players: &[(&Id, &Page)]) {
        // Only that screen lists a team's members.
        for (_, page) in players.iter().filter(|(_, page)| page.screen == "Game FindTeam") {
            let Some(team) = &page.team else { continue };
            for (_, other) in players.iter().filter(|(_, other)| other.team.as_ref() == Some(team)) {
                assert_eq!(
                    page.name == other.name,
                    !page.teammates.contains(other.name.as_ref().unwrap())
                );
            }
        }
        let with_team = players.iter().filter(|(_, page)| page.team.is_some()).count();
        assert!(
            with_team == 0 || with_team == players.len(),
            "someone has no team: {players:?}"
        );
    }

    fn check_scores(&self, players: &[(&Id, &Page)]) {
        let Some(host) = self.pages.get(&self.host) else { return };
        let standings: Option<Vec<(String, u64)>> = match host.screen.as_str() {
            "Game Leaderboard" => Some(serde_json::from_value(host.body["leaderboard"]["current"].clone()).unwrap()),
            "Game Summary" => {
                let results: Vec<(String, Vec<u64>)> =
                    serde_json::from_value(host.body["Host"]["results"].clone()).unwrap();
                assert_eq!(host.body["Host"]["player_count"], results.len());
                for (right, wrong) in
                    serde_json::from_value::<Vec<(usize, usize)>>(host.body["Host"]["stats"].clone()).unwrap()
                {
                    assert!(right + wrong <= results.len());
                }
                Some(
                    results
                        .into_iter()
                        .map(|(name, points)| (name, points.iter().sum()))
                        .collect(),
                )
            }
            _ => None,
        };
        let Some(mut standings) = standings.filter(|_| !host.outdated) else {
            return;
        };
        if host.screen == "Game Summary" {
            standings.sort_by_key(|(_, points)| std::cmp::Reverse(*points));
        }
        assert!(standings.is_sorted_by(|(_, a), (_, b)| a >= b), "{standings:?}");
        for (_, page) in players.iter().filter(|(_, page)| !page.outdated) {
            let score = if host.screen == "Game Summary" {
                &page.body["Player"]["score"]
            } else {
                &page.body["score"]
            };
            let shown: Option<u64> = page
                .recap
                .values()
                .map(|entry| entry["points"].as_u64())
                .sum::<Option<u64>>();
            if score.is_null() {
                // Joined since, or the game keeps its scores to itself.
                assert!(shown.is_none_or(|total| total == 0), "{page:?}");
                continue;
            }
            let name = page.team.as_ref().or(page.name.as_ref()).unwrap();
            let points = score["points"].as_u64().unwrap();
            assert_eq!(
                standings
                    .iter()
                    .find(|(other, _)| other == name)
                    .map(|(_, points)| *points),
                Some(points),
                "{name} is told another score than the host: {standings:?}"
            );
            assert_eq!(shown, Some(points), "the recap adds up to something else: {page:?}");
            let ahead: Vec<u64> = standings
                .iter()
                .map(|(_, other)| *other)
                .filter(|other| *other > points)
                .collect();
            assert_eq!(score["position"], ahead.len(), "{name} in {standings:?}");
            assert_eq!(score["behind"].as_u64(), ahead.last().map(|next| next - points));
            let level = standings.iter().filter(|(_, other)| *other == points).count();
            assert_eq!(score["tied"].as_bool().unwrap_or_default(), level > 1);
        }
        if host.screen == "Game Summary" {
            Self::check_verdicts(players);
        }
    }

    /// Points go with the verdict next to them.
    fn check_verdicts(players: &[(&Id, &Page)]) {
        for (_, page) in players {
            for entry in page.recap.values().filter(|entry| entry["points"].is_u64()) {
                let points = entry["points"].as_u64().unwrap();
                match entry["verdict"].as_str().unwrap() {
                    "Correct" | "Partial" => {}
                    verdict => assert_eq!(points, 0, "{verdict}: {entry}"),
                }
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn play(seed: u64, steps: usize) {
    let mut rng = fastrand::Rng::with_seed(seed);
    let slides: Vec<Json> = (0..rng.usize(1..6)).map(|_| random_slide(&mut rng)).collect();
    let teams = match rng.u8(..4) {
        0 => json!({ "size": rng.usize(1..=4), "assign_random": true }),
        1 => json!({ "size": rng.usize(1..=4), "assign_random": false }),
        _ => Json::Null,
    };
    let delay = |rng: &mut fastrand::Rng| if rng.bool() { json!(2000) } else { Json::Null };
    let options = json!({
        "random_names": if rng.u8(..5) == 0 { json!({ "Petname": 2 }) } else { Json::Null },
        "show_answers": rng.bool(), "no_leaderboard": rng.u8(..5) == 0, "teams": teams,
        "ignore_speed": rng.bool(),
        "auto_advance": { "enabled": rng.bool(), "team_display": delay(&mut rng), "results": delay(&mut rng),
            "leaderboard": delay(&mut rng), "info_slide": delay(&mut rng) },
    });
    let new_id = |rng: &mut fastrand::Rng| -> Id {
        let n = rng.u128(..);
        serde_json::from_value(json!(format!(
            "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
            (n >> 96) as u32,
            (n >> 80) as u16,
            (n >> 64) as u16 & 0xfff,
            (n >> 48) as u16 & 0xfff,
            n as u64 & 0xffff_ffff_ffff
        )))
        .unwrap()
    };
    let host = new_id(&mut rng);
    let mut table = Table {
        game: Game::new(
            serde_json::from_value(json!({ "title": "random", "slides": slides })).unwrap(),
            serde_json::from_value(options).unwrap(),
            host,
            &Settings::default(),
        ),
        lines: Lines::default(),
        pages: BTreeMap::new(),
        host,
        now: 1_750_000_000_000_000_000,
        alarm: None,
    };
    table.connect(host);
    table.apply(&Event::Rejoined(host), 0);

    let mut known = vec![host];
    let mut names: Vec<String> = Vec::new();
    let mut rung: Vec<AlarmMessage> = Vec::new();
    for _ in 0..steps {
        // Often no time passes: the worker's clock stands still while it works.
        if rng.bool() {
            table.now += rng.u64(..3000) * 1_000_000;
        }
        let event = match rng.u8(..100) {
            // The servers let nobody new into a game that is over.
            0..10 if !matches!(table.game.state, State::Done) => {
                let id = new_id(&mut rng);
                known.push(id);
                table.connect(id);
                table.apply(&Event::Joined(id), rng.u64(..));
                let name = format!("{}{}", pick(&mut rng, WORDS), known.len());
                let request = json!({ "Unassigned": { "NameRequest": name } });
                names.push(name);
                Event::Received(id, serde_json::from_value(request).unwrap())
            }
            10..15 => {
                let id = *pick(&mut rng, &known);
                table.disconnect(id);
                Event::Left(id)
            }
            15..25 => {
                let id = *pick(&mut rng, &known);
                if matches!(table.game.state, State::Done) && !table.game.watchers.has_watcher(id) {
                    continue;
                }
                table.connect(id);
                Event::Rejoined(id)
            }
            25..29 => {
                let bytes = {
                    let mut out = Vec::new();
                    ciborium::into_writer(&table.game, &mut out).unwrap();
                    out
                };
                table.game = ciborium::from_reader(bytes.as_slice()).unwrap();
                table.check();
                continue;
            }
            29..32 => match rung.get(rng.usize(..rung.len().max(1))) {
                Some(old) => Event::Alarm(old.clone()),
                None => continue,
            },
            32..45 => match table.alarm.take() {
                Some((message, due)) => {
                    table.now = table.now.max(due);
                    rung.push(message.clone());
                    Event::Alarm(message)
                }
                None => continue,
            },
            45..60 => {
                let next = json!({ "Host": { "Next": host_screen(&table.game) } });
                Event::Received(host, serde_json::from_value(next).unwrap())
            }
            _ => {
                let text = random_message(&mut rng, &names, &table.game);
                let Ok(message) = serde_json::from_str::<IncomingMessage>(&text) else {
                    continue;
                };
                let from = if text.starts_with(r#"{"Host"#) && rng.u8(..10) > 0 {
                    host
                } else {
                    *pick(&mut rng, &known)
                };
                Event::Received(from, message)
            }
        };
        if let Event::Received(from, IncomingMessage::Host(asked)) = &event
            && *from == host
        {
            match asked {
                IncomingHostMessage::Kick(_) => {
                    table.pages.values_mut().for_each(|page| page.outdated = true);
                }
                // Without results to show, the host's page leaves by itself.
                IncomingHostMessage::End => table.disconnect(host),
                _ => {}
            }
        }
        table.apply(&event, rng.u64(..));
        let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| table.check()));
        assert!(checked.is_ok(), "after {event:?}");
    }
}

#[test]
fn everyone_sees_the_same_game_whatever_happens() {
    let setting = |name: &str| std::env::var(name).ok().and_then(|value| value.parse::<u64>().ok());
    let steps = setting("GAME_STEPS").unwrap_or(150);
    let seeds = match setting("GAME_SEED") {
        Some(seed) => seed..seed + 1,
        None => 0..setting("GAMES").unwrap_or(100),
    };
    let failed: Vec<u64> = seeds
        .filter(|&seed| std::panic::catch_unwind(|| play(seed, usize::try_from(steps).unwrap())).is_err())
        .collect();
    assert!(
        failed.is_empty(),
        "{} games went wrong, seeds {:?}",
        failed.len(),
        &failed[..failed.len().min(10)]
    );
}
