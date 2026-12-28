//! A relay inside the popdesk server, for two PCs that can't connect directly and
//! have no TURN server. Both hold a WebSocket to the same room, and whatever one
//! sends goes to the other. It's encrypted between the PCs, so the server can't
//! read it.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tungstenite::http::StatusCode;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error, Message, WebSocket};

use crate::pairing::Role;
use crate::server::Server;

/// Packets travel in bundles, because the server's free limit counts messages. Video
/// never waits: a frame comes as a burst, and leaves as soon as the burst is over.
/// Small packets leave at once when the last bundle is at least this old.
const BUNDLE_EVERY: Duration = Duration::from_millis(10);
/// Anything from this size on is video, or a file.
const LARGE: usize = 600;
/// Files come as many small bursts, which don't have to leave one by one.
const BUNDLE_LARGE_EVERY: Duration = Duration::from_millis(5);
const MAX_BUNDLE: usize = 60 * 1024;
/// Drop packets while more than this is waiting, like a router does. A longer
/// queue would only make everything late.
const MAX_WAITING: usize = 128 * 1024;
/// How often to look for arrivals, while there are some and while it's quiet.
const LOOK_EVERY: Duration = Duration::from_millis(1);
const LOOK_EVERY_QUIET: Duration = Duration::from_millis(10);
const QUIET_AFTER: Duration = Duration::from_secs(1);
const MAX_RETRY_WAIT: Duration = Duration::from_secs(4);
/// How the server says that its free amount is used up.
const USED_UP: u16 = 4001;

/// Where two PCs can meet. One gets it from its server, and tells the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Room {
    server: String,
    id: String,
}

pub enum RoomEvent {
    Open,
    Packet(Vec<u8>),
    /// The relay stops until tomorrow. Nothing follows.
    UsedUp,
}

/// Leaves the room when dropped.
pub struct RoomClient {
    packets: Sender<Vec<u8>>,
    is_full: Arc<AtomicBool>,
}

impl Room {
    pub fn new(server: &Server, id: String) -> Self {
        Self {
            server: server.address().into(),
            id,
        }
    }

    #[cfg(test)]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Another PC may have sent this, so nothing in it is trusted.
    fn url(&self, role: Role) -> Option<String> {
        let is_id = self.id.len() == 32 && self.id.bytes().all(|b| b.is_ascii_hexdigit());
        let server = Server::parse(&self.server).filter(|_| is_id)?;
        let side = match role {
            Role::Viewer => "viewer",
            Role::Host => "host",
        };
        Some(server.url(&format!("relay?room={}&side={side}", self.id)))
    }
}

/// WebRTC wants an address for everything. These are reserved for examples, so
/// they never belong to a real PC.
pub fn address(role: Role) -> SocketAddr {
    let last = match role {
        Role::Viewer => 1,
        Role::Host => 2,
    };
    (Ipv4Addr::new(192, 0, 2, last), 1).into()
}

impl RoomClient {
    /// Goes there in the background, and comes back when the connection drops.
    /// `on_event` returns false when nobody listens any more.
    pub fn enter(
        room: &Room,
        role: Role,
        on_event: impl Fn(RoomEvent) -> bool + Send + 'static,
    ) -> Option<Self> {
        let url = room.url(role)?;
        let (sender, packets) = channel();
        let is_full = Arc::new(AtomicBool::new(false));
        let shared = is_full.clone();
        std::thread::Builder::new()
            .name("room".into())
            .spawn(move || run(&url, &packets, &shared, &on_event))
            .expect("the system can start a thread");
        Some(Self {
            packets: sender,
            is_full,
        })
    }

    pub fn send(&self, packet: Vec<u8>) {
        // Fails only after the relay is used up, which `UsedUp` already reported.
        let _ = self.packets.send(packet);
    }

    /// Whether the network can't take any more for now.
    pub fn is_full(&self) -> bool {
        self.is_full.load(Ordering::Relaxed)
    }
}

enum End {
    /// Nobody needs the room any more, or it's gone.
    Done,
    UsedUp,
}

fn run(
    url: &str,
    packets: &Receiver<Vec<u8>>,
    shared: &AtomicBool,
    on_event: &dyn Fn(RoomEvent) -> bool,
) {
    let mut wait = Duration::from_millis(250);
    loop {
        let started = Instant::now();
        match visit(url, packets, shared, on_event) {
            Ok(End::Done) => return,
            Ok(End::UsedUp) => {
                on_event(RoomEvent::UsedUp);
                return;
            }
            Err(_) if started.elapsed() > MAX_RETRY_WAIT => wait = Duration::from_millis(250),
            Err(_) => {}
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(MAX_RETRY_WAIT);
        if !forget_old(packets) {
            return;
        }
    }
}

/// What was meant to go out by now is too late. Returns false when the call is over.
fn forget_old(packets: &Receiver<Vec<u8>>) -> bool {
    loop {
        match packets.try_recv() {
            Ok(_) => {}
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => return false,
        }
    }
}

fn visit(
    url: &str,
    packets: &Receiver<Vec<u8>>,
    shared: &AtomicBool,
    on_event: &dyn Fn(RoomEvent) -> bool,
) -> Result<End> {
    let mut socket = match tungstenite::connect(url) {
        Ok((socket, _)) => socket,
        Err(Error::Http(reply)) if reply.status() == StatusCode::NOT_FOUND => return Ok(End::Done),
        Err(error) => return Err(error.into()),
    };
    never_wait(&socket)?;
    if !forget_old(packets) || !on_event(RoomEvent::Open) {
        return Ok(End::Done);
    }

    let mut waiting = Waiting::default();
    let mut last_sent: Option<Instant> = None;
    let mut last_heard = Instant::now();
    // True while the network hasn't taken the last bundle yet.
    let mut is_full = false;
    loop {
        let is_quiet = waiting.is_empty() && !is_full && last_heard.elapsed() > QUIET_AFTER;
        let look_every = if is_quiet {
            LOOK_EVERY_QUIET
        } else {
            LOOK_EVERY
        };
        let is_burst = match packets.recv_timeout(look_every) {
            Ok(packet) => {
                waiting.add(packet);
                while let Ok(packet) = packets.try_recv() {
                    waiting.add(packet);
                }
                waiting.has_large && waiting.bytes < MAX_BUNDLE
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => {
                let _ = socket.close(None);
                let _ = socket.flush();
                return Ok(End::Done);
            }
        };

        if is_full {
            is_full = !is_done(socket.flush())?;
        }
        let every = if waiting.has_large {
            BUNDLE_LARGE_EVERY
        } else {
            BUNDLE_EVERY
        };
        let is_time = !is_burst && last_sent.is_none_or(|at| at.elapsed() >= every);
        while !is_full && is_time && !waiting.is_empty() {
            last_sent = Some(Instant::now());
            is_full = !is_done(socket.send(Message::binary(waiting.bundle())))?;
        }
        shared.store(is_full, Ordering::Relaxed);

        loop {
            match socket.read() {
                Ok(Message::Binary(bundle)) => {
                    last_heard = Instant::now();
                    for packet in unpack(&bundle) {
                        if !on_event(RoomEvent::Packet(packet.to_vec())) {
                            return Ok(End::Done);
                        }
                    }
                }
                Ok(Message::Close(Some(frame))) if u16::from(frame.code) == USED_UP => {
                    return Ok(End::UsedUp);
                }
                Ok(Message::Close(_)) => bail!("the server closed the connection"),
                Ok(_) => {}
                Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// False when the network is busy, and the rest has to be flushed later.
fn is_done(result: tungstenite::Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn never_wait(socket: &WebSocket<MaybeTlsStream<TcpStream>>) -> Result<()> {
    let stream = match socket.get_ref() {
        MaybeTlsStream::Plain(stream) => stream,
        #[cfg(windows)]
        MaybeTlsStream::NativeTls(stream) => stream.get_ref(),
        #[cfg(not(windows))]
        MaybeTlsStream::Rustls(stream) => &stream.sock,
        _ => bail!("unexpected connection type"),
    };
    stream.set_nodelay(true)?;
    stream.set_nonblocking(true)?;
    Ok(())
}

/// Packets that haven't left yet.
#[derive(Default)]
struct Waiting {
    packets: VecDeque<Vec<u8>>,
    bytes: usize,
    has_large: bool,
}

impl Waiting {
    fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    fn add(&mut self, packet: Vec<u8>) {
        if self.bytes + packet.len() <= MAX_WAITING && packet.len() + 2 <= MAX_BUNDLE {
            self.bytes += packet.len();
            self.has_large |= packet.len() >= LARGE;
            self.packets.push_back(packet);
        }
    }

    /// As many packets as fit, each behind its length.
    fn bundle(&mut self) -> Vec<u8> {
        let mut bundle = Vec::new();
        while let Some(packet) = self.packets.front()
            && bundle.len() + 2 + packet.len() <= MAX_BUNDLE
        {
            bundle.extend((packet.len() as u16).to_be_bytes());
            bundle.extend(packet);
            self.bytes -= packet.len();
            self.packets.pop_front();
        }
        self.has_large &= !self.packets.is_empty();
        bundle
    }
}

/// The packets in a bundle. Stops at the first one that isn't complete.
fn unpack(mut bundle: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let (length, rest) = bundle.split_first_chunk()?;
        let (packet, rest) = rest.split_at_checked(u16::from_be_bytes(*length).into())?;
        bundle = rest;
        Some(packet)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_and_unpacks_packets() {
        let mut waiting = Waiting::default();
        let sent: Vec<Vec<u8>> = (0..100).map(|n| vec![n; 1200]).collect();
        for packet in &sent {
            waiting.add(packet.clone());
        }
        let mut got = Vec::new();
        while !waiting.is_empty() {
            let bundle = waiting.bundle();
            assert!(bundle.len() <= MAX_BUNDLE);
            got.extend(unpack(&bundle).map(<[u8]>::to_vec));
        }
        assert_eq!(got, sent);
        assert_eq!(waiting.bytes, 0);
    }

    #[test]
    fn drops_packets_instead_of_growing_a_long_queue() {
        let mut waiting = Waiting::default();
        for _ in 0..1000 {
            waiting.add(vec![0; 1200]);
        }
        assert!(waiting.bytes <= MAX_WAITING);
        waiting = Waiting::default();
        waiting.add(vec![0; 70_000]);
        assert!(waiting.is_empty(), "a packet this large can't be real");
    }

    #[test]
    fn survives_broken_bundles() {
        let count = |bundle: &[u8]| unpack(bundle).count();
        assert_eq!(count(&[]), 0);
        assert_eq!(count(&[0]), 0);
        assert_eq!(count(&[0, 5, 1]), 0);
        assert_eq!(count(&[0, 1, 9, 0, 9, 1]), 1);
    }

    #[test]
    fn only_goes_to_real_rooms() {
        let url = |server: &str, id: &str| {
            let (server, id) = (server.into(), id.into());
            Room { server, id }.url(Role::Host)
        };
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            url("desk.example.com", id).unwrap(),
            format!("wss://desk.example.com/relay?room={id}&side=host")
        );
        assert_eq!(url("desk.example.com", "../../admin"), None);
        assert_eq!(url("a b", id), None);
    }
}
