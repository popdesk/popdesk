//! A small TURN client (RFC 8656) over UDP, used when two PCs can't connect directly.
//!
//! It does no I/O: the network loop passes in packets and the time, and sends
//! whatever `poll_transmit` returns to the TURN server.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use sha1::Sha1;

const COOKIE: u32 = 0x2112_A442;
const HEADER_LEN: usize = 20;

const BINDING: u16 = 0x0001;
const ALLOCATE: u16 = 0x0003;
const REFRESH: u16 = 0x0004;
const CHANNEL_BIND: u16 = 0x0009;
const DATA_INDICATION: u16 = 0x0017;
const SUCCESS: u16 = 0x0100;
const ERROR: u16 = 0x0110;

const USERNAME: u16 = 0x0006;
const MESSAGE_INTEGRITY: u16 = 0x0008;
const ERROR_CODE: u16 = 0x0009;
const CHANNEL_NUMBER: u16 = 0x000C;
const LIFETIME: u16 = 0x000D;
const XOR_PEER_ADDRESS: u16 = 0x0012;
const DATA: u16 = 0x0013;
const REALM: u16 = 0x0014;
const NONCE: u16 = 0x0015;
const XOR_RELAYED_ADDRESS: u16 = 0x0016;
const REQUESTED_TRANSPORT: u16 = 0x0019;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;

const UDP: [u8; 4] = [17, 0, 0, 0];
const FIRST_CHANNEL: u16 = 0x4000;
const LAST_CHANNEL: u16 = 0x4FFF;

const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_SENDS: u32 = 6;
const MAX_REJECTIONS: u32 = 3;
/// Permissions last 5 minutes and channels 10. Rebinding renews both.
const REBIND_EVERY: Duration = Duration::from_secs(4 * 60);
/// Packets held per peer while its channel is being set up.
const MAX_HELD: usize = 8;

type TransactionId = [u8; 12];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Allocating,
    Ready {
        /// Our public address on the TURN server.
        relayed: SocketAddr,
        /// Our own public address, as the TURN server sees it.
        mapped: Option<SocketAddr>,
    },
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    Allocate,
    Refresh,
    Bind(SocketAddr),
}

struct Pending {
    request: Request,
    bytes: Vec<u8>,
    retry_at: Instant,
    wait: Duration,
    sends: u32,
    rejections: u32,
}

enum ChannelState {
    Binding {
        held: Vec<Vec<u8>>,
    },
    Bound {
        rebind_at: Instant,
    },
    /// The server won't relay to this address, for example a private one.
    Refused,
}

struct Channel {
    number: u16,
    state: ChannelState,
}

pub struct TurnClient {
    server: SocketAddr,
    username: String,
    password: String,
    realm: Vec<u8>,
    nonce: Vec<u8>,
    key: Option<[u8; 16]>,
    status: Status,
    refresh_at: Option<Instant>,
    channels: HashMap<SocketAddr, Channel>,
    peers: HashMap<u16, SocketAddr>,
    pending: HashMap<TransactionId, Pending>,
    outgoing: VecDeque<Vec<u8>>,
}

impl TurnClient {
    pub fn new(server: SocketAddr, username: String, password: String, now: Instant) -> Self {
        let mut client = Self {
            server,
            username,
            password,
            realm: Vec::new(),
            nonce: Vec::new(),
            key: None,
            status: Status::Allocating,
            refresh_at: None,
            channels: HashMap::new(),
            peers: HashMap::new(),
            pending: HashMap::new(),
            outgoing: VecDeque::new(),
        };
        client.start(Request::Allocate, 0, now);
        client
    }

    pub fn server(&self) -> SocketAddr {
        self.server
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    /// The next packet to send to the TURN server.
    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.outgoing.pop_front()
    }

    /// When `handle_timeout` next needs to run.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let retries = self.pending.values().map(|p| p.retry_at);
        let rebinds = self.channels.values().filter_map(|c| match c.state {
            ChannelState::Bound { rebind_at } => Some(rebind_at),
            _ => None,
        });
        retries.chain(rebinds).chain(self.refresh_at).min()
    }

    pub fn handle_timeout(&mut self, now: Instant) {
        let due: Vec<TransactionId> = self
            .pending
            .iter()
            .filter(|(_, p)| p.retry_at <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            let pending = self.pending.get_mut(&id).expect("collected above");
            if pending.sends >= MAX_SENDS {
                let request = self.pending.remove(&id).expect("collected above").request;
                self.give_up(request, "the relay server didn't answer".into());
                continue;
            }
            pending.sends += 1;
            pending.wait *= 2;
            pending.retry_at = now + pending.wait;
            self.outgoing.push_back(pending.bytes.clone());
        }

        if self.refresh_at.is_some_and(|at| at <= now) {
            self.refresh_at = None;
            self.start(Request::Refresh, 0, now);
        }

        let mut rebind = Vec::new();
        for (peer, channel) in &mut self.channels {
            if let ChannelState::Bound { rebind_at } = &mut channel.state
                && *rebind_at <= now
            {
                *rebind_at = now + REBIND_EVERY;
                rebind.push(*peer);
            }
        }
        for peer in rebind {
            self.start(Request::Bind(peer), 0, now);
        }
    }

    /// Queues `data` for `peer`, setting up a channel to it on first use.
    pub fn send_to(&mut self, peer: SocketAddr, data: &[u8], now: Instant) {
        if !matches!(self.status, Status::Ready { .. }) {
            return;
        }
        if !self.channels.contains_key(&peer) {
            let number = FIRST_CHANNEL + self.channels.len() as u16;
            if number > LAST_CHANNEL {
                return;
            }
            let state = ChannelState::Binding { held: Vec::new() };
            self.channels.insert(peer, Channel { number, state });
            self.peers.insert(number, peer);
            self.start(Request::Bind(peer), 0, now);
        }
        let channel = self.channels.get_mut(&peer).expect("inserted above");
        match &mut channel.state {
            ChannelState::Bound { .. } => {
                self.outgoing.push_back(channel_data(channel.number, data));
            }
            ChannelState::Binding { held } if held.len() < MAX_HELD => {
                held.push(channel_data(channel.number, data));
            }
            ChannelState::Binding { .. } | ChannelState::Refused => {}
        }
    }

    /// Handles a packet from the TURN server. Returns relayed data and who sent it.
    pub fn handle_packet<'a>(
        &mut self,
        packet: &'a [u8],
        now: Instant,
    ) -> Option<(SocketAddr, &'a [u8])> {
        if packet.first()? >> 6 == 1 {
            let number = u16::from_be_bytes(packet.get(..2)?.try_into().ok()?);
            let len = u16::from_be_bytes(packet.get(2..4)?.try_into().ok()?) as usize;
            return Some((*self.peers.get(&number)?, packet.get(4..4 + len)?));
        }

        let message = Message::parse(packet)?;
        if message.kind == DATA_INDICATION {
            let peer = message.address(XOR_PEER_ADDRESS)?;
            // Only accept data from addresses we chose to talk to.
            self.channels.get(&peer)?;
            return Some((peer, message.attr(DATA)?));
        }

        let request = self.pending.get(&message.id)?.request;
        let method = match request {
            Request::Allocate => ALLOCATE,
            Request::Refresh => REFRESH,
            Request::Bind(_) => CHANNEL_BIND,
        };
        if message.kind == method | SUCCESS {
            if message.is_authentic(self.key.as_ref()?) {
                self.pending.remove(&message.id);
                self.succeeded(request, &message, now);
            }
        } else if message.kind == method | ERROR {
            let rejections = self.pending.remove(&message.id)?.rejections + 1;
            self.rejected(request, rejections, &message, now);
        }
        None
    }

    /// Queues a request that frees the relay address straight away.
    pub fn close(&mut self) {
        if matches!(self.status, Status::Ready { .. }) {
            let bytes = Builder::new(REFRESH, new_id()).attr(LIFETIME, &[0; 4]);
            self.outgoing.push_back(self.sign(bytes));
            self.status = Status::Failed("closed".into());
        }
        self.pending.clear();
        self.refresh_at = None;
        self.channels.clear();
        self.peers.clear();
    }

    fn succeeded(&mut self, request: Request, message: &Message, now: Instant) {
        match request {
            Request::Allocate => {
                let Some(relayed) = message.address(XOR_RELAYED_ADDRESS) else {
                    self.status = Status::Failed("the relay server sent no address".into());
                    return;
                };
                let mapped = message.address(XOR_MAPPED_ADDRESS);
                self.status = Status::Ready { relayed, mapped };
                self.refresh_at = Some(now + refresh_delay(message));
            }
            Request::Refresh => self.refresh_at = Some(now + refresh_delay(message)),
            Request::Bind(peer) => {
                let Some(channel) = self.channels.get_mut(&peer) else {
                    return;
                };
                let rebind_at = now + REBIND_EVERY;
                let old = std::mem::replace(&mut channel.state, ChannelState::Bound { rebind_at });
                if let ChannelState::Binding { held } = old {
                    self.outgoing.extend(held);
                }
            }
        }
    }

    fn rejected(&mut self, request: Request, rejections: u32, message: &Message, now: Instant) {
        let code = message.error_code().unwrap_or(0);
        // 401 is the normal reply to the first request: it tells us what to sign
        // with. 438 means the server has moved on to a new nonce.
        let first_challenge = code == 401 && self.key.is_none();
        if (first_challenge || code == 438) && rejections <= MAX_REJECTIONS {
            if let Some(realm) = message.attr(REALM) {
                self.realm = realm.to_vec();
            }
            if let Some(nonce) = message.attr(NONCE) {
                self.nonce = nonce.to_vec();
            }
            let mut hash = Md5::new();
            hash.update(self.username.as_bytes());
            hash.update(b":");
            hash.update(&self.realm);
            hash.update(b":");
            hash.update(self.password.as_bytes());
            self.key = Some(hash.finalize().into());
            self.start(request, rejections, now);
            return;
        }
        let reason = match code {
            401 => "the relay server rejected our login".into(),
            486 => "the relay server's limit was reached".into(),
            _ => format!("the relay server refused (error {code})"),
        };
        self.give_up(request, reason);
    }

    fn give_up(&mut self, request: Request, reason: String) {
        match request {
            Request::Allocate | Request::Refresh => {
                self.status = Status::Failed(reason);
                self.refresh_at = None;
            }
            Request::Bind(peer) => {
                if let Some(channel) = self.channels.get_mut(&peer) {
                    channel.state = ChannelState::Refused;
                }
            }
        }
    }

    fn start(&mut self, request: Request, rejections: u32, now: Instant) {
        let id = new_id();
        let builder = match request {
            Request::Allocate => Builder::new(ALLOCATE, id).attr(REQUESTED_TRANSPORT, &UDP),
            Request::Refresh => Builder::new(REFRESH, id),
            Request::Bind(peer) => {
                let [high, low] = self.channels[&peer].number.to_be_bytes();
                Builder::new(CHANNEL_BIND, id)
                    .attr(CHANNEL_NUMBER, &[high, low, 0, 0])
                    .address(XOR_PEER_ADDRESS, peer)
            }
        };
        let bytes = self.sign(builder);
        self.outgoing.push_back(bytes.clone());
        self.pending.insert(
            id,
            Pending {
                request,
                bytes,
                retry_at: now + FIRST_RETRY,
                wait: FIRST_RETRY,
                sends: 1,
                rejections,
            },
        );
    }

    fn sign(&self, builder: Builder) -> Vec<u8> {
        match &self.key {
            Some(key) => builder
                .attr(USERNAME, self.username.as_bytes())
                .attr(REALM, &self.realm)
                .attr(NONCE, &self.nonce)
                .finish(Some(key)),
            None => builder.finish(None),
        }
    }
}

/// Asks a STUN server how this PC looks from the internet.
pub fn public_address_request() -> (TransactionId, Vec<u8>) {
    let id = new_id();
    (id, Builder::new(BINDING, id).finish(None))
}

/// Reads the answer to `public_address_request`.
pub fn public_address(packet: &[u8], id: &TransactionId) -> Option<SocketAddr> {
    let message = Message::parse(packet)?;
    (message.kind == BINDING | SUCCESS && message.id == *id)
        .then(|| message.address(XOR_MAPPED_ADDRESS))?
}

fn refresh_delay(message: &Message) -> Duration {
    let seconds = message
        .attr(LIFETIME)
        .and_then(|v| v.try_into().ok())
        .map_or(600, u32::from_be_bytes);
    Duration::from_secs(u64::from(seconds.saturating_sub(60).max(30)))
}

fn new_id() -> TransactionId {
    let mut id = [0; 12];
    getrandom::fill(&mut id).expect("the system always provides random bytes");
    id
}

fn channel_data(number: u16, data: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(4 + data.len());
    packet.extend(number.to_be_bytes());
    packet.extend((data.len() as u16).to_be_bytes());
    packet.extend(data);
    packet
}

fn hmac_sha1(key: &[u8]) -> Hmac<Sha1> {
    Hmac::new_from_slice(key).expect("HMAC accepts keys of any length")
}

struct Builder {
    bytes: Vec<u8>,
}

impl Builder {
    fn new(kind: u16, id: TransactionId) -> Self {
        let mut bytes = Vec::with_capacity(160);
        bytes.extend(kind.to_be_bytes());
        bytes.extend([0; 2]);
        bytes.extend(COOKIE.to_be_bytes());
        bytes.extend(id);
        Self { bytes }
    }

    fn attr(mut self, kind: u16, value: &[u8]) -> Self {
        self.bytes.extend(kind.to_be_bytes());
        self.bytes.extend((value.len() as u16).to_be_bytes());
        self.bytes.extend(value);
        self.bytes.resize(self.bytes.len().next_multiple_of(4), 0);
        self
    }

    fn address(self, kind: u16, address: SocketAddr) -> Self {
        let mask = &self.bytes[4..HEADER_LEN];
        let port = address.port() ^ (COOKIE >> 16) as u16;
        let (family, ip) = match address.ip() {
            IpAddr::V4(ip) => (1, ip.octets().to_vec()),
            IpAddr::V6(ip) => (2, ip.octets().to_vec()),
        };
        let mut value = vec![0, family];
        value.extend(port.to_be_bytes());
        value.extend(ip.iter().zip(mask).map(|(byte, mask)| byte ^ mask));
        self.attr(kind, &value)
    }

    fn finish(mut self, key: Option<&[u8; 16]>) -> Vec<u8> {
        if let Some(key) = key {
            // The signature covers a length that already includes itself.
            self.set_len(self.bytes.len() - HEADER_LEN + 24);
            let mac = hmac_sha1(key).chain_update(&self.bytes).finalize();
            self = self.attr(MESSAGE_INTEGRITY, &mac.into_bytes());
        }
        self.set_len(self.bytes.len() - HEADER_LEN);
        self.bytes
    }

    fn set_len(&mut self, len: usize) {
        self.bytes[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    }
}

struct Message<'a> {
    bytes: &'a [u8],
    kind: u16,
    id: TransactionId,
    /// Type, offset of the attribute's header, and value.
    attrs: Vec<(u16, usize, &'a [u8])>,
}

impl<'a> Message<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let header = bytes.get(..HEADER_LEN)?;
        let field = |at: usize| u16::from_be_bytes([header[at], header[at + 1]]);
        if header[0] >> 6 != 0 || header[4..8] != COOKIE.to_be_bytes() {
            return None;
        }
        let bytes = bytes.get(..HEADER_LEN + field(2) as usize)?;

        let mut attrs = Vec::new();
        let mut at = HEADER_LEN;
        while at < bytes.len() {
            let head = bytes.get(at..at + 4)?;
            let len = u16::from_be_bytes([head[2], head[3]]) as usize;
            let value = bytes.get(at + 4..at + 4 + len)?;
            attrs.push((u16::from_be_bytes([head[0], head[1]]), at, value));
            at += 4 + len.next_multiple_of(4);
        }
        Some(Self {
            bytes,
            kind: field(0),
            id: header[8..].try_into().ok()?,
            attrs,
        })
    }

    fn attr(&self, kind: u16) -> Option<&'a [u8]> {
        self.attrs.iter().find(|a| a.0 == kind).map(|a| a.2)
    }

    fn error_code(&self) -> Option<u16> {
        let value = self.attr(ERROR_CODE)?;
        Some(u16::from(value.get(2)? & 7) * 100 + u16::from(*value.get(3)?))
    }

    fn address(&self, kind: u16) -> Option<SocketAddr> {
        let value = self.attr(kind)?;
        let port = u16::from_be_bytes(value.get(2..4)?.try_into().ok()?) ^ (COOKIE >> 16) as u16;
        let mut ip = value.get(4..)?.to_vec();
        for (byte, mask) in ip.iter_mut().zip(&self.bytes[4..HEADER_LEN]) {
            *byte ^= mask;
        }
        let ip = match value[1] {
            1 => IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(ip).ok()?)),
            2 => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(ip).ok()?)),
            _ => return None,
        };
        Some(SocketAddr::new(ip, port))
    }

    fn is_authentic(&self, key: &[u8; 16]) -> bool {
        let Some(&(_, at, signature)) = self.attrs.iter().find(|a| a.0 == MESSAGE_INTEGRITY) else {
            return false;
        };
        let mut signed = self.bytes[..at].to_vec();
        let len = (at - HEADER_LEN + 24) as u16;
        signed[2..4].copy_from_slice(&len.to_be_bytes());
        hmac_sha1(key)
            .chain_update(&signed)
            .verify_slice(signature)
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_INPUT: &str = "user:example.org:pass";

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn server_key() -> [u8; 16] {
        Md5::digest(KEY_INPUT).into()
    }

    fn client(now: Instant) -> TurnClient {
        TurnClient::new(addr("192.0.2.1:3478"), "user".into(), "pass".into(), now)
    }

    /// Answers a request with an error, the way a TURN server asks for a login.
    fn error(request: &[u8], code: u16, nonce: &[u8]) -> Vec<u8> {
        let message = Message::parse(request).unwrap();
        Builder::new(message.kind | ERROR, message.id)
            .attr(ERROR_CODE, &[0, 0, (code / 100) as u8, (code % 100) as u8])
            .attr(REALM, b"example.org")
            .attr(NONCE, nonce)
            .finish(None)
    }

    fn success(request: &[u8], build: impl FnOnce(Builder) -> Builder) -> Vec<u8> {
        let message = Message::parse(request).unwrap();
        assert!(message.is_authentic(&server_key()), "requests are signed");
        build(Builder::new(message.kind | SUCCESS, message.id)).finish(Some(&server_key()))
    }

    fn ready(now: Instant) -> TurnClient {
        let mut client = client(now);
        let first = client.poll_transmit().unwrap();
        client.handle_packet(&error(&first, 401, b"n1"), now);
        let signed = client.poll_transmit().unwrap();
        let reply = success(&signed, |b| {
            b.address(XOR_RELAYED_ADDRESS, addr("198.51.100.7:50000"))
                .address(XOR_MAPPED_ADDRESS, addr("203.0.113.9:40000"))
                .attr(LIFETIME, &600u32.to_be_bytes())
        });
        client.handle_packet(&reply, now);
        client
    }

    #[test]
    fn logs_in_and_gets_an_address() {
        let client = ready(Instant::now());
        assert_eq!(
            *client.status(),
            Status::Ready {
                relayed: addr("198.51.100.7:50000"),
                mapped: Some(addr("203.0.113.9:40000")),
            }
        );
    }

    #[test]
    fn holds_packets_until_the_channel_is_ready_then_relays_both_ways() {
        let now = Instant::now();
        let mut client = ready(now);
        let peer = addr("203.0.113.50:6000");
        client.send_to(peer, b"one", now);
        let bind = client.poll_transmit().unwrap();
        let message = Message::parse(&bind).unwrap();
        assert_eq!(message.kind, CHANNEL_BIND);
        assert_eq!(message.address(XOR_PEER_ADDRESS), Some(peer));
        assert_eq!(client.poll_transmit(), None, "data waits for the channel");

        client.handle_packet(&success(&bind, |b| b), now);
        assert_eq!(client.poll_transmit().unwrap(), b"\x40\x00\x00\x03one");
        client.send_to(peer, b"two", now);
        assert_eq!(client.poll_transmit().unwrap(), b"\x40\x00\x00\x03two");

        let incoming = b"\x40\x00\x00\x05hello\0\0\0";
        assert_eq!(
            client.handle_packet(incoming, now),
            Some((peer, &b"hello"[..]))
        );
        assert_eq!(client.handle_packet(b"\x40\x01\x00\x01x", now), None);
    }

    #[test]
    fn retries_with_a_new_nonce_but_stops_on_a_bad_password() {
        let now = Instant::now();
        let mut c = client(now);
        let first = c.poll_transmit().unwrap();
        c.handle_packet(&error(&first, 401, b"n1"), now);
        let second = c.poll_transmit().unwrap();
        c.handle_packet(&error(&second, 438, b"n2"), now);
        let third = c.poll_transmit().unwrap();
        assert_eq!(
            Message::parse(&third).unwrap().attr(NONCE),
            Some(&b"n2"[..])
        );
        c.handle_packet(&error(&third, 401, b"n3"), now);
        assert!(matches!(c.status(), Status::Failed(_)));
        assert_eq!(c.poll_transmit(), None);
    }

    #[test]
    fn ignores_replies_with_a_bad_signature() {
        let now = Instant::now();
        let mut c = client(now);
        let first = c.poll_transmit().unwrap();
        c.handle_packet(&error(&first, 401, b"n1"), now);
        let signed = c.poll_transmit().unwrap();
        let mut reply = success(&signed, |b| {
            b.address(XOR_RELAYED_ADDRESS, addr("198.51.100.7:50000"))
        });
        *reply.last_mut().unwrap() ^= 1;
        c.handle_packet(&reply, now);
        assert_eq!(*c.status(), Status::Allocating);
    }

    #[test]
    fn resends_and_then_gives_up() {
        let mut c = client(Instant::now());
        let mut sends = 0;
        while *c.status() == Status::Allocating {
            while c.poll_transmit().is_some() {
                sends += 1;
            }
            c.handle_timeout(c.poll_timeout().unwrap());
        }
        assert_eq!(sends, MAX_SENDS);
        assert_eq!(c.poll_timeout(), None);
    }

    #[test]
    fn keeps_the_allocation_and_channels_alive() {
        let now = Instant::now();
        let mut c = ready(now);
        c.send_to(addr("203.0.113.50:6000"), b"x", now);
        let bind = c.poll_transmit().unwrap();
        c.handle_packet(&success(&bind, |b| b), now);
        c.poll_transmit();

        let kind = |packet: Vec<u8>| Message::parse(&packet).unwrap().kind;
        assert_eq!(c.poll_timeout(), Some(now + REBIND_EVERY));
        c.handle_timeout(now + REBIND_EVERY);
        assert_eq!(kind(c.poll_transmit().unwrap()), CHANNEL_BIND);
        c.handle_timeout(now + Duration::from_secs(540));
        let kinds: Vec<u16> = std::iter::from_fn(|| c.poll_transmit()).map(kind).collect();
        assert!(kinds.contains(&REFRESH));
    }

    #[test]
    fn learns_the_public_address() {
        let (id, request) = public_address_request();
        let public = addr("203.0.113.9:40000");
        let kind = Message::parse(&request).unwrap().kind | SUCCESS;
        let reply = Builder::new(kind, id)
            .address(XOR_MAPPED_ADDRESS, public)
            .finish(None);
        assert_eq!(public_address(&reply, &id), Some(public));
        assert_eq!(
            public_address(&reply, &[0; 12]),
            None,
            "someone else's answer"
        );
        assert_eq!(public_address(&request, &id), None);
    }

    #[test]
    fn survives_garbage() {
        let now = Instant::now();
        let mut c = ready(now);
        for len in 0..64 {
            for fill in [0x00, 0x40, 0x7F, 0xFF] {
                assert_eq!(c.handle_packet(&vec![fill; len], now), None);
            }
        }
    }
}
