//! One websocket connection, as the game sees it.

use std::time::Duration;

use actix_ws::{CloseCode, CloseReason};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Close code for a connection whose player or host has connected again since.
/// The website leaves such a page be instead of reconnecting it.
const REPLACED: u16 = 4141;

/// How often a connection is asked to show it is still there.
const PING_EVERY: Duration = Duration::from_secs(5);

/// Something to put on the wire.
#[derive(Debug)]
pub enum Outgoing {
    /// A game message.
    Text(String),
    /// A request to answer, which browsers do by themselves.
    Ping,
    /// The answer to the other side's ping.
    Pong(bytes::Bytes),
    /// The end of the connection.
    Close(Option<CloseReason>),
}

/// A connection messages can be sent on.
///
/// Everything goes through one queue per connection. Messages come from
/// whichever thread the game happens to run on, and writing them from there
/// could let a later one overtake an earlier one.
#[derive(Clone, Debug)]
pub struct Session(UnboundedSender<Outgoing>);

impl Session {
    /// Starts writing to an actix websocket session, from the thread that
    /// serves it.
    pub fn start(mut socket: actix_ws::Session) -> Self {
        let (session, mut queue) = Self::queued();

        actix_web::rt::spawn(async move {
            while let Some(outgoing) = queue.recv().await {
                let sent = match outgoing {
                    Outgoing::Text(text) => socket.text(text).await,
                    Outgoing::Ping => socket.ping(b"").await,
                    Outgoing::Pong(bytes) => socket.pong(&bytes).await,
                    Outgoing::Close(reason) => {
                        let _ = socket.close(reason).await;
                        break;
                    }
                };
                if sent.is_err() {
                    break;
                }
            }
        });

        let pinged = session.clone();
        actix_web::rt::spawn(async move {
            loop {
                actix_web::rt::time::sleep(PING_EVERY).await;
                if pinged.0.send(Outgoing::Ping).is_err() {
                    break;
                }
            }
        });

        session
    }

    /// A session along with the queue its messages land in.
    pub fn queued() -> (Self, UnboundedReceiver<Outgoing>) {
        let (sender, queue) = unbounded_channel();
        (Self(sender), queue)
    }

    /// Whether both are the same connection.
    pub fn is(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }

    /// Answers a ping.
    pub fn pong(&self, bytes: bytes::Bytes) {
        self.send(Outgoing::Pong(bytes));
    }

    /// Closes a connection that a newer one has taken over from.
    pub fn close_replaced(&self) {
        self.send(Outgoing::Close(Some(CloseReason {
            code: CloseCode::Other(REPLACED),
            description: None,
        })));
    }

    fn send(&self, outgoing: Outgoing) {
        // A connection that is gone takes no more messages. The game hears that
        // it closed from the task reading it.
        let _ = self.0.send(outgoing);
    }
}

impl fuiz::session::Tunnel for Session {
    fn send_message(&self, message: &fuiz::UpdateMessage) {
        self.send(Outgoing::Text(
            serde_json::to_string(message).expect("message should be serializable"),
        ));
    }

    fn send_state(&self, state: &fuiz::SyncMessage) {
        self.send(Outgoing::Text(
            serde_json::to_string(state).expect("message should be serializable"),
        ));
    }

    fn close(self) {
        self.send(Outgoing::Close(None));
    }
}
