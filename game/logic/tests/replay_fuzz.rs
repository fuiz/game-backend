//! Randomised games checked against a copy rebuilt mid-game from a snapshot.
//!
//! The Cloudflare object keeps the live game in memory and, after an eviction,
//! rebuilds it from its latest snapshot plus the entries logged since. A
//! rebuilt game that differs from the one players were looking at strands
//! them: the host's "Next" names a screen the server is no longer on, and it
//! is ignored. This plays random games, evicts at a random point, then feeds
//! every later event to both copies and requires them to say the same things
//! to everyone and end up in the same state.
//!
//! `FUZZ_RUNS`, `FUZZ_STEPS` and `FUZZ_SEED` widen or pin the search, e.g.
//! `FUZZ_RUNS=5000 cargo test --release --features serializable --test replay_fuzz`.

mod common;

use common::SampledTick;
use fuiz::time::Timestamp;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use ciborium::Value as Cbor;
use fuiz::{
    AlarmMessage, SyncMessage, UpdateMessage,
    fuiz::{
        common::SlideStateManager,
        config::{Fuiz, SlideState},
    },
    game::{
        Game, HostScreen, IncomingGhostMessage, IncomingHostMessage, IncomingMessage, IncomingPlayerMessage,
        IncomingUnassignedMessage, Options, SlidePosition, State,
    },
    session::Tunnel,
    settings::Settings,
    wal::{Event, Replay, apply},
    watcher::Id,
};
use rustc_hash::FxHashSet;

/// Every message a watcher was sent, in order.
type Outbox = Rc<RefCell<BTreeMap<Id, Vec<String>>>>;

#[derive(Clone)]
struct Recorder {
    id: Id,
    outbox: Outbox,
}

impl Tunnel for Recorder {
    fn send_message(&self, message: &UpdateMessage) {
        let json = serde_json::to_string(message).expect("update messages serialize");
        self.outbox.borrow_mut().entry(self.id).or_default().push(json);
    }

    fn send_state(&self, state: &SyncMessage) {
        let json = serde_json::to_string(state).expect("sync messages serialize");
        self.outbox.borrow_mut().entry(self.id).or_default().push(json);
    }

    fn close(self) {
        self.outbox
            .borrow_mut()
            .entry(self.id)
            .or_default()
            .push("<closed>".to_string());
    }
}

fn host_screen(game: &Game) -> HostScreen {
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

fn encode(game: &Game) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(game, &mut out).expect("game serializes");
    out
}

/// The persisted form with map entries sorted, so two games holding the same
/// data compare equal however their hash maps happen to iterate.
fn canonical(game: &Game) -> Cbor {
    fn sort(value: Cbor) -> Cbor {
        match value {
            Cbor::Map(entries) => {
                let mut entries: Vec<(Cbor, Cbor)> = entries
                    .into_iter()
                    .map(|(k, v)| {
                        let v = sort(v);
                        // Hash sets and the name table persist as arrays in hash order.
                        let v = match (k.as_text(), v) {
                            (Some("cleaned_answers" | "map"), Cbor::Array(mut items)) => {
                                items.sort_by_key(|item| format!("{item:?}"));
                                Cbor::Array(items)
                            }
                            (_, v) => v,
                        };
                        (sort(k), v)
                    })
                    .collect();
                entries.sort_by_key(|(k, _)| format!("{k:?}"));
                Cbor::Map(entries)
            }
            Cbor::Array(items) => Cbor::Array(items.into_iter().map(sort).collect()),
            Cbor::Tag(tag, inner) => Cbor::Tag(tag, Box::new(sort(*inner))),
            other => other,
        }
    }
    sort(ciborium::from_reader(encode(game).as_slice()).expect("game decodes as cbor"))
}

/// The first place two canonical forms disagree, as a path into the value.
fn diff(a: &Cbor, b: &Cbor, path: &str) -> Option<String> {
    match (a, b) {
        (Cbor::Map(x), Cbor::Map(y)) => {
            for ((ka, va), (kb, vb)) in x.iter().zip(y) {
                if ka != kb {
                    return Some(format!("{path}: key {ka:?} vs {kb:?}"));
                }
                if let Some(d) = diff(
                    va,
                    vb,
                    &format!("{path}.{}", ka.as_text().map_or(format!("{ka:?}"), str::to_owned)),
                ) {
                    return Some(d);
                }
            }
            (x.len() != y.len()).then(|| format!("{path}: {} vs {} entries", x.len(), y.len()))
        }
        (Cbor::Array(x), Cbor::Array(y)) => {
            for (i, (va, vb)) in x.iter().zip(y).enumerate() {
                if let Some(d) = diff(va, vb, &format!("{path}[{i}]")) {
                    return Some(d);
                }
            }
            (x.len() != y.len()).then(|| format!("{path}: {} vs {} items", x.len(), y.len()))
        }
        (Cbor::Tag(_, x), Cbor::Tag(_, y)) => diff(x, y, path),
        _ => (a != b).then(|| format!("{path}: {a:?} vs {b:?}")),
    }
}

/// Slides as the website's picker adds them, each then randomly retimed.
const SLIDES: &[&str] = &[
    r#"{ "MultipleChoice": { "title": "q", "introduce_question": 5000, "time_limit": 30000, "points_awarded": 1000,
        "answers": [ { "content": { "Text": "a" }, "correct": true }, { "content": { "Text": "b" }, "correct": false },
                     { "content": { "Text": "c" }, "correct": true } ] } }"#,
    r#"{ "MultipleChoice": { "title": "q", "introduce_question": 5000, "time_limit": 30000, "points_awarded": 1000,
        "answers": [] } }"#,
    r#"{ "TypeAnswer": { "title": "q", "introduce_question": 5000, "time_limit": 60000, "points_awarded": 1000,
        "case_sensitive": false, "answers": ["hello", "a"] } }"#,
    r#"{ "Slider": { "title": "q", "introduce_question": 5000, "time_limit": 30000, "points_awarded": 1000,
        "range": { "min": 0, "max": 100, "step": 1 }, "correct": 50, "tolerance": 5 } }"#,
    r#"{ "Pin": { "title": "q", "introduce_question": 5000, "time_limit": 30000, "points_awarded": 1000,
        "correct_area": { "Ellipse": { "center": { "x": 0.5, "y": 0.5 }, "radius_x": 0.12, "radius_y": 0.18 } } } }"#,
    r#"{ "Order": { "title": "q", "introduce_question": 5000, "time_limit": 60000, "points_awarded": 1000,
        "axis_labels": { "from": "", "to": "" }, "answers": ["a", "b", "c"] } }"#,
    r#"{ "Poll": { "title": "q", "introduce_question": 5000, "time_limit": 30000, "points_awarded": 0,
        "answers": [ { "Text": "Yes" }, { "Text": "No" } ] } }"#,
    r#"{ "Scale": { "title": "q", "introduce_question": 5000, "time_limit": 30000, "points_awarded": 0,
        "min": 1, "max": 5, "style": "Agreement", "labels": {} } }"#,
    r#"{ "Pin": { "title": "q", "introduce_question": 5000, "time_limit": 30000, "points_awarded": 0, "correct_area": null } }"#,
    r#"{ "FreeText": { "title": "q", "introduce_question": 5000, "time_limit": 60000, "points_awarded": 0,
        "mode": "WordCloud", "max_entries": 3, "max_entry_length": 40 } }"#,
    r#"{ "FreeText": { "title": "q", "introduce_question": 5000, "time_limit": 60000, "points_awarded": 0,
        "mode": "OpenEnded", "max_entries": 1, "max_entry_length": 200 } }"#,
    r#"{ "Brainstorm": { "title": "q", "introduce_question": 5000, "idea_time_limit": 120000, "vote_time_limit": 60000,
        "points_awarded": 0, "max_ideas_per_player": 3, "max_votes_per_player": 3, "max_idea_length": 200 } }"#,
    r#"{ "InfoSlide": { "title": "q", "duration": null } }"#,
    r#"{ "InfoSlide": { "title": "q", "duration": 5000 } }"#,
];

fn random_config(rng: &mut fastrand::Rng) -> Fuiz {
    let slides: Vec<serde_json::Value> = (0..rng.usize(1..=6))
        .map(|_| {
            let mut slide: serde_json::Value = serde_json::from_str(SLIDES[rng.usize(..SLIDES.len())]).unwrap();
            let body = slide
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()
                .as_object_mut()
                .unwrap();
            let is_question = !body.contains_key("duration");
            for key in [
                "introduce_slide",
                "introduce_question",
                "time_limit",
                "idea_time_limit",
                "vote_time_limit",
            ] {
                let applies = body.contains_key(key) || (key == "introduce_slide" && is_question);
                if applies && rng.bool() {
                    // Intros may be skipped outright; answering windows are timed or host-paced.
                    let choices: &[serde_json::Value] = if key.starts_with("introduce") {
                        &[serde_json::Value::Null, serde_json::json!(0), serde_json::json!(5000)]
                    } else {
                        &[serde_json::Value::Null, serde_json::json!(5000)]
                    };
                    body.insert(key.to_string(), choices[rng.usize(..choices.len())].clone());
                }
            }
            slide
        })
        .collect();
    Fuiz {
        title: "fuzz".to_string(),
        slides: serde_json::from_value(serde_json::Value::Array(slides)).expect("slides deserialize"),
    }
}

/// An id drawn from the run's generator, so a seed replays the same game.
fn seeded_id(rng: &mut fastrand::Rng) -> Id {
    let n = rng.u128(..);
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        (n >> 96) as u32,
        (n >> 80) as u16,
        (n >> 64) as u16 & 0xfff,
        (n >> 48) as u16 & 0xfff,
        n as u64 & 0xffff_ffff_ffff
    )
    .parse()
    .expect("a well-formed uuid")
}

fn random_options(rng: &mut fastrand::Rng) -> Options {
    let random_names = if rng.u8(..4) == 0 {
        r#"{ "Petname": 2 }"#
    } else {
        "null"
    };
    let teams = match rng.u8(..4) {
        0 => r#"{ "size": 2, "assign_random": true }"#,
        1 => r#"{ "size": 3, "assign_random": false }"#,
        _ => "null",
    };
    let auto_advance = if rng.u8(..3) == 0 {
        r#"{ "enabled": true, "team_display": 3000, "results": 3000, "leaderboard": 3000, "info_slide": 3000 }"#
    } else {
        r#"{ "enabled": false, "team_display": null, "results": null, "leaderboard": null, "info_slide": null }"#
    };
    let presentation = if rng.bool() { r#"{ "symbols": "chess" }"# } else { "{}" };
    serde_json::from_str(&format!(
        r#"{{ "random_names": {random_names}, "show_answers": {}, "no_leaderboard": {}, "teams": {teams},
             "profanity": "Allow", "auto_advance": {auto_advance}, "presentation": {presentation} }}"#,
        rng.bool(),
        rng.u8(..4) == 0,
    ))
    .expect("options deserialize")
}

fn random_answer(rng: &mut fastrand::Rng) -> IncomingPlayerMessage {
    let words = ["a", "b", "c", "hello", "Hello", "  a  ", ""];
    match rng.u8(..8) {
        0 => IncomingPlayerMessage::IndexAnswer(rng.usize(..5)),
        1 => IncomingPlayerMessage::IndexArrayAnswer((0..rng.usize(..4)).map(|_| rng.usize(..4)).collect()),
        2 => IncomingPlayerMessage::StringAnswer(words[rng.usize(..words.len())].to_string()),
        3 => IncomingPlayerMessage::StringArrayAnswer(
            (0..rng.usize(..4))
                .map(|_| words[rng.usize(..words.len())].to_string())
                .collect(),
        ),
        4 => IncomingPlayerMessage::NumberAnswer([0.0, 50.0, 47.0, 100.0, 3.0, -1.0][rng.usize(..6)]),
        5 => IncomingPlayerMessage::PointAnswer {
            x: rng.f64(),
            y: rng.f64(),
        },
        6 => IncomingPlayerMessage::SearchTeammate(format!("P{}", rng.usize(..6))),
        _ => IncomingPlayerMessage::DeselectTeammate(format!("P{}", rng.usize(..6))),
    }
}

/// One copy of the game together with what it has told everyone.
struct Copy {
    game: Game,
    outbox: Outbox,
}

impl Copy {
    fn apply(&mut self, event: &Event, tick: SampledTick, connected: &FxHashSet<Id>) -> Vec<AlarmMessage> {
        let mut scheduled = Vec::new();
        let outbox = Rc::clone(&self.outbox);
        let _ = apply(
            &mut self.game,
            event,
            tick,
            |message: AlarmMessage, _: Duration| scheduled.push(message),
            |id: Id| {
                connected.contains(&id).then(|| Recorder {
                    id,
                    outbox: Rc::clone(&outbox),
                })
            },
        );
        scheduled
    }

    fn take_outbox(&self) -> BTreeMap<Id, Vec<String>> {
        std::mem::take(&mut self.outbox.borrow_mut())
    }
}

struct Snapshot {
    bytes: Vec<u8>,
    seq: u64,
    connected: FxHashSet<Id>,
}

/// Plays one random game, returning the live game's final persisted form, or
/// a description of the first divergence.
///
/// Everything the game consumes comes from `seed`: the events, the ids, and
/// each tick's clock reading and seed. A seed therefore replays the same game.
#[allow(clippy::too_many_lines)]
fn run(seed: u64, steps: usize) -> Result<Vec<u8>, String> {
    let mut rng = fastrand::Rng::with_seed(seed);
    let config = random_config(&mut rng);
    let options = random_options(&mut rng);
    let host = seeded_id(&mut rng);

    let mut live = Copy {
        game: Game::new(config, options, host, &Settings::default()),
        outbox: Outbox::default(),
    };
    let mut shadow: Option<Copy> = None;

    let mut log = Vec::new();
    let mut seq = 0_u64;
    let mut connected: FxHashSet<Id> = FxHashSet::from_iter([host]);
    let mut known: Vec<Id> = vec![host];
    let mut names = 0_usize;
    // The object holds one alarm at a time; a newer one replaces it.
    let mut alarm: Option<AlarmMessage> = None;
    // A synthetic wall clock, moving forward a little with every event.
    let mut clock_nanos: u64 = 1_750_000_000_000_000_000;

    let snapshot_every = rng.u64(1..40);
    let mut snapshot = Snapshot {
        bytes: encode(&live.game),
        seq: 0,
        connected: connected.clone(),
    };
    let evict_at = rng.usize(1..steps);

    for step in 0..steps {
        if step == evict_at {
            let mut game: Game = ciborium::from_reader(snapshot.bytes.as_slice()).expect("snapshot decodes");
            let mut replay = Replay::from_snapshot(snapshot.seq, snapshot.connected.clone());
            for entry in &log {
                replay.step(&mut game, entry);
            }
            if replay.connected() != &connected {
                return Err(format!("step {step}: replayed connections differ from the live ones"));
            }
            if host_screen(&game) != host_screen(&live.game) {
                return Err(format!(
                    "step {step}: rebuilt from snapshot@{} on {:?}, live on {:?}",
                    snapshot.seq,
                    host_screen(&game),
                    host_screen(&live.game)
                ));
            }
            if let Some(d) = diff(&canonical(&live.game), &canonical(&game), "game") {
                return Err(format!(
                    "step {step}: rebuilt state differs from live (snapshot@{}): {d}",
                    snapshot.seq
                ));
            }
            shadow = Some(Copy {
                game,
                outbox: Outbox::default(),
            });
        }

        let players: Vec<Id> = known.iter().copied().filter(|id| *id != host).collect();
        let pick = |rng: &mut fastrand::Rng, from: &[Id]| from.get(rng.usize(..from.len().max(1))).copied();
        let event = match rng.u8(..100) {
            0..12 => {
                let id = seeded_id(&mut rng);
                known.push(id);
                Event::Joined(id)
            }
            12..20 => match pick(&mut rng, &players) {
                Some(id) => {
                    names += 1;
                    Event::Received(
                        id,
                        IncomingMessage::Unassigned(IncomingUnassignedMessage::NameRequest(format!("P{names}"))),
                    )
                }
                None => continue,
            },
            20..26 => match pick(&mut rng, &known) {
                Some(id) => Event::Left(id),
                None => continue,
            },
            26..32 => match pick(&mut rng, &known) {
                Some(id) => Event::Rejoined(id),
                None => continue,
            },
            32..34 => match pick(&mut rng, &known) {
                Some(id) => Event::Received(id, IncomingMessage::Ghost(IncomingGhostMessage::ClaimId(id))),
                None => continue,
            },
            34..60 => match pick(&mut rng, &players) {
                Some(id) => Event::Received(id, IncomingMessage::Player(random_answer(&mut rng))),
                None => continue,
            },
            60..80 => Event::Received(
                host,
                IncomingMessage::Host(IncomingHostMessage::Next(host_screen(&live.game))),
            ),
            80..83 => Event::Received(
                host,
                IncomingMessage::Host(IncomingHostMessage::Next(HostScreen::Lobby)),
            ),
            83..90 => match alarm.take() {
                Some(message) => Event::Alarm(message),
                None => continue,
            },
            90..92 => Event::Received(host, IncomingMessage::Host(IncomingHostMessage::Lock(rng.bool()))),
            92..94 => Event::Received(
                host,
                IncomingMessage::Host(IncomingHostMessage::AutoAdvance(rng.bool())),
            ),
            94..96 => Event::Received(
                host,
                IncomingMessage::Host(IncomingHostMessage::Kick(format!("P{}", rng.usize(..=names.max(1))))),
            ),
            96..98 => Event::Received(host, IncomingMessage::Host(IncomingHostMessage::RequestResponses)),
            98 if rng.usize(..10) == 0 => Event::Received(host, IncomingMessage::Host(IncomingHostMessage::End)),
            _ => Event::Received(host, IncomingMessage::Host(IncomingHostMessage::Index(rng.usize(..8)))),
        };

        match &event {
            Event::Joined(id) | Event::Rejoined(id) => {
                connected.insert(*id);
            }
            Event::Left(id) => {
                connected.remove(id);
            }
            Event::Received(..) | Event::Alarm(_) => {}
        }

        clock_nanos += rng.u64(..2_000) * 1_000_000;
        let tick = SampledTick::at(Timestamp::from_nanos_since_epoch(clock_nanos), rng.u64(..));
        let scheduled = live.apply(&event, tick, &connected);
        if let Some(latest) = scheduled.into_iter().last() {
            alarm = Some(latest);
        }
        seq += 1;
        log.push(fuiz::wal::Entry {
            seq,
            tick,
            event: event.clone(),
        });

        if let Some(shadow) = &mut shadow {
            let _ = shadow.apply(&event, tick, &connected);
            let said_live = live.take_outbox();
            let said_shadow = shadow.take_outbox();
            if let Some(who) = said_live
                .keys()
                .chain(said_shadow.keys())
                .find(|id| said_live.get(id) != said_shadow.get(id))
                .copied()
            {
                let role = if who == host { "host" } else { "player" };
                let empty = Vec::new();
                let a = said_live.get(&who).unwrap_or(&empty);
                let b = said_shadow.get(&who).unwrap_or(&empty);
                let at = (0..a.len().max(b.len())).find(|i| a.get(*i) != b.get(*i)).unwrap_or(0);
                return Err(format!(
                    "step {step} ({event:?}): {role} told different things at message {at}\n  live:    {:?}\n  rebuilt: {:?}",
                    a.get(at),
                    b.get(at),
                ));
            }
            if let Some(d) = diff(&canonical(&live.game), &canonical(&shadow.game), "game") {
                return Err(format!("step {step} ({event:?}): state diverged after eviction: {d}"));
            }
        } else {
            live.take_outbox();
        }

        if seq.is_multiple_of(snapshot_every) {
            snapshot = Snapshot {
                bytes: encode(&live.game),
                seq,
                connected: connected.clone(),
            };
        }
    }

    Ok(encode(&live.game))
}

#[test]
fn a_seed_replays_the_same_game() {
    // A failure is reported by its seed, so the seed has to bring it back.
    for seed in 0..3 {
        assert_eq!(run(seed, 300), run(seed, 300), "seed {seed} played two different games");
    }
}

#[test]
fn a_rebuilt_game_behaves_like_the_live_one() {
    let runs: u64 = std::env::var("FUZZ_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(25);
    let steps: usize = std::env::var("FUZZ_STEPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let seeds: Vec<u64> = match std::env::var("FUZZ_SEED").ok().and_then(|v| v.parse().ok()) {
        Some(seed) => vec![seed],
        None => (0..runs).collect(),
    };

    let failures: Vec<String> = seeds
        .into_iter()
        .filter_map(|seed| run(seed, steps).err().map(|e| format!("seed {seed}: {e}")))
        .collect();

    assert!(
        failures.is_empty(),
        "{} divergences:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
