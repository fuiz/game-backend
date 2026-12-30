use std::{cell::RefCell, time::Duration};

use fuiz::game_id::GameId;
use serde::{Deserialize, Serialize};
use worker::*;

const GAME_EXPIRY: chrono::Duration = chrono::Duration::hours(24);

/// How often codes that have expired are deleted.
const SWEEP_EVERY: Duration = Duration::from_hours(1);

/// How many codes are looked at in one go, which is also the most that can be
/// deleted at once. Nobody can look up a code in the meantime, so a longer
/// list is worked through with a pause after each go.
const SWEEP_SIZE: usize = 128;
const SWEEP_PAUSE: Duration = Duration::from_secs(1);

#[durable_object]
struct GameManager {
    state: State,
    env: Env,
    /// The last code the sweep looked at, while it is partway through. After
    /// an eviction it starts over, which does no harm.
    swept_to: RefCell<Option<String>>,
}

impl GameManager {
    async fn get_game(&self, game_id: &str) -> Result<GameManagerInstance> {
        let game = self
            .state
            .storage()
            .get::<GameManagerInstance>(game_id)
            .await?
            .ok_or(Error::RustError("Game not found".to_string()))?;

        if game.has_expired() {
            self.state.storage().delete(game_id).await?;
            return Err(Error::RustError("Game not found".to_string()));
        }

        Ok(game)
    }

    async fn increment_game_count(&self) -> Result<()> {
        self.env
            .service("COUNTER")?
            .fetch(
                "https://example.com/game_count",
                Some(worker::RequestInit {
                    method: worker::Method::Post,
                    ..Default::default()
                }),
            )
            .await?;

        Ok(())
    }
}

impl DurableObject for GameManager {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            swept_to: None.into(),
        }
    }

    /// Deletes the codes that have expired. One that nobody looks up again
    /// would otherwise stay for good.
    async fn alarm(&self) -> Result<Response> {
        let storage = self.state.storage();

        // Nothing sorts between a code and itself with a zero after it
        let from = self.swept_to.take().map(|code| code + "\0");
        let mut options = ListOptions::new().limit(SWEEP_SIZE);
        if let Some(from) = &from {
            options = options.start(from);
        }

        let mut last = None;
        let mut expired = Vec::new();
        let listed = storage.list_with_options(options).await?;
        listed.for_each(&mut |value, key| {
            let Some(code) = key.as_string() else { return };
            // One that can't be read can't lead to a game either
            if serde_wasm_bindgen::from_value::<GameManagerInstance>(value).map_or(true, |game| game.has_expired()) {
                expired.push(code.clone());
            }
            last = Some(code);
        });

        let all_expired = expired.len() == listed.size() as usize;
        if !expired.is_empty() {
            storage.delete_multiple(expired).await?;
        }

        if listed.size() as usize == SWEEP_SIZE {
            self.swept_to.replace(last);
            storage.set_alarm(SWEEP_PAUSE).await?;
        } else if from.is_some() || !all_expired {
            storage.set_alarm(SWEEP_EVERY).await?;
        }

        Response::ok("")
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        match req.method() {
            Method::Get => {
                let url = req.url()?;

                let game_id = url.path_segments().and_then(|mut ps| ps.next_back());

                if let Some(game_id) = game_id {
                    let game = self.get_game(game_id).await;

                    if let Ok(game) = game {
                        Response::from_json(&game)
                    } else {
                        Response::error("Not Found", 404)
                    }
                } else {
                    Response::error("Bad Request", 400)
                }
            }
            Method::Post => {
                let game_instance = req.json::<GameManagerInstance>().await?;

                loop {
                    let random_game_id = GameId::new(&mut crate::tick::SecureRng);

                    let game = self.get_game(&random_game_id.to_string()).await;

                    if game.is_err() {
                        self.state
                            .storage()
                            .put(&random_game_id.to_string(), &game_instance)
                            .await?;

                        if self.state.storage().get_alarm().await?.is_none() {
                            self.state.storage().set_alarm(SWEEP_EVERY).await?;
                        }

                        if let Err(e) = self.increment_game_count().await {
                            console_error!("Failed to increment game count: {:?}", e);
                        }

                        break Response::from_json(&random_game_id);
                    }
                }
            }
            _ => Response::error("Method Not Allowed", 405),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct GameManagerInstance {
    pub id: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl GameManagerInstance {
    fn has_expired(&self) -> bool {
        self.created_at + GAME_EXPIRY < chrono::Utc::now()
    }
}
