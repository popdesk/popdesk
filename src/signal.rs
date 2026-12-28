//! Connection to the Cloudflare server that introduces two PCs to each other.
//! It only carries setup messages. Screen and input never pass through it.

use std::net::TcpStream;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::{HeaderValue, StatusCode};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error, Message, WebSocket};

use crate::identity::Identity;
use crate::server::Server;
use crate::username::Scrambled;

/// How long a read waits before checking for messages to send.
const POLL: Duration = Duration::from_millis(20);
const PING_EVERY: Duration = Duration::from_secs(25);
const SILENT_FOR_TOO_LONG: Duration = Duration::from_secs(60);
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    /// Connected, and reachable under this ID.
    Online {
        id: String,
    },
    /// The server only lets in PCs that know its key. Nothing works until it's right.
    Locked,
    /// Its owner hasn't set it up yet, so it doesn't let anyone in.
    NotSetUp,
    /// Not reachable right now. It keeps trying by itself.
    Offline {
        reason: String,
    },
    Message {
        from: String,
        data: Value,
    },
    /// The PC we tried to reach isn't online.
    PeerOffline {
        id: String,
    },
    IceServers {
        servers: Vec<IceServer>,
        relay: bool,
        /// Where the two PCs can meet when there's no TURN server.
        room: Option<String>,
    },
    /// About usernames. Each `name` is scrambled.
    Claimed {
        name: String,
    },
    Taken {
        name: String,
    },
    Released {
        name: String,
    },
    Found {
        name: String,
        data: String,
    },
    /// Nobody has this username, or the key is wrong. The server won't say which.
    Unknown {
        name: String,
    },
    TooMany,
}

/// Why this PC goes to a server.
pub enum Purpose {
    /// It lives there, and others can call it. Some servers want a key for that.
    Live { key: Option<String> },
    /// It calls a PC that lives there, or looks up a username.
    Visit,
}

/// What this PC's own server gets to know about a call, for its owner's page.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub with: String,
    /// Picked by the caller. Both PCs report the same call under it.
    pub number: u32,
    pub called: bool,
    pub length: Duration,
    pub relayed: bool,
    pub round_trip: Option<Duration>,
    pub ended: Option<Instant>,
}

/// Dropping every clone disconnects.
#[derive(Clone)]
pub struct Signal(Sender<Value>);

impl Signal {
    /// Connects in the background, and reconnects whenever the connection drops.
    pub fn start(
        settings: &Path,
        server: &Server,
        purpose: Purpose,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> Self {
        let (sender, commands) = channel();
        let folder = server.identity_folder(settings);
        let door = Door {
            url: server.url("ws"),
            purpose,
        };
        std::thread::Builder::new()
            .name("signal".into())
            .spawn(move || run(&folder, &door, &commands, &on_event))
            .expect("the system can start a thread");
        Self(sender)
    }

    pub fn send(&self, to: &str, data: Value) {
        self.ask(json!({ "t": "send", "to": to, "data": data }));
    }

    pub fn ask_ice_servers(&self) {
        self.ask(json!({ "t": "ice", "room": true }));
    }

    /// Lists a username, or renews it. `data` tells how to reach this PC.
    pub fn claim(&self, username: &Scrambled, data: &str) {
        let Scrambled { name, key, .. } = username;
        self.ask(json!({ "t": "claim", "name": name, "key": key, "data": data }));
    }

    pub fn release(&self, username: &Scrambled) {
        self.ask(json!({ "t": "release", "name": username.name }));
    }

    pub fn find(&self, username: &Scrambled) {
        self.ask(json!({ "t": "find", "name": username.name, "key": username.key }));
    }

    pub fn report(&self, call: &Call) {
        self.ask(json!({
            "t": "call",
            "with": call.with,
            "number": call.number,
            "called": call.called,
            "seconds": call.length.as_secs(),
            "relayed": call.relayed,
            "ping": call.round_trip.map(|time| time.as_millis().max(1) as u64),
            "over": call.ended.is_some(),
            "ago": call.ended.map_or(0, |at| at.elapsed().as_secs()),
        }));
    }

    fn ask(&self, message: Value) {
        let _ = self.0.send(message);
    }
}

struct Door {
    url: String,
    purpose: Purpose,
}

enum End {
    /// The app no longer needs the connection.
    Closed,
    /// Another PC has this ID.
    IdTaken,
    WrongKey,
    NotSetUp,
}

fn run(folder: &Path, door: &Door, commands: &Receiver<Value>, on_event: &dyn Fn(Event)) {
    let mut wait = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let result = Identity::load_or_create(folder)
            .and_then(|identity| session(&identity, door, commands, on_event));
        let offline = |error| Event::Offline {
            reason: format!("{error:#}"),
        };
        on_event(match result {
            Ok(End::Closed) => return,
            Ok(End::IdTaken) => match Identity::replace(folder) {
                Ok(_) => continue,
                Err(error) => offline(error),
            },
            Ok(End::WrongKey) => Event::Locked,
            Ok(End::NotSetUp) => Event::NotSetUp,
            Err(error) => offline(error),
        });

        if started.elapsed() > SILENT_FOR_TOO_LONG {
            wait = Duration::from_secs(1);
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(MAX_RETRY_WAIT);
        // Anything asked for while offline is out of date by now.
        loop {
            match commands.try_recv() {
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
    }
}

fn session(
    identity: &Identity,
    door: &Door,
    commands: &Receiver<Value>,
    on_event: &dyn Fn(Event),
) -> Result<End> {
    let (id, version) = (&identity.id, crate::version());
    let mut url = format!("{}?id={id}&version={version}", door.url);
    if matches!(door.purpose, Purpose::Visit) {
        url += "&visit=1";
    }
    let mut request = url.into_client_request()?;
    if let Purpose::Live { key: Some(key) } = &door.purpose {
        let key = HeaderValue::from_str(key).context("the server's key has odd characters")?;
        request.headers_mut().insert("popdesk-key", key);
    }
    let login = HeaderValue::from_str(&format!("Bearer {}", identity.secret))?;
    request.headers_mut().insert("Authorization", login);
    let mut socket = match tungstenite::connect(request) {
        Ok((socket, _)) => socket,
        Err(Error::Http(reply)) if reply.status() == StatusCode::CONFLICT => {
            return Ok(End::IdTaken);
        }
        Err(Error::Http(reply)) if reply.status() == StatusCode::FORBIDDEN => {
            return Ok(End::WrongKey);
        }
        Err(Error::Http(reply)) if reply.status() == StatusCode::SERVICE_UNAVAILABLE => {
            return Ok(End::NotSetUp);
        }
        Err(error) => return Err(error).context("can't reach the server"),
    };
    set_read_timeout(&socket)?;
    on_event(Event::Online {
        id: identity.id.clone(),
    });

    let (mut last_heard, mut last_ping) = (Instant::now(), Instant::now());
    loop {
        loop {
            let message = match commands.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let _ = socket.close(None);
                    let _ = socket.flush();
                    return Ok(End::Closed);
                }
            };
            socket.send(Message::text(message.to_string()))?;
        }
        if last_ping.elapsed() > PING_EVERY {
            last_ping = Instant::now();
            socket.send(Message::text("ping"))?;
        }

        match socket.read() {
            Ok(message) => {
                last_heard = Instant::now();
                if let Message::Close(_) = message {
                    bail!("the server closed the connection");
                }
                if let Some(event) = message.to_text().ok().and_then(parse) {
                    on_event(event);
                }
            }
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error).context("lost the connection to the server"),
        }
        // A dropped network often gives no error, only silence.
        if last_heard.elapsed() > SILENT_FOR_TOO_LONG {
            bail!("the server stopped answering");
        }
    }
}

fn set_read_timeout(socket: &WebSocket<MaybeTlsStream<TcpStream>>) -> Result<()> {
    let stream = match socket.get_ref() {
        MaybeTlsStream::Plain(stream) => stream,
        #[cfg(windows)]
        MaybeTlsStream::NativeTls(stream) => stream.get_ref(),
        #[cfg(not(windows))]
        MaybeTlsStream::Rustls(stream) => &stream.sock,
        _ => bail!("unexpected connection type"),
    };
    stream.set_read_timeout(Some(POLL))?;
    // Send small setup messages at once instead of collecting them.
    stream.set_nodelay(true)?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum FromServer {
    Message {
        from: String,
        data: Value,
    },
    Offline {
        id: String,
    },
    Ice {
        servers: Vec<IceServer>,
        relay: bool,
        room: Option<String>,
    },
    Claimed {
        name: String,
    },
    Taken {
        name: String,
    },
    Released {
        name: String,
    },
    Found {
        name: String,
        data: String,
    },
    Unknown {
        name: String,
    },
    Error {
        code: String,
    },
    #[serde(other)]
    Other,
}

fn parse(text: &str) -> Option<Event> {
    match serde_json::from_str(text).ok()? {
        FromServer::Message { from, data } => Some(Event::Message { from, data }),
        FromServer::Offline { id } => Some(Event::PeerOffline { id }),
        FromServer::Ice {
            servers,
            relay,
            room,
        } => Some(Event::IceServers {
            servers,
            relay,
            room,
        }),
        FromServer::Claimed { name } => Some(Event::Claimed { name }),
        FromServer::Taken { name } => Some(Event::Taken { name }),
        FromServer::Released { name } => Some(Event::Released { name }),
        FromServer::Found { name, data } => Some(Event::Found { name, data }),
        FromServer::Unknown { name } => Some(Event::Unknown { name }),
        FromServer::Error { code } if code == "rate_limited" => Some(Event::TooMany),
        FromServer::Error { .. } | FromServer::Other => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_server_message() {
        assert_eq!(
            parse(r#"{"t":"message","from":"123456789","data":{"a":1}}"#),
            Some(Event::Message {
                from: "123456789".into(),
                data: json!({ "a": 1 })
            })
        );
        assert_eq!(
            parse(r#"{"t":"offline","id":"123456789"}"#),
            Some(Event::PeerOffline {
                id: "123456789".into()
            })
        );
        let ice = parse(
            r#"{"t":"ice","relay":true,"servers":[{"urls":["stun:a:1"]},{"urls":["turn:b:2"],"username":"u","credential":"c"}]}"#,
        );
        let Some(Event::IceServers {
            servers,
            relay: true,
            room: None,
        }) = ice
        else {
            panic!("not understood: {ice:?}");
        };
        assert_eq!(servers[0].username, None);
        assert_eq!(servers[1].credential.as_deref(), Some("c"));
        let room = parse(r#"{"t":"ice","relay":true,"servers":[],"room":"ab"}"#);
        assert!(matches!(room, Some(Event::IceServers { room: Some(id), .. }) if id == "ab"));
    }

    #[test]
    fn ignores_what_it_does_not_know() {
        for text in [
            "pong",
            "",
            "{}",
            r#"{"t":"error","code":"bad_message"}"#,
            r#"{"t":"new"}"#,
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    /// Two PCs talking through the real server. Needs the internet, so it only
    /// runs when asked: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn two_pcs_meet_on_the_live_server() {
        let connect = |name: &str| {
            let folder =
                std::env::temp_dir().join(format!("popdesk-live-{}-{name}", std::process::id()));
            let (sender, events) = channel();
            let signal = Signal::start(
                &folder,
                &Server::standard(),
                Purpose::Live { key: None },
                move |event| {
                    let _ = sender.send(event);
                },
            );
            let Ok(Event::Online { id }) = events.recv_timeout(Duration::from_secs(10)) else {
                panic!("{name} didn't get online");
            };
            (signal, events, id, folder)
        };
        let (a, a_events, a_id, a_folder) = connect("a");
        let (_b, b_events, b_id, b_folder) = connect("b");
        let soon = Duration::from_secs(10);

        a.send(&b_id, json!({ "hello": 1 }));
        assert_eq!(
            b_events.recv_timeout(soon).unwrap(),
            Event::Message {
                from: a_id,
                data: json!({ "hello": 1 })
            }
        );
        a.ask_ice_servers();
        let ice = a_events.recv_timeout(soon).unwrap();
        assert!(
            matches!(ice, Event::IceServers { relay: true, .. }),
            "no relay offered"
        );
        std::fs::remove_dir_all(a_folder).unwrap();
        std::fs::remove_dir_all(b_folder).unwrap();
    }
}
