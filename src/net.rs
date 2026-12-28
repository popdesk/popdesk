//! The encrypted connection between two PCs.
//!
//! One thread per connection drives WebRTC. It tries every direct route and the
//! relay at the same time, and uses the best one that works.

use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{RtpWrite, SeqNo, Ssrc};
use str0m::{Candidate, Event, Input, Output, Rtc};

use crate::bulk;
use crate::lateness::{Brake, Speed, TOO_LATE, Watch};
use crate::pairing::Role;
use crate::pieces::{self, Assembler};
use crate::protocol::{CONTROL_CHANNEL, POINTER_CHANNEL, decode, encode};
use crate::resend::{Batch, Inbox, Outbox};
use crate::room::{self, Room, RoomClient, RoomEvent};
use crate::signal::IceServer;
use crate::turn::{self, Status, TurnClient};

const FIRST_BITRATE: u64 = 4_000_000;
pub const MAX_BITRATE: u64 = 30_000_000;
/// Over a long distance it takes too long to notice that the line is full, so
/// stay further away from finding out.
const FAR: Duration = Duration::from_millis(60);
const MAX_BITRATE_FAR: u64 = 12_000_000;
/// The same while files are on their way. They have more use for a fast line.
const MAX_FILE_BITRATE: u64 = 200_000_000;
const MAX_FILE_BITRATE_FAR: u64 = 60_000_000;
/// What video gets at most during that time, and at least half of the line.
const VIDEO_NEXT_TO_FILES: f64 = 8_000_000.0;
/// Files go this much slower as long as the picture arrives late.
const FILES_WHILE_LATE: f64 = 0.3;
/// Up to this round trip, the usual reliable channel is the fastest for files.
const NEAR: Duration = Duration::from_millis(1);
/// The part of the line that video may fill, including its spare packets.
const VIDEO_SHARE: f64 = 0.85;
const CONNECT_WITHIN: Duration = Duration::from_secs(20);
/// WebRTC always has something to send, so this much silence means the other PC
/// is gone. Shorter hiccups recover by themselves.
const LOST_AFTER: Duration = Duration::from_secs(8);
/// How long saying goodbye may take.
const GOODBYE_WITHIN: Duration = Duration::from_millis(300);
/// Skip new frames while more than this much video is still waiting to be sent.
const MAX_QUEUE: Duration = Duration::from_millis(60);
const STUN_TRIES: u32 = 4;

/// Connection details the PCs swap through the server, encrypted with the one-time code.
#[derive(Serialize, Deserialize)]
pub enum Setup {
    Offer(SdpOffer),
    Answer(SdpAnswer),
    Candidate(String),
    /// Meet here if nothing better works. Versions before 0.1.5 skip this.
    Room(Room),
    /// This version takes files as packets of their own. Older ones skip this too.
    FastFiles,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quality {
    pub round_trip: Option<Duration>,
    /// Going through Cloudflare instead of straight to the other PC.
    pub relayed: bool,
    /// Lost packets, from 0 to 1.
    pub loss: f32,
}

pub enum LinkEvent {
    /// Pass this to the other PC.
    Setup(Setup),
    Connected,
    Video {
        data: Arc<[u8]>,
        /// False when a frame before this one was lost.
        intact: bool,
    },
    /// Sent with `send_control` or `send_small`.
    Control(Vec<u8>),
    Pointer(Vec<u8>),
    /// The viewer can't continue without a complete picture.
    KeyframeWanted,
    /// How fast the network can currently carry video.
    Bitrate(u64),
    Quality(Quality),
    /// The connection is over. Nothing follows.
    Closed(String),
}

enum Command {
    Packet {
        socket: usize,
        source: SocketAddr,
        data: Vec<u8>,
    },
    Setup(Setup),
    Room(RoomEvent),
    Video {
        data: Vec<u8>,
        captured: Instant,
    },
    Control(Vec<u8>),
    File(Vec<u8>),
    ForgetFiles,
    Small(Vec<u8>),
    Pointer(Vec<u8>),
    RequestKeyframe,
    Close,
    #[cfg(test)]
    Vanish,
}

/// What travels on the pointer channel, where any packet can get lost.
#[derive(Serialize, Deserialize)]
enum Datagram {
    Pointer(Vec<u8>),
    Batch(Batch),
    /// Every message before this number has arrived.
    Got(u32),
    /// How many milliseconds later than usual video arrives.
    Late(u16),
    /// Which pieces of files have arrived.
    Files(bulk::Report),
}

/// A handle to a connection. The connection ends when `close` is called.
#[derive(Clone)]
pub struct Link {
    commands: Sender<Command>,
    state: Arc<State>,
}

/// What the network thread lets others look at.
#[derive(Default)]
struct State {
    congested: AtomicBool,
    fast_files: AtomicBool,
    is_near: AtomicBool,
}

pub struct Options {
    pub role: Role,
    pub servers: Vec<IceServer>,
    /// The relay of this PC's own server, when it has no TURN server.
    pub room: Option<Room>,
    /// Never connect directly. Used to test the relay.
    pub relay_only: bool,
}

impl Link {
    pub fn start(options: Options, mut on_event: impl FnMut(LinkEvent) + Send + 'static) -> Self {
        let (commands, inbox) = channel();
        let state = Arc::new(State::default());
        let link = Self {
            commands: commands.clone(),
            state: state.clone(),
        };
        std::thread::Builder::new()
            .name("link".into())
            .spawn(move || {
                let result = Session::new(&options, commands, state, &mut on_event)
                    .and_then(|mut session| session.run(&inbox));
                let reason = match result {
                    Ok(reason) => reason,
                    Err(error) => format!("{error:#}"),
                };
                on_event(LinkEvent::Closed(reason));
            })
            .expect("the system can start a thread");
        link
    }

    pub fn setup(&self, setup: Setup) {
        self.send(Command::Setup(setup));
    }

    pub fn send_video(&self, data: Vec<u8>, captured: Instant) {
        self.send(Command::Video { data, captured });
    }

    /// For keys, clicks and other small messages. Always arrives, in order, and a
    /// lost packet hardly delays it.
    pub fn send_small(&self, data: Vec<u8>) {
        self.send(Command::Small(data));
    }

    /// For anything large. Always arrives, in order.
    pub fn send_control(&self, data: Vec<u8>) {
        self.send(Command::Control(data));
    }

    /// For the contents of files. Always arrives, in order, and lets video go first.
    pub fn send_file(&self, data: Vec<u8>) {
        self.send(Command::File(data));
    }

    /// Drops what `send_file` hasn't sent yet.
    pub fn forget_files(&self) {
        self.send(Command::ForgetFiles);
    }

    /// Whether both PCs know the fast way for files. Settled before `Connected`.
    pub fn has_fast_files(&self) -> bool {
        self.state.fast_files.load(Ordering::Relaxed)
    }

    /// Whether the two PCs are so close that files don't need a special way.
    pub fn is_near(&self) -> bool {
        self.state.is_near.load(Ordering::Relaxed)
    }

    /// Arrives quickly or not at all.
    pub fn send_pointer(&self, data: Vec<u8>) {
        self.send(Command::Pointer(data));
    }

    pub fn request_keyframe(&self) {
        self.send(Command::RequestKeyframe);
    }

    /// True while the network is behind. Skip a frame rather than add to the queue.
    pub fn is_congested(&self) -> bool {
        self.state.congested.load(Ordering::Relaxed)
    }

    pub fn close(&self) {
        self.send(Command::Close);
    }

    fn send(&self, command: Command) {
        // Fails only when the connection is over, which `Closed` already reported.
        let _ = self.commands.send(command);
    }
}

struct Socket {
    udp: Arc<UdpSocket>,
    address: SocketAddr,
    /// The outstanding question "what's my public address?".
    stun: Option<StunRequest>,
}

struct StunRequest {
    id: [u8; 12],
    bytes: Vec<u8>,
    tries: u32,
    retry_at: Instant,
}

#[derive(PartialEq)]
enum RoomState {
    Entering,
    /// Connected, but WebRTC doesn't know the route yet.
    Open,
    InUse,
    UsedUp,
}

struct Session<'a> {
    on_event: &'a mut (dyn FnMut(LinkEvent) + Send),
    commands: Sender<Command>,
    role: Role,
    rtc: Rtc,
    relay_only: bool,
    sockets: Vec<Socket>,
    stun_server: Option<SocketAddr>,
    turn: Option<(TurnClient, usize)>,
    relayed_address: Option<SocketAddr>,
    remote_relays: HashSet<SocketAddr>,
    /// Offered to the other PC, unless that one offers a room first.
    own_room: Option<Room>,
    room: Option<RoomClient>,
    room_state: RoomState,
    pending_offer: Option<SdpPendingOffer>,
    /// Candidates can overtake the offer or answer they belong to.
    early_candidates: Option<Vec<Candidate>>,
    video: Option<Mid>,
    control: Option<ChannelId>,
    pointer: Option<ChannelId>,
    first_frame: Option<Instant>,
    frame: u32,
    packet: SeqNo,
    assembler: Assembler,
    /// Waiting for room in the control channel.
    control_queue: VecDeque<Vec<u8>>,
    outbox: Outbox,
    inbox: Inbox,
    files_out: bulk::Sender,
    files_in: bulk::Receiver,
    peer_has_fast_files: bool,
    file_packet: SeqNo,
    had_files: bool,
    /// The picture was late the last time it was asked for.
    is_late: bool,
    /// Where files filled the line the last time. Not worth trying again for a while.
    ceiling: f64,
    video_load: Load,
    /// Everything goes through the room, instead of directly or through TURN.
    through_room: bool,
    room_load: Load,
    room_speed: Speed,
    watch: Watch,
    brake: Brake,
    round_trip: Duration,
    loss: f32,
    queued_bytes: usize,
    bitrate: u64,
    state: Arc<State>,
    connected: bool,
    give_up_at: Option<Instant>,
}

impl<'a> Session<'a> {
    fn new(
        options: &Options,
        commands: Sender<Command>,
        state: Arc<State>,
        on_event: &'a mut (dyn FnMut(LinkEvent) + Send),
    ) -> Result<Self> {
        let now = Instant::now();
        let mut rtc = Rtc::builder()
            .clear_codecs()
            .enable_h264(true)
            // We cut frames into packets ourselves, to add spares.
            .set_rtp_mode(true)
            .enable_bwe(Some(Bitrate::bps(FIRST_BITRATE)))
            .set_bwe_smoothing(false)
            .set_stats_interval(Some(Duration::from_secs(1)))
            .build(now);
        rtc.bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::bps(MAX_BITRATE));

        let sockets = open_sockets(&commands)?;
        if !options.relay_only {
            for socket in &sockets {
                rtc.add_local_candidate(Candidate::host(socket.address, "udp")?);
            }
        }

        let stun_server = find_server(&options.servers, "stun:").map(|(address, _)| address);
        // The relay only offers IPv4 addresses.
        let main = sockets.iter().position(|s| s.address.is_ipv4());
        let turn = find_server(&options.servers, "turn:").zip(main).and_then(
            |((address, server), socket)| {
                let username = server.username.clone()?;
                let password = server.credential.clone()?;
                let client = TurnClient::new(address, username, password, now);
                Some((client, socket))
            },
        );
        if options.relay_only && turn.is_none() && options.room.is_none() {
            bail!("no relay is available");
        }

        let mut session = Self {
            on_event,
            commands,
            role: options.role,
            rtc,
            relay_only: options.relay_only,
            sockets,
            stun_server,
            turn,
            relayed_address: None,
            remote_relays: HashSet::new(),
            own_room: options.room.clone(),
            room: None,
            room_state: RoomState::Entering,
            pending_offer: None,
            early_candidates: Some(Vec::new()),
            video: None,
            control: None,
            pointer: None,
            first_frame: None,
            frame: 0,
            packet: SeqNo::from(0),
            assembler: Assembler::default(),
            control_queue: VecDeque::new(),
            outbox: Outbox::default(),
            inbox: Inbox::default(),
            files_out: bulk::Sender::new(now),
            files_in: bulk::Receiver::default(),
            peer_has_fast_files: false,
            file_packet: SeqNo::from(0),
            had_files: false,
            is_late: false,
            ceiling: f64::INFINITY,
            video_load: Load::new(now),
            through_room: false,
            room_load: Load::new(now),
            room_speed: Speed::new(FIRST_BITRATE),
            watch: Watch::default(),
            brake: Brake::default(),
            round_trip: Duration::from_millis(100),
            loss: 0.0,
            queued_bytes: 0,
            bitrate: FIRST_BITRATE,
            state,
            connected: false,
            // The viewer first waits for someone to press Accept.
            give_up_at: (options.role == Role::Host).then(|| now + CONNECT_WITHIN),
        };
        session.ask_public_addresses(now);
        if options.role == Role::Viewer {
            // Before the offer, so the host knows whether it has to offer a room.
            session.offer_room();
            (session.on_event)(LinkEvent::Setup(Setup::FastFiles));
            session.make_offer()?;
        }
        Ok(session)
    }

    /// Runs until the connection ends, and returns why it did.
    fn run(&mut self, inbox: &Receiver<Command>) -> Result<String> {
        loop {
            let rtc_deadline = self.drain()?;
            let deadline = [self.next_own_deadline(), Some(rtc_deadline)]
                .into_iter()
                .flatten()
                .min()
                .expect("one is always set");

            let wait = deadline.saturating_duration_since(Instant::now());
            let command = match inbox.recv_timeout(wait) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok("closed".into()),
            };
            let now = Instant::now();
            if let Some(command) = command {
                if let Command::Close = command {
                    self.say_goodbye(now + GOODBYE_WITHIN)?;
                    return Ok("closed".into());
                }
                #[cfg(test)]
                if let Command::Vanish = command {
                    return Ok("vanished".into());
                }
                self.handle(command, now)?;
                self.drain()?;
            }
            // Checked after every command, so a busy connection can't starve timers.
            if now >= deadline {
                self.handle_own_deadlines(now)?;
                self.drain()?;
                self.rtc.handle_input(Input::Timeout(now))?;
            }
            if self.give_up_at.is_some_and(|at| now >= at) {
                bail!(if self.room_state == RoomState::UsedUp {
                    "the server's relay is used up for today, and a direct connection isn't possible"
                } else if self.connected {
                    "the connection was lost"
                } else {
                    "the two PCs couldn't reach each other"
                });
            }
            if !self.rtc.is_alive() {
                return Ok("the other PC disconnected".into());
            }
        }
    }

    /// Tells the other PC we're leaving, so it doesn't have to work that out from silence.
    fn say_goodbye(&mut self, until: Instant) -> Result<()> {
        self.rtc.close()?;
        while self.rtc.is_alive() && Instant::now() < until {
            let next = self.drain()?.min(until);
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
            self.rtc.handle_input(Input::Timeout(Instant::now()))?;
        }
        Ok(())
    }

    /// Sends everything WebRTC has ready, and returns when it next needs attention.
    fn drain(&mut self) -> Result<Instant> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(at) => {
                    self.flush_turn();
                    let waiting = self.queued_bytes as u64 * 8 * 1000 / self.bitrate.max(1);
                    let is_full = self.room.as_ref().is_some_and(RoomClient::is_full);
                    let congested =
                        waiting > MAX_QUEUE.as_millis() as u64 || self.through_room && is_full;
                    self.state.congested.store(congested, Ordering::Relaxed);
                    return Ok(at);
                }
                Output::Transmit(packet) => {
                    let size = packet.contents.len();
                    self.queued_bytes = self.queued_bytes.saturating_sub(size);
                    let through_room = packet.proto == Protocol::Tls;
                    // Everything but the checks of all routes goes the best way.
                    let is_check = packet.contents.first().is_none_or(|kind| *kind < 20);
                    if !is_check && through_room != self.through_room {
                        self.route_changed(through_room);
                    }
                    if through_room {
                        self.room_load.add(size, Instant::now());
                        if let Some(room) = &self.room {
                            room.send(packet.contents.into());
                        }
                    } else if Some(packet.source) == self.relayed_address {
                        if let Some((turn, _)) = &mut self.turn {
                            turn.send_to(packet.destination, &packet.contents, Instant::now());
                        }
                        self.flush_turn();
                    } else if let Some(socket) =
                        self.sockets.iter().find(|s| s.address == packet.source)
                    {
                        // An unreachable route is normal while trying them all.
                        let _ = socket.udp.send_to(&packet.contents, packet.destination);
                    }
                }
                Output::Event(event) => self.handle_event(event)?,
            }
        }
    }

    fn route_changed(&mut self, through_room: bool) {
        self.through_room = through_room;
        self.room_speed = Speed::new(FIRST_BITRATE);
        self.watch = Watch::default();
        self.files_out.route_changed();
        self.share_bitrate();
    }

    /// Something was this much later than usual.
    fn handle_lateness(&mut self, late: Duration, now: Instant) {
        self.is_late = late > TOO_LATE;
        if self.through_room {
            let sent = self.room_load.add(0, now) * 8.0;
            self.room_speed.report(late, sent, self.round_trip, now);
        } else {
            let (bits, share) = (self.unbraked_bitrate(), self.brake.share());
            self.brake
                .report(late, self.round_trip, self.had_files, now);
            if self.had_files && self.brake.share() < share {
                self.ceiling = bits * 0.88;
            }
        }
        self.share_bitrate();
    }

    fn handle_event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Connected => {
                self.connected = true;
                self.give_up_at = Some(Instant::now() + LOST_AFTER);
            }
            Event::MediaAdded(media) if media.mid != files_mid() => self.video = Some(media.mid),
            Event::RtpPacket(packet) if packet.header.ssrc == file_stream(self.other_role()) => {
                for message in self.files_in.add(&packet.payload, Instant::now()) {
                    (self.on_event)(LinkEvent::Control(message));
                }
            }
            Event::RtpPacket(packet) => {
                self.assembler.add(&packet.payload);
                self.deliver_frames(Instant::now());
                if Assembler::is_first(&packet.payload)
                    && let Some(late) = self.watch.frame(packet.timestamp, packet.header.timestamp)
                {
                    let late = late.as_millis().min(9999) as u16;
                    self.send_datagram(&Datagram::Late(late))?;
                }
            }
            Event::KeyframeRequest(_) => (self.on_event)(LinkEvent::KeyframeWanted),
            Event::ChannelOpen(id, label) => match label.as_str() {
                CONTROL_CHANNEL => {
                    // Only now does everything that's sent arrive.
                    self.control = Some(id);
                    (self.on_event)(LinkEvent::Connected);
                }
                POINTER_CHANNEL => self.pointer = Some(id),
                _ => {}
            },
            Event::ChannelData(message) => {
                if Some(message.id) == self.control {
                    (self.on_event)(LinkEvent::Control(message.data));
                } else if Some(message.id) == self.pointer {
                    match decode(&message.data) {
                        Some(Datagram::Pointer(data)) => (self.on_event)(LinkEvent::Pointer(data)),
                        Some(Datagram::Batch(batch)) => {
                            let (messages, next) = self.inbox.receive(batch);
                            for message in messages {
                                (self.on_event)(LinkEvent::Control(message));
                            }
                            self.send_datagram(&Datagram::Got(next))?;
                        }
                        Some(Datagram::Got(next)) => {
                            self.outbox.confirmed(next, Instant::now());
                            self.send_batch(Instant::now())?;
                        }
                        Some(Datagram::Late(late)) => {
                            let late = Duration::from_millis(late.into());
                            self.handle_lateness(late, Instant::now());
                        }
                        Some(Datagram::Files(report)) => {
                            let now = Instant::now();
                            let late = self.files_out.arrived(&report, now);
                            // On other routes, the usual estimate already knows.
                            if let Some(late) = late.filter(|_| self.through_room) {
                                self.handle_lateness(late, now);
                            }
                        }
                        None => {}
                    }
                }
            }
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                self.bitrate = estimate.as_u64();
                self.share_bitrate();
            }
            Event::PeerStats(stats) => {
                let pair = stats.selected_candidate_pair;
                let relayed = pair.as_ref().is_some_and(|pair| {
                    pair.protocol == Protocol::Tls
                        || Some(pair.local.addr) == self.relayed_address
                        || self.remote_relays.contains(&pair.remote.addr)
                });
                let round_trip = pair.and_then(|p| p.current_round_trip_time).or(stats.rtt);
                self.loss = stats
                    .egress_loss_fraction
                    .or(stats.ingress_loss_fraction)
                    .unwrap_or(0.0);
                if let Some(round_trip) = round_trip {
                    self.round_trip = round_trip;
                    let is_near = round_trip <= NEAR;
                    self.state.is_near.store(is_near, Ordering::Relaxed);
                    self.share_bitrate();
                }
                (self.on_event)(LinkEvent::Quality(Quality {
                    round_trip,
                    relayed,
                    loss: self.loss,
                }));
            }
            _ => {}
        }
        Ok(())
    }

    fn handle(&mut self, command: Command, now: Instant) -> Result<()> {
        match command {
            Command::Packet {
                socket,
                source,
                data,
            } => self.handle_packet(socket, source, &data, now)?,
            Command::Setup(setup) => self.handle_setup(setup)?,
            Command::Room(event) => self.handle_room(event, now)?,
            Command::Video { data, captured } => self.send_frame(&data, captured)?,
            Command::Control(data) => {
                self.control_queue.push_back(data);
                self.flush_control()?;
            }
            Command::File(data) if self.state.fast_files.load(Ordering::Relaxed) => {
                self.files_out.push(data, now);
            }
            Command::File(data) => {
                self.control_queue.push_back(data);
                self.flush_control()?;
            }
            Command::ForgetFiles => self.files_out.forget_waiting(),
            Command::Small(data) => {
                self.outbox.push(data, now);
                self.send_batch(now)?;
            }
            Command::Pointer(data) => self.send_datagram(&Datagram::Pointer(data))?,
            Command::RequestKeyframe => {
                let mut direct = self.rtc.direct_api();
                // Missing before the first frame arrives, which is a keyframe anyway.
                if let Some(stream) = self
                    .video
                    .and_then(|mid| direct.stream_rx_by_mid(mid, None))
                {
                    stream.request_keyframe(KeyframeRequestKind::Pli);
                }
            }
            _ => unreachable!("handled by `run`"),
        }
        Ok(())
    }

    fn send_frame(&mut self, data: &[u8], captured: Instant) -> Result<()> {
        let Some(mid) = self.video else {
            return Ok(());
        };
        let Some(&pt) = self.rtc.media(mid).and_then(|m| m.remote_pts().first()) else {
            return Ok(());
        };
        let first = *self.first_frame.get_or_insert(captured);
        let time = captured.saturating_duration_since(first).as_micros() as u64 * 9 / 100;
        let packets = pieces::split(self.frame, data, self.loss);
        self.frame += 1;
        let bytes = packets.iter().map(Vec::len).sum();
        self.video_load.add(bytes, Instant::now());
        for packet in packets {
            self.queued_bytes += packet.len();
            let number = self.packet.inc();
            let mut direct = self.rtc.direct_api();
            let Some(stream) = direct.stream_tx_by_mid(mid, None) else {
                return Ok(());
            };
            // The connection to the room finds the right pace by itself.
            stream.set_unpaced(self.through_room);
            let packet = RtpWrite::new(pt, number, time as u32, captured, packet);
            stream.write_rtp(packet.nackable(true));
            self.drain()?;
        }
        Ok(())
    }

    /// Files get what the picture leaves over.
    fn send_files(&mut self, now: Instant) -> Result<()> {
        let has_files = !self.files_out.is_idle();
        if has_files != self.had_files {
            self.had_files = has_files;
            self.share_bitrate();
        }
        if self.files_out.deadline().is_none_or(|at| at > now) {
            return Ok(());
        }
        let total = self.total_bitrate() / 8.0;
        let mut rate = (total * 0.95 - self.video_load.add(0, now)).max(total * 0.1);
        if self.is_late && !self.through_room {
            // Lets what's piled up on the way drain at once.
            rate *= FILES_WHILE_LATE;
        }
        let Some(video) = self.video else {
            return Ok(());
        };
        let Some(&pt) = self.rtc.media(video).and_then(|m| m.remote_pts().first()) else {
            return Ok(());
        };
        for packet in self.files_out.packets(rate, self.round_trip, now) {
            self.queued_bytes += packet.len();
            let number = self.file_packet.inc();
            let mut direct = self.rtc.direct_api();
            let Some(stream) = direct.stream_tx(&file_stream(self.role)) else {
                return Ok(());
            };
            stream.set_unpaced(self.through_room);
            stream.write_rtp(RtpWrite::new(pt, number, *number as u32, now, packet));
        }
        self.drain()?;
        Ok(())
    }

    fn deliver_frames(&mut self, now: Instant) {
        while let Some((data, intact)) = self.assembler.next(now, self.patience()) {
            (self.on_event)(LinkEvent::Video { data, intact });
        }
    }

    /// Long enough for a lost packet to be asked for and sent again.
    fn patience(&self) -> Duration {
        (self.round_trip * 3 / 2 + Duration::from_millis(50))
            .clamp(Duration::from_millis(80), Duration::from_millis(600))
    }

    /// Works out how much video to send, and whether to look for more room.
    fn share_bitrate(&mut self) {
        let max = self.max_bitrate();
        let total = self.total_bitrate();
        let goal = if self.through_room {
            0
        } else if self.brake.is_careful(Instant::now()) {
            total as u64
        } else {
            max
        };
        self.rtc
            .bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::bps(goal));
        let share = if self.had_files {
            // When the line gets too full, the files give way first.
            let half = self.unbraked_bitrate() / 2.0;
            half.min(VIDEO_NEXT_TO_FILES).min(total * VIDEO_SHARE)
        } else {
            total.min(MAX_BITRATE as f64) * VIDEO_SHARE
        };
        let video = share / pieces::OVERHEAD;
        (self.on_event)(LinkEvent::Bitrate(video as u64));
    }

    fn unbraked_bitrate(&self) -> f64 {
        let max = self.max_bitrate() as f64;
        if self.through_room {
            self.room_speed.bits().min(max)
        } else {
            let is_known = self.had_files && self.brake.is_careful(Instant::now());
            let ceiling = if is_known { self.ceiling } else { max };
            max.min(self.bitrate as f64).min(ceiling)
        }
    }

    /// Bits a second for everything together.
    fn total_bitrate(&self) -> f64 {
        let share = if self.through_room {
            1.0
        } else {
            self.brake.share()
        };
        self.unbraked_bitrate() * share
    }

    fn max_bitrate(&self) -> u64 {
        match (self.round_trip > FAR, self.had_files) {
            (true, false) => MAX_BITRATE_FAR,
            (false, false) => MAX_BITRATE,
            (true, true) => MAX_FILE_BITRATE_FAR,
            (false, true) => MAX_FILE_BITRATE,
        }
    }

    /// Sends what fits. The rest follows as soon as there's room.
    fn flush_control(&mut self) -> Result<()> {
        while let Some(data) = self.control_queue.front() {
            let Some(mut channel) = self.control.and_then(|id| self.rtc.channel(id)) else {
                return Ok(());
            };
            if !channel.write(true, data)? {
                return Ok(());
            }
            self.control_queue.pop_front();
            self.drain()?;
        }
        Ok(())
    }

    fn send_batch(&mut self, now: Instant) -> Result<()> {
        match self.outbox.batch(now) {
            Some(batch) => self.send_datagram(&Datagram::Batch(batch)),
            None => Ok(()),
        }
    }

    fn send_datagram(&mut self, datagram: &Datagram) -> Result<()> {
        if let Some(mut channel) = self.pointer.and_then(|id| self.rtc.channel(id)) {
            channel.write(true, &encode(datagram))?;
        }
        Ok(())
    }

    fn handle_packet(
        &mut self,
        index: usize,
        source: SocketAddr,
        data: &[u8],
        now: Instant,
    ) -> Result<()> {
        let local = self.sockets[index].address;
        if Some(source) == self.stun_server
            && let Some(request) = &self.sockets[index].stun
            && let Some(public) = turn::public_address(data, &request.id)
        {
            self.sockets[index].stun = None;
            if !self.relay_only && public != local {
                self.add_candidate(Candidate::server_reflexive(public, local, "udp")?);
            }
            return Ok(());
        }

        if let Some((turn, socket)) = &mut self.turn
            && *socket == index
            && source == turn.server()
        {
            let received = turn.handle_packet(data, now);
            let ready = match turn.status() {
                Status::Ready { relayed, .. } if self.relayed_address.is_none() => Some(*relayed),
                _ => None,
            };
            if let (Some((peer, data)), Some(relayed)) = (received, self.relayed_address) {
                self.receive(Protocol::Udp, peer, relayed, data, now)?;
            }
            if let Some(relayed) = ready {
                self.relayed_address = Some(relayed);
                self.add_candidate(Candidate::relayed(relayed, local, "udp")?);
            }
            self.flush_turn();
            return Ok(());
        }
        self.receive(Protocol::Udp, source, local, data, now)
    }

    fn receive(
        &mut self,
        proto: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        data: &[u8],
        now: Instant,
    ) -> Result<()> {
        // Anyone can send packets to this port. Skip what isn't WebRTC.
        let Ok(contents) = data.try_into() else {
            return Ok(());
        };
        let input = Input::Receive(
            now,
            Receive {
                proto,
                source,
                destination,
                contents,
            },
        );
        if self.rtc.accepts(&input) {
            if self.connected {
                self.give_up_at = Some(now + LOST_AFTER);
            }
            self.rtc.handle_input(input)?;
        }
        Ok(())
    }

    fn make_offer(&mut self) -> Result<()> {
        let mut change = self.rtc.sdp_api();
        let video = change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        change.add_channel_with_config(ChannelConfig {
            label: CONTROL_CHANNEL.into(),
            ..Default::default()
        });
        change.add_channel_with_config(ChannelConfig {
            label: POINTER_CHANNEL.into(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            ..Default::default()
        });
        let (offer, pending) = change.apply().context("nothing to offer")?;
        self.video = Some(video);
        self.pending_offer = Some(pending);
        (self.on_event)(LinkEvent::Setup(Setup::Offer(offer)));
        Ok(())
    }

    fn handle_setup(&mut self, setup: Setup) -> Result<()> {
        match setup {
            Setup::Offer(offer) => {
                if self.room.is_none() {
                    self.offer_room();
                }
                (self.on_event)(LinkEvent::Setup(Setup::FastFiles));
                let answer = self.rtc.sdp_api().accept_offer(offer)?;
                (self.on_event)(LinkEvent::Setup(Setup::Answer(answer)));
            }
            Setup::Answer(answer) => {
                let pending = self.pending_offer.take().context("unexpected answer")?;
                self.rtc.sdp_api().accept_answer(pending, answer)?;
                self.give_up_at = Some(Instant::now() + CONNECT_WITHIN);
            }
            Setup::Candidate(text) => {
                // Skip kinds of address this version doesn't know.
                let Ok(candidate) = Candidate::from_sdp_string(&text) else {
                    return Ok(());
                };
                if text.contains(" typ relay") {
                    self.remote_relays.insert(candidate.addr());
                }
                match &mut self.early_candidates {
                    Some(early) => early.push(candidate),
                    None => self.rtc.add_remote_candidate(candidate),
                }
                return Ok(());
            }
            Setup::FastFiles => {
                self.peer_has_fast_files = true;
                return Ok(());
            }
            Setup::Room(room) => {
                if self.room.is_none() {
                    self.enter_room(&room);
                }
                return Ok(());
            }
        }
        for candidate in self.early_candidates.take().unwrap_or_default() {
            self.drain()?;
            self.rtc.add_remote_candidate(candidate);
        }
        if self.peer_has_fast_files {
            let (out, back) = (file_stream(self.role), file_stream(self.other_role()));
            let mut direct = self.rtc.direct_api();
            direct.declare_media(files_mid(), MediaKind::Video);
            // The second numbers are for filling up the line while measuring it.
            direct.declare_stream_tx(out, Some((*out + 0x10).into()), files_mid(), None);
            direct
                .expect_stream_rx(back, Some((*back + 0x10).into()), files_mid(), None)
                .suppress_nack(true);
            self.state.fast_files.store(true, Ordering::Relaxed);
        }
        self.use_room()
    }

    fn other_role(&self) -> Role {
        match self.role {
            Role::Viewer => Role::Host,
            Role::Host => Role::Viewer,
        }
    }

    fn offer_room(&mut self) {
        if let Some(room) = self.own_room.take() {
            self.enter_room(&room);
            (self.on_event)(LinkEvent::Setup(Setup::Room(room)));
        }
    }

    fn enter_room(&mut self, room: &Room) {
        let commands = self.commands.clone();
        self.room = RoomClient::enter(room, self.role, move |event| {
            commands.send(Command::Room(event)).is_ok()
        });
    }

    fn handle_room(&mut self, event: RoomEvent, now: Instant) -> Result<()> {
        match event {
            RoomEvent::Open => {
                if self.room_state == RoomState::Entering {
                    self.room_state = RoomState::Open;
                }
                self.use_room()
            }
            RoomEvent::Packet(data) => {
                let (me, peer) = self.room_addresses();
                self.receive(Protocol::Tls, peer, me, &data, now)
            }
            RoomEvent::UsedUp => {
                self.room_state = RoomState::UsedUp;
                Ok(())
            }
        }
    }

    /// Adds the way through the room, once the two PCs know each other. WebRTC ranks
    /// a relay over TLS last, so it's only used when nothing else works.
    fn use_room(&mut self) -> Result<()> {
        if self.room_state == RoomState::Open && self.early_candidates.is_none() {
            self.room_state = RoomState::InUse;
            let (me, peer) = self.room_addresses();
            self.rtc
                .add_local_candidate(Candidate::relayed(me, me, "tls")?);
            self.rtc
                .add_remote_candidate(Candidate::relayed(peer, peer, "tls")?);
        }
        Ok(())
    }

    fn room_addresses(&self) -> (SocketAddr, SocketAddr) {
        (room::address(self.role), room::address(self.other_role()))
    }

    fn add_candidate(&mut self, candidate: Candidate) {
        let text = candidate.to_sdp_string();
        if self.rtc.add_local_candidate(candidate).is_some() {
            (self.on_event)(LinkEvent::Setup(Setup::Candidate(text)));
        }
    }

    fn ask_public_addresses(&mut self, now: Instant) {
        let Some(server) = self.stun_server else {
            return;
        };
        for socket in &mut self.sockets {
            if socket.address.is_ipv4() == server.is_ipv4() {
                let (id, bytes) = turn::public_address_request();
                let _ = socket.udp.send_to(&bytes, server);
                socket.stun = Some(StunRequest {
                    id,
                    bytes,
                    tries: 1,
                    retry_at: now + Duration::from_millis(250),
                });
            }
        }
        self.flush_turn();
    }

    fn next_own_deadline(&self) -> Option<Instant> {
        let stun = self.sockets.iter().filter_map(|s| s.stun.as_ref());
        let turn = self.turn.as_ref().and_then(|(turn, _)| turn.poll_timeout());
        let blocked = (self.control.is_some() && !self.control_queue.is_empty())
            .then(|| Instant::now() + Duration::from_millis(5));
        stun.map(|request| request.retry_at)
            .chain(turn)
            .chain(self.give_up_at)
            .chain(self.assembler.deadline(self.patience()))
            .chain(self.outbox.deadline())
            .chain(self.files_out.deadline())
            .chain(self.files_in.deadline())
            .chain(blocked)
            .min()
    }

    fn handle_own_deadlines(&mut self, now: Instant) -> Result<()> {
        self.deliver_frames(now);
        self.send_batch(now)?;
        if let Some(report) = self.files_in.report(now) {
            self.send_datagram(&Datagram::Files(report))?;
        }
        self.send_files(now)?;
        self.drain()?;
        self.flush_control()?;
        for socket in &mut self.sockets {
            let Some(request) = &mut socket.stun else {
                continue;
            };
            if request.retry_at > now {
                continue;
            }
            if request.tries >= STUN_TRIES {
                socket.stun = None;
                continue;
            }
            request.tries += 1;
            request.retry_at = now + Duration::from_millis(250) * request.tries;
            if let Some(server) = self.stun_server {
                let _ = socket.udp.send_to(&request.bytes, server);
            }
        }
        if let Some((turn, _)) = &mut self.turn {
            turn.handle_timeout(now);
        }
        self.flush_turn();
        Ok(())
    }

    fn flush_turn(&mut self) {
        if let Some((turn, socket)) = &mut self.turn {
            while let Some(packet) = turn.poll_transmit() {
                let _ = self.sockets[*socket].udp.send_to(&packet, turn.server());
            }
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // Frees the relay address now instead of in ten minutes.
        if let Some((turn, _)) = &mut self.turn {
            turn.close();
        }
        self.flush_turn();
    }
}

/// How many bytes a second go somewhere, lately.
struct Load {
    bytes: f64,
    at: Instant,
}

impl Load {
    const OVER: f64 = 0.3;

    fn new(now: Instant) -> Self {
        Self {
            bytes: 0.0,
            at: now,
        }
    }

    /// Counts some more, and returns the result.
    fn add(&mut self, bytes: usize, now: Instant) -> f64 {
        let time = now.saturating_duration_since(self.at).as_secs_f64();
        self.bytes = self.bytes * (-time / Self::OVER).exp() + bytes as f64 / Self::OVER;
        self.at = now;
        self.bytes
    }
}

fn files_mid() -> Mid {
    Mid::from("files")
}

/// The number of the stream that carries files from this PC.
fn file_stream(from: Role) -> Ssrc {
    match from {
        Role::Viewer => 0x6669_6c01.into(),
        Role::Host => 0x6669_6c02.into(),
    }
}

/// Opens a port on every network this PC is connected to.
fn open_sockets(commands: &Sender<Command>) -> Result<Vec<Socket>> {
    let mut sockets = Vec::new();
    for interface in if_addrs::get_if_addrs().context("couldn't list the networks")? {
        let ip = interface.ip();
        if !is_usable(ip) {
            continue;
        }
        let Ok(udp) = UdpSocket::bind((ip, 0)) else {
            continue;
        };
        let udp = Arc::new(udp);
        let address = udp.local_addr()?;
        // Room for a whole keyframe that arrives at once.
        let options = socket2::SockRef::from(&*udp);
        let _ = options.set_recv_buffer_size(4 << 20);
        let _ = options.set_send_buffer_size(4 << 20);
        listen(sockets.len(), udp.clone(), commands.clone())?;
        sockets.push(Socket {
            udp,
            address,
            stun: None,
        });
    }
    if sockets.is_empty() {
        bail!("this PC isn't connected to a network");
    }
    Ok(sockets)
}

fn is_usable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local(),
        IpAddr::V6(ip) => !ip.is_loopback() && !ip.is_unicast_link_local(),
    }
}

fn listen(socket: usize, udp: Arc<UdpSocket>, commands: Sender<Command>) -> Result<()> {
    // Wakes up now and then to notice that the connection is over.
    udp.set_read_timeout(Some(Duration::from_millis(500)))?;
    let closed = Arc::downgrade(&udp);
    std::thread::Builder::new()
        .name("udp".into())
        .spawn(move || {
            let mut buffer = [0; 2048];
            loop {
                match udp.recv_from(&mut buffer) {
                    Ok((len, source)) => {
                        let data = buffer[..len].to_vec();
                        let packet = Command::Packet {
                            socket,
                            source,
                            data,
                        };
                        if commands.send(packet).is_err() {
                            return;
                        }
                    }
                    // The session holds the only other reference to the socket.
                    Err(_) if closed.strong_count() == 1 => return,
                    // Windows reports "unreachable" for earlier sends here. Harmless.
                    Err(_) => {}
                }
            }
        })?;
    Ok(())
}

/// The first usable UDP address of a kind of server, such as "turn:".
fn find_server<'s>(servers: &'s [IceServer], scheme: &str) -> Option<(SocketAddr, &'s IceServer)> {
    servers.iter().find_map(|server| {
        let address = server.urls.iter().find_map(|url| {
            let (host, transport) = url
                .strip_prefix(scheme)?
                .split_once('?')
                .unwrap_or((url.strip_prefix(scheme)?, "transport=udp"));
            if transport != "transport=udp" {
                return None;
            }
            host.to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)
        })?;
        Some((address, server))
    })
}

/// Windows normally rounds short waits up to 16 ms, which would delay every
/// packet the pacer spreads out. Call once at startup.
#[cfg(windows)]
pub fn use_precise_timers() {
    use windows::Win32::Media::timeBeginPeriod;
    use windows::Win32::System::Threading::*;
    unsafe {
        timeBeginPeriod(1);
        // Windows 11 ignores that for apps in the background, like a host.
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        );
    }
}

/// Waits are precise already.
#[cfg(not(windows))]
pub fn use_precise_timers() {}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::server::Server;

    /// A start code, a unit type, and a body that can't be mistaken for a start code.
    fn unit(kind: u8, len: usize, fill: u8) -> Vec<u8> {
        let mut unit = vec![0, 0, 0, 1, kind];
        unit.extend(std::iter::repeat_n(fill | 1, len));
        unit
    }

    /// How the viewer leaves at the end of a test.
    #[derive(PartialEq)]
    enum Leave {
        Politely,
        /// Like a PC that loses power.
        Silently,
    }

    /// Connects two links in this process and checks everything they carry.
    fn connect_and_exchange(servers: Vec<IceServer>, relay_only: bool, leave: Leave) -> Quality {
        connect_through(servers, None, relay_only, leave)
    }

    fn connect_through(
        servers: Vec<IceServer>,
        room: Option<Room>,
        relay_only: bool,
        leave: Leave,
    ) -> Quality {
        use_precise_timers();
        let start = |role| {
            let (sender, events) = channel();
            let options = Options {
                role,
                servers: servers.clone(),
                room: room.clone(),
                relay_only,
            };
            let link = Link::start(options, move |event| {
                let _ = sender.send(event);
            });
            (link, events)
        };
        let (viewer, viewer_events) = start(Role::Viewer);
        let (host, host_events) = start(Role::Host);
        let started = Instant::now();
        let deadline = started + Duration::from_secs(20);

        let keyframe = [unit(0x67, 10, 3), unit(0x68, 5, 5), unit(0x65, 90_000, 7)].concat();
        let delta = unit(0x61, 3_000, 9);
        let (mut connected, mut video, mut quality) = (0, Vec::new(), None);
        let (mut control, mut pointer) = (Vec::new(), 0);
        let (mut asked, mut wanted) = (false, false);
        let mut pings: Vec<Duration> = Vec::new();
        let mut next_ping = Instant::now();
        while Instant::now() < deadline {
            while let Ok(event) = viewer_events.try_recv() {
                match event {
                    LinkEvent::Setup(setup) => host.setup(resend(setup)),
                    LinkEvent::Connected => connected += 1,
                    LinkEvent::Video { data, intact } => {
                        assert!(intact);
                        video.push(data);
                    }
                    LinkEvent::Control(data) => {
                        let sent = u64::from_le_bytes(data.try_into().unwrap());
                        pings.push(started.elapsed() - Duration::from_nanos(sent));
                    }
                    LinkEvent::Quality(q) if q.round_trip.is_some() => quality = Some(q),
                    LinkEvent::Closed(reason) => panic!("viewer closed: {reason}"),
                    _ => {}
                }
            }
            while let Ok(event) = host_events.try_recv() {
                match event {
                    LinkEvent::Setup(setup) => viewer.setup(resend(setup)),
                    LinkEvent::Connected => {
                        connected += 1;
                        let now = Instant::now();
                        host.send_video(keyframe.clone(), now);
                        host.send_video(delta.clone(), now + Duration::from_millis(16));
                        host.send_video(delta.clone(), now + Duration::from_millis(33));
                    }
                    LinkEvent::Control(data) => {
                        control.push(u64::from_le_bytes(data[..].try_into().unwrap()));
                        host.send_control(data);
                    }
                    LinkEvent::Pointer(_) => pointer += 1,
                    LinkEvent::KeyframeWanted => wanted = true,
                    LinkEvent::Closed(reason) => panic!("host closed: {reason}"),
                    _ => {}
                }
            }
            if connected == 2 && Instant::now() >= next_ping {
                next_ping = Instant::now() + Duration::from_millis(20);
                let now = started.elapsed().as_nanos() as u64;
                viewer.send_control(now.to_le_bytes().to_vec());
                viewer.send_pointer(vec![1]);
            }
            if !video.is_empty() && !asked {
                asked = true;
                viewer.request_keyframe();
            }
            let done = video.len() >= 2 && pings.len() >= 30 && pointer > 0 && wanted;
            if done && let Some(quality) = quality {
                assert_eq!(
                    &video[0][..],
                    &keyframe[..],
                    "the keyframe arrived unchanged"
                );
                assert_eq!(&video[1][..], &delta[..]);
                assert!(control.is_sorted(), "control messages stay in order");
                pings.sort();
                println!(
                    "{quality:?}, message there and back: median {:?}, slowest {:?}",
                    pings[pings.len() / 2],
                    pings.last().unwrap()
                );
                let limit = if leave == Leave::Politely {
                    viewer.close();
                    Duration::from_secs(1)
                } else {
                    viewer.send(Command::Vanish);
                    LOST_AFTER + Duration::from_secs(1)
                };
                let left = Instant::now();
                let reason = loop {
                    match host_events.recv_timeout(Duration::from_secs(30)) {
                        Ok(LinkEvent::Closed(reason)) => break reason,
                        Ok(_) => {}
                        Err(_) => panic!("the host never noticed that the viewer left"),
                    }
                };
                println!("host noticed after {:?}: {reason}", left.elapsed());
                assert!(left.elapsed() < limit, "too slow to notice");
                return quality;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        panic!(
            "timed out: {connected} connected, {} frames, {} pings, {pointer} pointer, keyframe wanted {wanted}, {quality:?}",
            video.len(),
            pings.len(),
        );
    }

    /// Sends files both ways, and returns whether they took the fast way.
    fn exchange_files(is_other_old: bool) -> bool {
        let start = |role| {
            let (sender, events) = channel();
            let options = Options {
                role,
                servers: Vec::new(),
                room: None,
                relay_only: false,
            };
            let link = Link::start(options, move |event| {
                let _ = sender.send(event);
            });
            (link, events)
        };
        let sides = [start(Role::Viewer), start(Role::Host)];
        let sent: Vec<Vec<u8>> = (0..100u8).map(|n| vec![n; 8000]).collect();
        let mut got = [Vec::new(), Vec::new()];
        let deadline = Instant::now() + Duration::from_secs(20);
        while got.iter().any(|got| got.len() < sent.len()) {
            assert!(Instant::now() < deadline, "the files didn't arrive");
            for at in 0..2 {
                let (link, events) = &sides[at];
                match events.recv_timeout(Duration::from_millis(1)) {
                    // An old version doesn't know this, on either side.
                    Ok(LinkEvent::Setup(Setup::FastFiles)) if is_other_old => {}
                    Ok(LinkEvent::Setup(setup)) => sides[1 - at].0.setup(resend(setup)),
                    Ok(LinkEvent::Connected) => {
                        sent.iter().for_each(|data| link.send_file(data.clone()));
                    }
                    Ok(LinkEvent::Control(data)) => got[at].push(data),
                    Ok(LinkEvent::Closed(reason)) => panic!("closed: {reason}"),
                    _ => {}
                }
            }
        }
        assert!(got.iter().all(|got| *got == sent), "unchanged and in order");
        let is_fast = sides.each_ref().map(|(link, _)| link.has_fast_files());
        assert_eq!(is_fast[0], is_fast[1]);
        sides.iter().for_each(|(link, _)| link.close());
        is_fast[0]
    }

    #[test]
    fn files_take_the_fast_way() {
        assert!(exchange_files(false));
    }

    #[test]
    fn files_still_reach_older_versions() {
        assert!(!exchange_files(true));
    }

    /// The real trip through JSON that setup messages make.
    fn resend(setup: Setup) -> Setup {
        serde_json::from_slice(&serde_json::to_vec(&setup).unwrap()).unwrap()
    }

    #[test]
    fn connects_directly() {
        assert!(!connect_and_exchange(Vec::new(), false, Leave::Politely).relayed);
    }

    #[test]
    fn notices_when_the_other_pc_vanishes() {
        connect_and_exchange(Vec::new(), false, Leave::Silently);
    }

    /// Needs the internet: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn connects_through_the_live_relay() {
        let (servers, room) = ask_for_a_relay(&Server::standard());
        assert_eq!(room, None, "that server has TURN");
        assert!(connect_and_exchange(servers, true, Leave::Politely).relayed);
    }

    /// Needs a server without a TURN key that's set up: run `npm run dev` in the
    /// server's folder, then
    /// `POPDESK_ROOM_SERVER=127.0.0.1:8787 cargo test -- --ignored room`.
    #[test]
    #[ignore]
    fn connects_through_a_room() {
        let Ok(server) = std::env::var("POPDESK_ROOM_SERVER") else {
            return;
        };
        let server = Server::parse(&server).unwrap();
        for leave in [Leave::Politely, Leave::Silently] {
            let (servers, room) = ask_for_a_relay(&server);
            assert!(room.is_some(), "the server offered no room");
            assert!(connect_through(servers, room, true, leave).relayed);
        }
        let (servers, room) = ask_for_a_relay(&server);
        let quality = connect_through(servers, room, false, Leave::Politely);
        assert!(!quality.relayed, "a direct connection is better");
    }

    pub fn ask_for_a_relay(server: &Server) -> (Vec<IceServer>, Option<Room>) {
        let folder =
            std::env::temp_dir().join(format!("popdesk-relay-{}", crate::pairing::new_code()));
        let (sender, events) = channel();
        let signal = crate::signal::Signal::start(
            &folder,
            server,
            crate::signal::Purpose::Visit,
            move |event| {
                let _ = sender.send(event);
            },
        );
        let answer = loop {
            match events.recv_timeout(Duration::from_secs(10)).unwrap() {
                crate::signal::Event::Online { .. } => signal.ask_ice_servers(),
                crate::signal::Event::IceServers {
                    servers,
                    relay,
                    room,
                } => {
                    assert!(relay, "the server offered no relay");
                    break (servers, room.map(|id| Room::new(server, id)));
                }
                other => panic!("unexpected {other:?}"),
            }
        };
        std::fs::remove_dir_all(folder).unwrap();
        answer
    }

    /// Without this, two PCs behind routers can never connect directly. Needs the
    /// internet and a router: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn offers_its_public_address() {
        let (sender, events) = channel();
        let options = Options {
            role: Role::Viewer,
            servers: vec![IceServer {
                urls: vec!["stun:stun.cloudflare.com:3478".into()],
                username: None,
                credential: None,
            }],
            room: None,
            relay_only: false,
        };
        let link = Link::start(options, move |event| {
            let _ = sender.send(event);
        });
        let started = Instant::now();
        let mut offered = Vec::new();
        while started.elapsed() < Duration::from_secs(3) {
            let Ok(event) = events.recv_timeout(Duration::from_secs(1)) else {
                continue;
            };
            if let LinkEvent::Setup(Setup::Candidate(text)) = event {
                let candidate = Candidate::from_sdp_string(&text).unwrap();
                let public = match candidate.addr().ip() {
                    IpAddr::V4(ip) => !ip.is_private(),
                    IpAddr::V6(_) => true,
                };
                offered.push((text.contains(" typ srflx"), public));
                println!("offered after {:?}, public: {public}", started.elapsed());
            }
        }
        link.close();
        assert!(offered.contains(&(true, true)), "{offered:?}");
    }

    #[test]
    fn picks_udp_servers_only() {
        let server = |urls: &[&str]| IceServer {
            urls: urls.iter().map(|u| u.to_string()).collect(),
            username: None,
            credential: None,
        };
        let servers = [
            server(&["stun:127.0.0.1:3478"]),
            server(&[
                "turn:127.0.0.2:80?transport=tcp",
                "turn:127.0.0.3:3478?transport=udp",
            ]),
        ];
        let address = |scheme| find_server(&servers, scheme).map(|(a, _)| a.to_string());
        assert_eq!(address("stun:").as_deref(), Some("127.0.0.1:3478"));
        assert_eq!(address("turn:").as_deref(), Some("127.0.0.3:3478"));
        assert_eq!(address("turns:"), None);
    }
}
