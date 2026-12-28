//! How the game looks travels from the host's request to every screen in it.

mod common;

use common::SampledTick;
use fuiz::{
    AlarmMessage, SyncMessage, UpdateMessage,
    fuiz::config::Fuiz,
    game::{Game, IncomingMessage, IncomingUnassignedMessage, Options},
    session::Tunnel,
    settings::Settings,
    watcher::Id,
};
use garde::Validate;
use std::{cell::RefCell, rc::Rc};

/// Keeps every message as the JSON a client would receive.
#[derive(Clone, Default)]
struct RecordingTunnel(Rc<RefCell<Vec<String>>>);

impl Tunnel for RecordingTunnel {
    fn send_message(&self, message: &UpdateMessage) {
        self.0.borrow_mut().push(serde_json::to_string(message).unwrap());
    }

    fn send_state(&self, state: &SyncMessage) {
        self.0.borrow_mut().push(serde_json::to_string(state).unwrap());
    }

    fn close(self) {}
}

const CHESS: &str = r#"{"Game":{"Presentation":{"symbols":"chess"}}}"#;

/// Options as the website posts them, with `rest` added.
fn options(rest: &str) -> Options {
    serde_json::from_str(&format!(
        r#"{{ "random_names": null, "show_answers": false, "no_leaderboard": false {rest} }}"#
    ))
    .expect("options deserialize")
}

fn new_game(options: Options) -> (Game, Id) {
    let host = common::new_id();
    let config = Fuiz {
        title: String::new(),
        slides: Vec::new(),
    };
    (Game::new(config, options, host, &Settings::default()), host)
}

#[test]
fn everyone_is_told_before_their_first_screen() {
    let (mut game, host) = new_game(options(r#", "presentation": { "symbols": "chess" }"#));

    // Each participant gets a tunnel of their own, so the order is theirs alone.
    let connect = |game: &mut Game, id: Id, joining: bool| {
        let tunnel = RecordingTunnel::default();
        let finder = |other: Id| (other == id).then(|| tunnel.clone());
        if joining {
            game.add_unassigned(id, SampledTick::sample(), finder)
                .expect("under capacity");
        } else {
            let _ = game.update_session(id, SampledTick::sample(), finder);
        }
        tunnel.0.take()
    };

    let player = common::new_id();
    let joined = connect(&mut game, player, true);
    assert_eq!(joined[0], CHESS);
    assert!(joined[1].contains("NameChoose"), "{joined:?}");

    let host_sync = connect(&mut game, host, false);
    assert_eq!(host_sync[0], CHESS);
    assert!(host_sync.len() > 1);

    game.receive_message(
        player,
        IncomingMessage::Unassigned(IncomingUnassignedMessage::NameRequest("Sam".to_owned())),
        |_: AlarmMessage, _: std::time::Duration| {},
        SampledTick::sample(),
        |_: Id| None::<RecordingTunnel>,
    );
    let rejoined = connect(&mut game, player, false);
    assert_eq!(rejoined[0], CHESS);
    assert!(rejoined.len() > 1);
}

#[test]
fn randomly_named_players_are_told_too() {
    let options: Options = serde_json::from_str(
        r#"{ "random_names": { "Petname": 2 }, "show_answers": false, "no_leaderboard": false,
             "presentation": { "symbols": "chess" } }"#,
    )
    .unwrap();
    let (mut game, _) = new_game(options);
    let player = common::new_id();
    let tunnel = RecordingTunnel::default();
    game.add_unassigned(player, SampledTick::sample(), |id: Id| {
        (id == player).then(|| tunnel.clone())
    })
    .unwrap();
    assert_eq!(tunnel.0.borrow()[0], CHESS);
}

#[test]
fn a_missing_choice_is_left_to_the_client() {
    for rest in [
        "",
        r#", "presentation": {}"#,
        r#", "presentation": { "symbols": null }"#,
    ] {
        let options = options(rest);
        options.validate_with(&Settings::default()).expect("valid");
        assert_eq!(
            serde_json::to_value(&options).unwrap()["presentation"]["symbols"],
            serde_json::Value::Null
        );
    }
}

#[test]
fn a_choice_from_a_newer_client_does_not_stop_the_game() {
    options(r#", "presentation": { "symbols": "a-set-from-next-year", "confetti": "squares" }"#)
        .validate_with(&Settings::default())
        .expect("unknown sets and choices are not the server's to refuse");
}

#[test]
fn only_short_plain_names_are_relayed() {
    let named = |name: &str| {
        let name = serde_json::to_string(name).unwrap();
        options(&format!(r#", "presentation": {{ "symbols": {name} }}"#)).validate_with(&Settings::default())
    };
    for good in ["garden", "set-2", &"a".repeat(24)] {
        assert!(named(good).is_ok(), "{good:?}");
    }
    for bad in ["", "Chess", "<b>", "two words", "\u{265e}", &"a".repeat(25)] {
        assert!(named(bad).is_err(), "{bad:?}");
    }
}

/// Games in progress when the server is updated were saved without the field.
#[test]
fn a_game_saved_before_presentation_existed_still_loads() {
    let (game, _) = new_game(options(""));
    let mut saved: ciborium::Value = {
        let mut bytes = Vec::new();
        ciborium::into_writer(&game, &mut bytes).unwrap();
        ciborium::from_reader(bytes.as_slice()).unwrap()
    };
    let field = |value: &mut ciborium::Value, name: &str| {
        let entries = value.as_map_mut().expect("a map");
        entries
            .iter()
            .position(|(key, _)| key.as_text() == Some(name))
            .expect("the field is there")
    };
    let at = field(&mut saved, "options");
    let options = &mut saved.as_map_mut().unwrap()[at].1;
    let at = field(options, "presentation");
    options.as_map_mut().unwrap().remove(at);

    let mut bytes = Vec::new();
    ciborium::into_writer(&saved, &mut bytes).unwrap();
    ciborium::from_reader::<Game, _>(bytes.as_slice()).expect("an older game loads");
}
