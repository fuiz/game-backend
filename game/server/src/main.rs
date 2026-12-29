//! Fuiz game server.

mod clashmap;
mod game_manager;
mod session;
mod tick;

use actix_web::{
    App, HttpRequest, HttpResponse, HttpServer, Responder, get,
    middleware::Logger,
    post,
    web::{self, Data},
};
use figment::{
    Figment,
    providers::{Env, Serialized},
};
use fuiz::game::{IncomingGhostMessage, Options};
use fuiz::{
    fuiz::config::Fuiz,
    game::{IncomingMessage, UpdateMessage},
    game_id::GameId,
    session::Tunnel,
    watcher::Id,
};
use futures_util::StreamExt;
use game_manager::GameManager;
use garde::Validate;
use serde::{Deserialize, Serialize};
use serde_json::json;
use session::Session;
use std::time::Duration;

extern crate pretty_env_logger;
#[macro_use]
extern crate log;

/// Server configuration loaded from environment variables with sensible defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServerConfig {
    /// Hostname to bind to.
    hostname: String,
    /// Port to bind to.
    port: u16,
    /// Allowed CORS origins. Empty means permissive.
    allowed_origins: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            hostname: "0.0.0.0".into(),
            port: 8080,
            allowed_origins: Vec::new(),
        }
    }
}

/// How long a connection may go without a word, answers to pings included,
/// before it counts as gone. A phone on a poor network easily takes several
/// seconds to answer one.
const SILENCE_LIMIT: Duration = Duration::from_secs(30);

/// Minutes a game waits with nobody connected before it is dropped. The hosted
/// server waits as long.
const DESERTED_MINUTES: u32 = 60;

/// Minutes a finished game is kept, so whoever reloads the page or was offline
/// when it ended still gets the results. The hosted server keeps it as long.
const FINISHED_MINUTES: u32 = 60;

/// Counts the minutes a game has had no use, to tell when to drop it.
#[derive(Default)]
struct Idle {
    minutes: u32,
    done: bool,
}

impl Idle {
    /// Takes in how the game is doing, once a minute. Returns whether its time
    /// is up.
    fn a_minute_later(&mut self, done: bool, deserted: bool) -> bool {
        if done != self.done || !(done || deserted) {
            self.minutes = 0;
            self.done = done;
        }
        if done || deserted {
            self.minutes += 1;
        }
        self.minutes >= if done { FINISHED_MINUTES } else { DESERTED_MINUTES }
    }
}

struct AppState {
    game_manager: GameManager,
    settings: fuiz::settings::Settings,
}

#[derive(serde::Deserialize, Validate)]
#[garde(context(fuiz::settings::Settings))]
struct GameRequest {
    #[garde(dive)]
    config: Fuiz,
    #[garde(dive)]
    options: Options,
}

/// Creates a game from a validated quiz and options, returning its code and
/// the host's watcher id.
#[post("/add")]
async fn add(data: Data<AppState>, request: web::Json<GameRequest>) -> impl Responder {
    let request = request.into_inner();

    if let Err(e) = request.validate_with(&data.settings) {
        return HttpResponse::BadRequest().body(e.to_string());
    }

    let GameRequest { config, options } = request;

    let host_id = Id::from_rng(&mut tick::SecureRng);
    let game_id = data.game_manager.add_game(config, options, host_id, &data.settings);

    // Stale Detection
    actix_web::rt::spawn(async move {
        let mut idle = Idle::default();
        loop {
            actix_web::rt::time::sleep(Duration::from_mins(1)).await;
            let Ok(done) = data.game_manager.is_game_done(game_id) else {
                break;
            };
            let deserted = matches!(data.game_manager.is_deserted(game_id), Ok(true));
            if idle.a_minute_later(done, deserted) {
                info!("clearing, {game_id}");
                data.game_manager.remove_game(game_id);
                break;
            }
        }
    });

    HttpResponse::Ok().json(json!({
        "game_id": game_id,
        "watcher_id": host_id
    }))
}

/// Whether a game with this code is still going on.
#[get("/alive/{game_id}")]
async fn alive(data: web::Data<AppState>, game_id: web::Path<GameId>) -> impl Responder {
    data.game_manager.exists(game_id.into_inner()).is_ok().to_string()
}

/// Has a game hear `alarm` once `delay` has passed.
fn schedule_alarm(data: Data<AppState>, game_id: GameId, alarm: fuiz::AlarmMessage, delay: Duration) {
    actix_web::rt::spawn(async move {
        actix_web::rt::time::sleep(delay).await;
        let _ = data.game_manager.receive_alarm(game_id, &alarm, |alarm, delay| {
            schedule_alarm(data.clone(), game_id, alarm, delay);
        });
    });
}

/// Opens the websocket a host or player plays a game over.
#[get("/watch/{game_id}/{watcher_id}")]
async fn watch(
    data: web::Data<AppState>,
    req: HttpRequest,
    body: web::Payload,
    params: web::Path<(GameId, String)>,
) -> Result<HttpResponse, actix_web::Error> {
    let (game_id, ref claimed_id) = *params;

    data.game_manager.admits(game_id, claimed_id.parse().ok())?;

    let (response, socket, mut incoming) = actix_ws::handle(&req, body)?;
    let session = Session::start(socket);

    actix_web::rt::spawn(async move {
        let mut watcher_id = None;
        while let Ok(Some(Ok(message))) = actix_web::rt::time::timeout(SILENCE_LIMIT, incoming.next()).await {
            if data.game_manager.is_game_done(game_id).is_err() {
                break;
            }

            match message {
                actix_ws::Message::Pong(_) => {}
                actix_ws::Message::Ping(bytes) => session.pong(bytes),
                actix_ws::Message::Text(text) => {
                    let Ok(message) = serde_json::from_str(text.as_ref()) else {
                        continue;
                    };
                    match (watcher_id, message) {
                        (None, IncomingMessage::Ghost(request)) => {
                            let id = match request {
                                IncomingGhostMessage::ClaimId(id) => id,
                                IncomingGhostMessage::DemandId => {
                                    let id = Id::from_rng(&mut tick::SecureRng);
                                    session.send_message(&UpdateMessage::IdAssign(id).into());
                                    id
                                }
                            };
                            watcher_id = Some(id);

                            // Someone removed from the game comes in as a
                            // newcomer, and may find it locked or full.
                            match data.game_manager.attach(game_id, id, &session) {
                                Err(_) => break,
                                Ok(Err(error)) => {
                                    session.send_message(&UpdateMessage::CannotJoin(error).into());
                                    session.clone().close();
                                }
                                Ok(Ok(())) => {}
                            }
                        }
                        (Some(watcher_id), message) if !matches!(message, IncomingMessage::Ghost(_)) => {
                            let _ = data
                                .game_manager
                                .receive_message(game_id, watcher_id, message, |alarm, delay| {
                                    schedule_alarm(data.clone(), game_id, alarm, delay);
                                });
                        }
                        _ => {}
                    }
                }
                _ => break,
            }
        }

        if let Some(watcher_id) = watcher_id {
            data.game_manager.detach(game_id, watcher_id, &session);
        }
        session.close();
    });

    Ok(response)
}

fn server_figment() -> Figment {
    Figment::new()
        .merge(Serialized::defaults(ServerConfig::default()))
        .merge(Env::prefixed("FUIZ_"))
}

fn settings_figment() -> Figment {
    Figment::new()
        .merge(fuiz::settings::Settings::default())
        .merge(Env::prefixed("FUIZ_SETTINGS_").split("__"))
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    pretty_env_logger::init();

    let server_config: ServerConfig = server_figment()
        .extract()
        .expect("server configuration should be valid");

    let settings: fuiz::settings::Settings = settings_figment().extract().expect("game settings should be valid");

    let app_state = web::Data::new(AppState {
        game_manager: GameManager::default(),
        settings,
    });

    let origins = server_config.allowed_origins;

    HttpServer::new(move || {
        let app = App::new()
            .wrap(Logger::default())
            .app_data(app_state.clone())
            .route("/hello", web::get().to(|| async { "Hello World!" }))
            .service(alive)
            .service(add)
            .service(watch);

        let mut cors = actix_cors::Cors::default()
            .allowed_methods(vec!["GET", "POST"])
            .allowed_headers(vec![
                actix_web::http::header::AUTHORIZATION,
                actix_web::http::header::ACCEPT,
            ])
            .allowed_header(actix_web::http::header::CONTENT_TYPE);
        if origins.is_empty() {
            cors = cors.allow_any_origin();
        } else {
            for origin in &origins {
                cors = cors.allowed_origin(origin);
            }
        }
        app.wrap(cors)
    })
    .bind((server_config.hostname.as_str(), server_config.port))?
    .run()
    .await
}

#[cfg(test)]
#[allow(clippy::result_large_err)]
mod tests {
    use super::*;

    #[test]
    fn a_game_is_dropped_an_hour_after_its_last_use() {
        let minutes_kept = |done, deserted| {
            let mut idle = Idle::default();
            // Being left alone for a while before doesn't count.
            for _ in 0..50 {
                assert!(!idle.a_minute_later(false, true));
            }
            assert!(!idle.a_minute_later(false, false));
            (1..1000).find(|_| idle.a_minute_later(done, deserted))
        };
        assert_eq!(minutes_kept(true, false), Some(60));
        assert_eq!(minutes_kept(true, true), Some(60));
        assert_eq!(minutes_kept(false, true), Some(60));
        assert_eq!(minutes_kept(false, false), None);

        let mut idle = Idle::default();
        for _ in 0..50 {
            assert!(!idle.a_minute_later(false, true));
        }
        assert_eq!((1..1000).find(|_| idle.a_minute_later(true, true)), Some(60));
    }

    #[test]
    fn server_config_defaults() {
        figment::Jail::expect_with(|_| {
            let config: ServerConfig = server_figment().extract()?;
            assert_eq!(config.hostname, "0.0.0.0");
            assert_eq!(config.port, 8080);
            assert_eq!(config.allowed_origins, [] as [String; 0]);
            Ok(())
        });
    }

    #[test]
    fn server_config_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FUIZ_HOSTNAME", "127.0.0.1");
            jail.set_env("FUIZ_PORT", "9000");

            let config: ServerConfig = server_figment().extract()?;
            assert_eq!(config.hostname, "127.0.0.1");
            assert_eq!(config.port, 9000);
            Ok(())
        });
    }

    #[test]
    fn server_config_multiple_origins() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FUIZ_ALLOWED_ORIGINS", r#"["https://fuiz.org","https://example.com"]"#);

            let config: ServerConfig = server_figment().extract()?;
            assert_eq!(config.allowed_origins, vec!["https://fuiz.org", "https://example.com"]);
            Ok(())
        });
    }

    #[test]
    fn settings_defaults() {
        figment::Jail::expect_with(|_| {
            let settings: fuiz::settings::Settings = settings_figment().extract()?;
            assert_eq!(settings.fuiz.max_player_count, 1000);
            assert_eq!(settings.question.max_time_limit, 240);
            Ok(())
        });
    }

    #[test]
    fn settings_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FUIZ_SETTINGS_FUIZ__MAX_PLAYER_COUNT", "500");
            jail.set_env("FUIZ_SETTINGS_QUESTION__MAX_TIME_LIMIT", "300");

            let settings: fuiz::settings::Settings = settings_figment().extract()?;
            assert_eq!(settings.fuiz.max_player_count, 500);
            assert_eq!(settings.question.max_time_limit, 300);
            Ok(())
        });
    }
}
