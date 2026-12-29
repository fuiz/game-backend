use std::time::Duration;

use enum_map::EnumMap;
use thiserror::Error;

use crate::{clashmap::ClashMap, session::Session, tick::SampledTick};

use fuiz::{
    AlarmMessage,
    fuiz::config::Fuiz,
    game::{self, Game, IncomingMessage, Options},
    game_id::GameId,
    watcher::{self, Id},
};

#[derive(Debug, Default)]
struct SharedGame(parking_lot::RwLock<Option<Box<Game>>>);

impl SharedGame {
    pub fn with_game<R>(&self, f: impl FnOnce(&Game) -> R) -> Option<R> {
        let guard = self.0.read();
        let game = guard.as_deref()?;
        if matches!(game.state, game::State::Done) {
            None
        } else {
            Some(f(game))
        }
    }

    pub fn with_game_mut<R>(&self, f: impl FnOnce(&mut Game) -> R) -> Option<R> {
        let mut guard = self.0.write();
        let game = guard.as_deref_mut()?;
        if matches!(game.state, game::State::Done) {
            None
        } else {
            Some(f(game))
        }
    }

    pub fn with_game_raw<R>(&self, f: impl FnOnce(&Game) -> R) -> Option<R> {
        let guard = self.0.read();
        let game = guard.as_deref()?;
        Some(f(game))
    }

    pub fn with_game_raw_mut<R>(&self, f: impl FnOnce(&mut Game) -> R) -> Option<R> {
        let mut guard = self.0.write();
        let game = guard.as_deref_mut()?;
        Some(f(game))
    }
}

fn is_done(game: &Game) -> bool {
    matches!(game.state, game::State::Done)
}

/// Anyone may join a game that is going on. A finished one only has its results
/// left to show, to those who were there.
fn is_open_to(game: &Game, watcher_id: Id) -> bool {
    !is_done(game) || game.watchers.has_watcher(watcher_id)
}

#[derive(Default)]
pub struct GameManager {
    games: EnumMap<GameId, SharedGame>,
    watcher_mapping: ClashMap<Id, Session>,
}

#[derive(Debug, Error)]
#[error("game does not exist")]
pub struct GameVanish {}

impl actix_web::error::ResponseError for GameVanish {
    fn status_code(&self) -> actix_web::http::StatusCode {
        actix_web::http::StatusCode::NOT_FOUND
    }
}

impl GameManager {
    fn with_game<R>(&self, game_id: GameId, f: impl FnOnce(&Game) -> R) -> Result<R, GameVanish> {
        self.games[game_id].with_game(f).ok_or(GameVanish {})
    }

    fn with_game_mut<R>(&self, game_id: GameId, f: impl FnOnce(&mut Game) -> R) -> Result<R, GameVanish> {
        self.games[game_id].with_game_mut(f).ok_or(GameVanish {})
    }

    pub fn add_game(&self, fuiz: Fuiz, options: Options, host_id: Id, settings: &fuiz::settings::Settings) -> GameId {
        let shared_game = Box::new(Game::new(fuiz, options, host_id, settings));

        loop {
            let game_id = GameId::new(&mut crate::tick::SecureRng);

            let Some(mut game) = self.games[game_id].0.try_write() else {
                continue;
            };

            if game.is_none() {
                *game = Some(shared_game);
                return game_id;
            }
        }
    }

    fn tunnel_finder(&self, watcher_id: Id) -> Option<Session> {
        self.watcher_mapping.get(&watcher_id)
    }

    /// Puts someone in a game over `session`: whoever `watcher_id` already is
    /// there, or else a newcomer who gets asked for a name. A connection they
    /// had before is closed. A finished game takes back those who were in it,
    /// for its results, and nobody else.
    ///
    /// The game's lock is held from start to finish, here and in
    /// [`Self::detach`], so an old connection closing late can't be taken for
    /// the new one.
    pub fn attach(
        &self,
        game_id: GameId,
        watcher_id: Id,
        session: &Session,
    ) -> Result<Result<(), watcher::Error>, GameVanish> {
        self.games[game_id]
            .with_game_raw_mut(|game| {
                if !is_open_to(game, watcher_id) {
                    return Err(GameVanish {});
                }
                if let Some(replaced) = self.watcher_mapping.insert(watcher_id, session.clone()) {
                    replaced.close_replaced();
                }
                Ok(game.rejoin(watcher_id, SampledTick::sample(), |id| self.tunnel_finder(id)))
            })
            .unwrap_or(Err(GameVanish {}))
    }

    /// Takes a closed connection out of its game. Does nothing for one that has
    /// been replaced, whose player is still there.
    pub fn detach(&self, game_id: GameId, watcher_id: Id, session: &Session) {
        let mut game = self.games[game_id].0.write();
        if self
            .watcher_mapping
            .remove_if(&watcher_id, |current| current.is(session))
            .is_some()
            && let Some(game) = game.as_deref_mut()
        {
            game.watcher_left(watcher_id, |id| self.tunnel_finder(id));
        }
    }

    /// Whether nobody is connected to a game, not even its host.
    pub fn is_deserted(&self, game_id: GameId) -> Result<bool, GameVanish> {
        self.with_game(game_id, |game| game.is_deserted(|id| self.tunnel_finder(id)))
    }

    /// Whether a connection naming `watcher_id`, if it names anyone, has
    /// something to hear from a game.
    pub fn admits(&self, game_id: GameId, watcher_id: Option<Id>) -> Result<(), GameVanish> {
        self.games[game_id]
            .with_game_raw(|game| watcher_id.map_or_else(|| !is_done(game), |id| is_open_to(game, id)))
            .filter(|&admitted| admitted)
            .map(|_| ())
            .ok_or(GameVanish {})
    }

    pub fn is_game_done(&self, game_id: GameId) -> Result<bool, GameVanish> {
        self.games[game_id].with_game_raw(is_done).ok_or(GameVanish {})
    }

    pub fn receive_message<F: Fn(AlarmMessage, Duration)>(
        &self,
        game_id: GameId,
        watcher_id: Id,
        message: IncomingMessage,
        schedule_message: F,
    ) -> Result<(), GameVanish> {
        self.with_game_mut(game_id, |game| {
            game.receive_message(watcher_id, message, schedule_message, SampledTick::sample(), |id| {
                self.tunnel_finder(id)
            });
        })
    }

    pub fn receive_alarm<F: Fn(AlarmMessage, Duration)>(
        &self,
        game_id: GameId,
        alarm_message: &AlarmMessage,
        schedule_message: F,
    ) -> Result<(), GameVanish> {
        self.with_game_mut(game_id, |game| {
            game.receive_alarm(alarm_message, schedule_message, SampledTick::sample(), |id| {
                self.tunnel_finder(id)
            });
        })
    }

    pub fn exists(&self, game_id: GameId) -> Result<(), GameVanish> {
        self.with_game(game_id, |_| ())
    }

    pub fn remove_game(&self, game_id: GameId) {
        let mut game = self.games[game_id].0.write();
        if let Some(mut ongoing_game) = game.take() {
            ongoing_game.mark_as_done(|id| self.tunnel_finder(id));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::session::Outgoing;
    use fuiz::game::{IncomingHostMessage, IncomingUnassignedMessage};

    fn game() -> (Box<GameManager>, GameId, Id) {
        // The table of every possible game is too big for a test's own stack.
        let manager = std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(|| Box::new(GameManager::default()))
            .unwrap()
            .join()
            .unwrap();
        let host = Id::from_rng(&mut crate::tick::SecureRng);
        let question = json!({ "TypeAnswer": {
            "title": "Question", "media": null, "introduce_slide": null, "introduce_question": null,
            "time_limit": null, "points_awarded": 1000, "answers": ["yes"],
        } });
        let fuiz = serde_json::from_value(json!({ "title": "Quiz", "slides": [question] })).unwrap();
        let settings = fuiz::settings::Settings::default();
        let game_id = manager.add_game(fuiz, Options::default(), host, &settings);
        (manager, game_id, host)
    }

    fn join(manager: &GameManager, game_id: GameId, name: &str) -> (Id, Session, UnboundedReceiver<Outgoing>) {
        let id = Id::from_rng(&mut crate::tick::SecureRng);
        let (session, queue) = Session::queued();
        manager.attach(game_id, id, &session).unwrap().unwrap();
        send(
            manager,
            game_id,
            id,
            IncomingMessage::Unassigned(IncomingUnassignedMessage::NameRequest(name.to_owned())),
        );
        (id, session, queue)
    }

    fn send(manager: &GameManager, game_id: GameId, id: Id, message: IncomingMessage) {
        manager.receive_message(game_id, id, message, |_, _| {}).unwrap();
    }

    fn drain(queue: &mut UnboundedReceiver<Outgoing>) -> Vec<String> {
        std::iter::from_fn(|| queue.try_recv().ok())
            .map(|outgoing| match outgoing {
                Outgoing::Text(text) => text,
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// A phone changing networks opens its new connection long before the
    /// server finds out that the old one is dead.
    #[test]
    fn an_old_connection_closing_late_leaves_the_new_one_alone() {
        let (manager, game_id, host) = game();
        let (host_session, _host_queue) = Session::queued();
        manager.attach(game_id, host, &host_session).unwrap().unwrap();
        let (ada, old, mut old_queue) = join(&manager, game_id, "Ada");
        drain(&mut old_queue);

        let (new, mut new_queue) = Session::queued();
        manager.attach(game_id, ada, &new).unwrap().unwrap();
        let closed = drain(&mut old_queue);
        assert!(closed.iter().any(|sent| sent.contains("4141")), "{closed:?}");
        drain(&mut new_queue);

        manager.detach(game_id, ada, &old);

        // Whatever comes next in the game still reaches the player.
        send(&manager, game_id, host, IncomingMessage::Host(IncomingHostMessage::End));
        let sent = drain(&mut new_queue);
        assert!(sent.iter().any(|sent| sent.contains("NotAllowed")), "{sent:?}");
    }

    #[test]
    fn a_closed_connection_is_gone_from_the_game() {
        let (manager, game_id, host) = game();
        assert!(manager.is_deserted(game_id).unwrap());
        let (session, mut queue) = Session::queued();
        manager.attach(game_id, host, &session).unwrap().unwrap();
        let (ada, ada_session, _ada_queue) = join(&manager, game_id, "Ada");

        manager.detach(game_id, ada, &ada_session);
        let sent = drain(&mut queue);
        assert!(sent.iter().any(|sent| sent.contains("PlayerLeft")), "{sent:?}");
        assert!(!manager.is_deserted(game_id).unwrap());

        manager.detach(game_id, host, &session);
        assert!(manager.is_deserted(game_id).unwrap());
    }

    #[test]
    fn a_finished_game_shows_its_results_to_those_who_were_there() {
        let (manager, game_id, host) = game();
        let (host_session, _host_queue) = Session::queued();
        manager.attach(game_id, host, &host_session).unwrap().unwrap();
        let (ada, ada_session, _ada_queue) = join(&manager, game_id, "Ada");
        manager.detach(game_id, ada, &ada_session);
        // To the results of the only question, and to the end.
        let on_slide = |phase| json!({ "Slide": { "TypeAnswer": { "index": 0, "phase": phase } } });
        let screens = ["Unstarted", "Question", "Answers"].map(on_slide);
        for screen in std::iter::once(json!("Lobby")).chain(screens) {
            let next = serde_json::from_value(json!({ "Host": { "Next": screen } })).unwrap();
            send(&manager, game_id, host, next);
        }
        send(&manager, game_id, host, IncomingMessage::Host(IncomingHostMessage::End));
        manager.detach(game_id, host, &host_session);
        assert!(manager.exists(game_id).is_err());

        for id in [host, ada] {
            manager.admits(game_id, Some(id)).unwrap();
            let (session, mut queue) = Session::queued();
            manager.attach(game_id, id, &session).unwrap().unwrap();
            let sent = drain(&mut queue);
            assert!(sent.iter().any(|sent| sent.contains("Summary")), "{sent:?}");
        }

        let stranger = Id::from_rng(&mut crate::tick::SecureRng);
        let (session, _queue) = Session::queued();
        assert!(manager.admits(game_id, None).is_err());
        assert!(manager.admits(game_id, Some(stranger)).is_err());
        assert!(manager.attach(game_id, stranger, &session).is_err());
        assert!(manager.tunnel_finder(stranger).is_none());

        manager.remove_game(game_id);
        assert!(manager.admits(game_id, Some(ada)).is_err());
        assert!(manager.attach(game_id, ada, &session).is_err());
    }

    #[test]
    fn a_connection_outliving_its_game_is_still_forgotten() {
        let (manager, game_id, _) = game();
        let (ada, session, _queue) = join(&manager, game_id, "Ada");
        manager.remove_game(game_id);
        manager.detach(game_id, ada, &session);
        assert!(manager.tunnel_finder(ada).is_none());
    }
}
