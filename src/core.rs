//! Decides what happens: who may connect, and when a session starts and ends.
//!
//! Everything arrives as a message on one thread, so nothing here needs a lock.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::clipboard::{self, Clipboard};
use crate::files::{FileEvent, FileMessage, Files, Rule, Transfer};
use crate::hex::{from_hex, to_hex};
use crate::host::Host;
use crate::identity::{is_valid_id, spaced};
use crate::net::{Link, LinkEvent, Options, Quality, Setup};
use crate::pairing::{Handshake, Role, SecureChannel, new_code};
use crate::password::{self, Password, Tries};
use crate::protocol::{ToHost, ToViewer, decode, encode};
use crate::room::Room;
use crate::server::Server;
use crate::settings::Settings;
use crate::signal::{self, Call, IceServer, Purpose, Signal};
use crate::startup;
use crate::username::{self, Home, Scrambled, Username};
use crate::viewer::{Viewer, ViewerEvent};

/// Raise this when older versions can no longer connect.
const VERSION: u32 = 2;
const ANSWER_WITHIN: Duration = Duration::from_secs(10);
const ACCEPT_WITHIN: Duration = Duration::from_secs(60);
const PING_EVERY: Duration = Duration::from_millis(500);
/// By then it's clear whether a call goes through the relay.
const FIRST_REPORT_AFTER: Duration = Duration::from_secs(3);
const REPORT_EVERY: Duration = Duration::from_secs(60);
const MAX_WRONG_CODES: u32 = 3;
const MAX_NAME: usize = 40;
const TEXT_PART: usize = 16 << 10;

/// Each `who` is a name to show: "123 456 789", "123 456 789 @ friend" for a PC on
/// another server, or the username that was called.
#[derive(Debug, Clone, PartialEq)]
pub enum Activity {
    Idle,
    Connecting {
        who: String,
    },
    WaitingForAccept {
        who: String,
    },
    /// Someone with the right code wants to control this PC.
    Asking {
        who: String,
        name: String,
        /// What it says its username is. Nobody has checked that.
        username: Option<String>,
        /// It was let in before.
        known: bool,
    },
    Hosting {
        name: String,
        control: bool,
        /// Something private is open, so the other PC can't see the screen.
        covered: bool,
    },
    Viewing {
        who: String,
        details: String,
    },
}

/// Everything the main window shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub my_id: Option<String>,
    pub server: Server,
    pub online: bool,
    /// The last try to reach the server failed. It keeps trying.
    pub unreachable: bool,
    /// The server wants a key, and doesn't know ours.
    pub locked: bool,
    /// The server waits for its owner to set it up.
    pub not_set_up: bool,
    pub username: Option<Username>,
    /// A new username is on its way to the directory.
    pub claiming: bool,
    pub blocked: usize,
    pub has_password: bool,
    pub starts_with_windows: bool,
    pub code: String,
    pub activity: Activity,
    /// Files on their way, in either direction.
    pub transfer: Option<Transfer>,
    pub notice: Option<String>,
}

/// What the PCs send each other through the server.
#[derive(Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "lowercase")]
enum Wire {
    Hello {
        version: u32,
        session: u32,
        pake: String,
        /// Made from the permanent password instead of the one-time code. Older
        /// versions don't look at this, and find that the code is wrong.
        #[serde(default)]
        password: bool,
    },
    Welcome {
        session: u32,
        pake: String,
    },
    /// An encrypted `Sealed`. The server may swap messages that are sent back to
    /// back, so each carries its place in line, counted from 0.
    Sealed {
        session: u32,
        place: usize,
        data: String,
    },
    Refuse {
        session: u32,
        reason: Reason,
    },
    Bye {
        session: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Reason {
    WrongCode,
    Declined,
    Busy,
    Version,
    /// Too many wrong passwords. Only sent to PCs that tried one.
    Wait,
}

/// What the server can't read.
#[derive(Serialize, Deserialize)]
enum Sealed {
    /// Always the viewer's first message. Being able to read it proves the code.
    Name(String),
    Setup(Setup),
    /// The viewer's username, if it has one. Older versions ignore this.
    Username(String),
}

enum Message {
    Connect {
        /// An ID, or a username with or without its key.
        target: String,
        /// Empty for this PC's own server. Usernames don't need it.
        server: String,
        /// Or the permanent password.
        code: String,
    },
    SetServer {
        name: String,
        key: String,
    },
    SetUsername(String),
    NewUsernameKey,
    /// Empty removes it.
    SetPassword(String),
    StartWithWindows(bool),
    SendFiles(Vec<PathBuf>),
    AnswerFiles(bool),
    StopFiles,
    Accept {
        control: bool,
    },
    AllowControl(bool),
    /// Decline, and never ask again.
    Block,
    UnblockAll,
    /// Decline, cancel or hang up, whichever fits.
    Disconnect,
    NewCode,
    Shutdown(Sender<()>),
    /// From this PC's own server. The number changes with the server.
    Signal(u32, signal::Event),
    /// From the server of the PC we call. The number is the session's.
    Visit(u32, signal::Event),
    /// From the server that lists usernames, when that's not our own.
    Directory(u32, signal::Event),
    // The number says which session it belongs to. Old sessions are ignored.
    Link(u64, LinkEvent),
    Viewer(u64, ViewerEvent),
    HostFailed(u64, String),
    Covered(u64, bool),
    Copied(u64, String),
    Moving(u64, Option<Transfer>),
    Moved(u64, String),
}

/// A handle to the logic thread.
#[derive(Clone)]
pub struct Core(Sender<Message>);

impl Core {
    /// `may_control` is false only in tests, which mustn't move the real mouse or
    /// change how this PC starts.
    pub fn start(
        folder: PathBuf,
        downloads: PathBuf,
        may_control: bool,
        on_status: impl Fn(Status) + Send + 'static,
    ) -> Self {
        let (sender, inbox) = channel();
        let messages = sender.clone();
        std::thread::Builder::new()
            .name("core".into())
            .spawn(move || {
                let settings = Settings::load(&folder);
                let server = settings.server();
                if may_control {
                    startup::refresh();
                }
                let state = State {
                    signal: go_online(&folder, &server, &settings, 0, &messages),
                    messages,
                    folder,
                    downloads,
                    settings,
                    server,
                    server_number: 0,
                    may_control,
                    starts_with_windows: startup::is_on(),
                    tries: Tries::default(),
                    my_id: None,
                    online: false,
                    unreachable: false,
                    locked: false,
                    not_set_up: false,
                    last_call: None,
                    directory: None,
                    directory_number: 0,
                    lookup: None,
                    claim: None,
                    wanted: None,
                    listed: false,
                    code: new_code(),
                    wrong_codes: 0,
                    generation: 0,
                    session: None,
                    notice: None,
                };
                state.run(&inbox, &on_status);
            })
            .expect("the system can start a thread");
        Self(sender)
    }

    /// `target` is an ID or a username. `server` is a name or an address, or empty
    /// for this PC's own server.
    pub fn connect(&self, target: String, server: String, code: String) {
        self.send(Message::Connect {
            target,
            server,
            code,
        });
    }

    /// Moves this PC to another server, where it gets another ID. Empty means the
    /// standard one. Most servers don't have a key.
    pub fn set_server(&self, name: String, key: String) {
        self.send(Message::SetServer { name, key });
    }

    /// Empty gives it up.
    pub fn set_username(&self, name: String) {
        self.send(Message::SetUsername(name));
    }

    /// Everyone who has the old key can no longer find this PC by its username.
    pub fn new_username_key(&self) {
        self.send(Message::NewUsernameKey);
    }

    /// Whoever knows it can use this PC without anyone saying yes. Empty removes it.
    pub fn set_password(&self, password: String) {
        self.send(Message::SetPassword(password));
    }

    pub fn start_with_windows(&self, on: bool) {
        self.send(Message::StartWithWindows(on));
    }

    pub fn send_files(&self, paths: Vec<PathBuf>) {
        self.send(Message::SendFiles(paths));
    }

    /// Says whether to save the files that the other PC offers.
    pub fn answer_files(&self, accepted: bool) {
        self.send(Message::AnswerFiles(accepted));
    }

    pub fn stop_files(&self) {
        self.send(Message::StopFiles);
    }

    /// Lets the other PC see the screen, and use it if `control` is true.
    pub fn accept(&self, control: bool) {
        self.send(Message::Accept { control });
    }

    pub fn allow_control(&self, control: bool) {
        self.send(Message::AllowControl(control));
    }

    pub fn block(&self) {
        self.send(Message::Block);
    }

    pub fn unblock_all(&self) {
        self.send(Message::UnblockAll);
    }

    pub fn disconnect(&self) {
        self.send(Message::Disconnect);
    }

    pub fn new_code(&self) {
        self.send(Message::NewCode);
    }

    /// Ends any session properly. Call before the app exits.
    pub fn shutdown(&self) {
        let (done, wait) = channel();
        self.send(Message::Shutdown(done));
        let _ = wait.recv_timeout(Duration::from_secs(1));
    }

    fn send(&self, message: Message) {
        let _ = self.0.send(message);
    }
}

/// Puts messages back in the order they were sent.
#[derive(Default)]
struct InOrder {
    next: usize,
    early: BTreeMap<usize, String>,
}

impl InOrder {
    /// How far ahead a message may be, so a broken PC can't fill the memory.
    const MAX_AHEAD: usize = 64;

    fn add(&mut self, place: usize, message: String) {
        if (self.next..self.next + Self::MAX_AHEAD).contains(&place) {
            self.early.entry(place).or_insert(message);
        }
    }

    fn next(&mut self) -> Option<String> {
        let message = self.early.remove(&self.next)?;
        self.next += 1;
        Some(message)
    }
}

/// A call to a PC on another server.
struct Visit {
    server: Server,
    /// The code, until we're online there.
    waiting: Option<String>,
}

/// Waiting to hear where a username lives.
struct Lookup {
    username: Username,
    scrambled: Scrambled,
    code: String,
    deadline: Instant,
}

/// Waiting to hear whether this PC can have a username.
struct Claim {
    username: Username,
    /// Scrambled, as it comes back in the answer.
    name: String,
    /// It already had this name, so the user isn't waiting for an answer.
    renewal: bool,
    deadline: Instant,
}

struct Session {
    role: Role,
    peer: String,
    /// Reaches the other PC: our own connection, or one to its server.
    signal: Signal,
    visit: Option<Visit>,
    /// The username that was called, or what the viewer says its username is.
    username: Option<String>,
    /// The key that belongs to it, to remember once the call has worked.
    username_key: Option<String>,
    known: bool,
    /// The viewer used the permanent password, so nobody is asked.
    by_password: bool,
    /// The viewer may use the mouse and keyboard, and share copied text.
    control: bool,
    /// Something private is open on the host.
    covered: bool,
    /// The viewer's name, once the code has been checked.
    name: Option<String>,
    /// Picked by the viewer. Tells apart two attempts between the same PCs.
    number: u32,
    handshake: Option<Handshake>,
    channel: Option<SecureChannel>,
    sealed_sent: usize,
    arrivals: InOrder,
    accepted: bool,
    servers: Option<(Vec<IceServer>, Option<Room>)>,
    /// Arrived before the user pressed Accept.
    early: Vec<Setup>,
    link: Option<Link>,
    host: Option<Host>,
    viewer: Option<Viewer>,
    clipboard: Option<Clipboard>,
    files: Option<Files>,
    transfer: Option<Transfer>,
    /// The parts of a copied text that have arrived so far.
    arriving: String,
    /// Since when the two PCs are connected. That's where a call starts.
    connected: Option<Instant>,
    next_report: Option<Instant>,
    quality: Option<Quality>,
    round_trip: Option<Duration>,
    next_ping: Option<Instant>,
    deadline: Option<Instant>,
}

impl Session {
    fn new(role: Role, peer: String, number: u32, signal: Signal, visit: Option<Visit>) -> Self {
        Self {
            role,
            peer,
            signal,
            visit,
            username: None,
            username_key: None,
            known: false,
            by_password: false,
            control: true,
            covered: false,
            name: None,
            number,
            handshake: None,
            channel: None,
            sealed_sent: 0,
            arrivals: InOrder::default(),
            accepted: false,
            servers: None,
            early: Vec::new(),
            link: None,
            host: None,
            viewer: None,
            clipboard: None,
            files: None,
            transfer: None,
            arriving: String::new(),
            connected: None,
            next_report: None,
            quality: None,
            round_trip: None,
            next_ping: None,
            deadline: Some(Instant::now() + ANSWER_WITHIN),
        }
    }

    /// The other PC hasn't shown that it knows the code yet.
    fn is_unproven(&self) -> bool {
        self.role == Role::Host && self.name.is_none()
    }

    fn who(&self) -> String {
        match (&self.username, &self.visit) {
            // Doesn't give away which server that is.
            (Some(username), _) if self.role == Role::Viewer => username.clone(),
            (_, Some(visit)) => address(&self.peer, &visit.server),
            _ => spaced(&self.peer),
        }
    }

    fn activity(&self) -> Activity {
        let who = self.who();
        match (self.role, &self.name) {
            (Role::Host, None) => Activity::Idle,
            (Role::Host, Some(name)) if self.accepted => Activity::Hosting {
                name: name.clone(),
                control: self.control,
                covered: self.covered,
            },
            (Role::Host, Some(name)) => Activity::Asking {
                who,
                name: name.clone(),
                username: self.username.clone(),
                known: self.known,
            },
            (Role::Viewer, _) if self.connected.is_some() => Activity::Viewing {
                who,
                details: self.details(),
            },
            (Role::Viewer, _) if self.channel.is_some() && !self.by_password => {
                Activity::WaitingForAccept { who }
            }
            (Role::Viewer, _) => Activity::Connecting { who },
        }
    }

    fn say_hello(&mut self, code: &str, my_id: &str) {
        self.by_password = !password::is_code(code);
        let stretched = self
            .by_password
            .then(|| password::stretch(code, &self.peer));
        let secret = stretched.as_deref().unwrap_or(code);
        let (handshake, pake) = Handshake::start(Role::Viewer, secret, my_id, &self.peer);
        self.handshake = Some(handshake);
        self.post(&Wire::Hello {
            version: VERSION,
            session: self.number,
            pake: to_hex(&pake),
            password: self.by_password,
        });
    }

    fn post(&self, wire: &Wire) {
        post(&self.signal, &self.peer, wire);
    }

    fn refuse(&self, reason: Reason) {
        refuse(&self.signal, &self.peer, self.number, reason);
    }

    /// What happens when the other PC offers files.
    fn file_rule(&self) -> Rule {
        match (self.role, self.by_password, self.control) {
            (Role::Viewer, ..) => Rule::Ask,
            (Role::Host, true, _) => Rule::Accept,
            (Role::Host, false, true) => Rule::Ask,
            (Role::Host, false, false) => Rule::Refuse,
        }
    }

    fn shares_text(&self) -> bool {
        self.control && !self.covered
    }

    /// Tells the viewer what it may do.
    fn tell_allowed(&self) {
        if let (Role::Host, Some(link)) = (self.role, &self.link) {
            link.send_control(encode(&ToViewer::Allowed {
                control: self.control,
                picture: !self.covered,
            }));
        }
    }

    fn receive_files(&self, message: FileMessage) {
        // What's still waiting to be sent isn't wanted any more.
        if let (FileMessage::Stop { .. }, Some(link)) = (&message, &self.link) {
            link.forget_files();
        }
        if let Some(files) = &self.files {
            files.receive(message);
        }
    }

    fn receive_text(&mut self, part: &str, last: bool) {
        if !self.shares_text() {
            self.arriving.clear();
            return;
        }
        if self.arriving.len() + part.len() <= clipboard::MAX_TEXT {
            self.arriving.push_str(part);
        }
        if last {
            let text = std::mem::take(&mut self.arriving);
            if let Some(clipboard) = &self.clipboard {
                clipboard.set(text);
            }
        }
    }

    /// Such as "24 ms, direct".
    fn details(&self) -> String {
        let route = match self.quality {
            Some(quality) if quality.relayed => "through the relay",
            Some(_) => "direct",
            None => return "connecting".into(),
        };
        let limit = match (self.covered, self.control) {
            (true, _) => ", hidden because something private is open there",
            (false, false) => ", view only",
            (false, true) => "",
        };
        match self.round_trip {
            Some(time) => format!("{} ms, {route}{limit}", time.as_millis().max(1)),
            None => format!("{route}{limit}"),
        }
    }
}

struct State {
    messages: Sender<Message>,
    folder: PathBuf,
    /// Where files from other PCs go.
    downloads: PathBuf,
    settings: Settings,
    server: Server,
    server_number: u32,
    signal: Signal,
    may_control: bool,
    starts_with_windows: bool,
    /// Wrong passwords that other PCs have tried.
    tries: Tries,
    my_id: Option<String>,
    online: bool,
    unreachable: bool,
    locked: bool,
    not_set_up: bool,
    /// Kept in case the server didn't hear how it ended.
    last_call: Option<Call>,
    /// Our visit to the server that lists usernames, while we need one.
    directory: Option<Signal>,
    directory_number: u32,
    lookup: Option<Lookup>,
    claim: Option<Claim>,
    /// A new username that can't be claimed before we're online.
    wanted: Option<Username>,
    /// The directory knows how to reach this PC.
    listed: bool,
    code: String,
    wrong_codes: u32,
    generation: u64,
    session: Option<Session>,
    notice: Option<String>,
}

impl State {
    fn run(mut self, inbox: &Receiver<Message>, on_status: &dyn Fn(Status)) {
        let mut shown = None;
        loop {
            let status = self.status();
            if shown.as_ref() != Some(&status) {
                on_status(status.clone());
                shown = Some(status);
            }
            let wait = self
                .session
                .as_ref()
                .into_iter()
                .flat_map(|s| {
                    [s.deadline, s.next_ping, s.next_report]
                        .into_iter()
                        .flatten()
                })
                .chain(self.lookup.as_ref().map(|l| l.deadline))
                .chain(self.claim.as_ref().map(|c| c.deadline))
                .min()
                .map_or(Duration::from_secs(3600), |at| {
                    at.saturating_duration_since(Instant::now())
                });
            match inbox.recv_timeout(wait) {
                Ok(Message::Shutdown(done)) => {
                    self.shut_down(inbox);
                    let _ = done.send(());
                    return;
                }
                Ok(message) => self.handle(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.handle_deadlines();
        }
    }

    fn status(&self) -> Status {
        Status {
            my_id: self.my_id.clone(),
            server: self.server.clone(),
            online: self.online,
            unreachable: self.unreachable,
            locked: self.locked,
            not_set_up: self.not_set_up,
            username: self.settings.username.clone(),
            claiming: self.wanted.is_some() || self.claim.as_ref().is_some_and(|c| !c.renewal),
            blocked: self.settings.blocked.len(),
            has_password: self
                .settings
                .password
                .as_ref()
                .is_some_and(|password| self.my_id.as_ref().is_none_or(|id| password.is_for(id))),
            starts_with_windows: self.starts_with_windows,
            transfer: self.session.as_ref().and_then(|s| s.transfer.clone()),
            code: self.code.clone(),
            activity: match (&self.session, &self.lookup) {
                (Some(session), None) => session.activity(),
                (_, Some(lookup)) => Activity::Connecting {
                    who: lookup.username.name.clone(),
                },
                (None, None) => Activity::Idle,
            },
            notice: self.notice.clone(),
        }
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Connect {
                target,
                server,
                code,
            } => self.connect(&target, &server, code),
            Message::SetServer { name, key } => self.set_server(&name, &key),
            Message::SetUsername(name) => self.set_username(&name),
            Message::NewUsernameKey => {
                self.notice = None;
                let name = self.settings.username.as_ref().map(|u| u.name.clone());
                self.wanted = name.and_then(|name| Username::new(&name));
                self.list_username();
            }
            Message::UnblockAll => {
                self.settings.blocked.clear();
                self.save_settings();
            }
            Message::Block => {
                if let Some(session) = &self.session
                    && matches!(session.activity(), Activity::Asking { .. })
                {
                    session.refuse(Reason::Declined);
                    let caller = self.caller(&session.peer);
                    self.settings.known.remove(&caller);
                    self.settings.blocked.insert(caller);
                    self.end(Some("Blocked. That PC can't ask again.".into()));
                    self.save_settings();
                }
            }
            Message::AllowControl(control) => {
                if let Some(session) = &mut self.session
                    && session.role == Role::Host
                {
                    session.control = control;
                    if let Some(host) = &session.host {
                        host.set_control(control && self.may_control);
                    }
                    if let Some(files) = &session.files {
                        files.set_rule(session.file_rule());
                    }
                    session.tell_allowed();
                }
            }
            Message::Accept { control } => self.accept(control),
            Message::SetPassword(password) => self.set_password(&password),
            Message::StartWithWindows(on) => {
                if self.may_control
                    && !self.is_busy()
                    && let Err(error) = startup::set(on)
                {
                    self.notice = Some(format!("{error:#}"));
                }
                self.starts_with_windows = startup::is_on();
            }
            Message::SendFiles(paths) => self.send_files(paths),
            Message::AnswerFiles(accepted) => {
                if let Some(files) = self.files() {
                    files.answer(accepted);
                }
            }
            Message::StopFiles => {
                if let Some(files) = self.files() {
                    files.stop();
                }
            }
            Message::Disconnect => {
                self.notice = None;
                if self.lookup.take().is_some() {
                    self.leave_directory();
                    return;
                }
                if let Some(session) = &self.session
                    && session.role == Role::Host
                    && !session.accepted
                {
                    session.refuse(Reason::Declined);
                }
                self.end(None);
            }
            Message::NewCode => self.change_code(),
            Message::Shutdown(_) => unreachable!("handled by `run`"),
            Message::Signal(number, event) if number == self.server_number => {
                self.handle_signal(event);
            }
            Message::Visit(number, event)
                if self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.visit.is_some() && s.number == number) =>
            {
                self.handle_visit(event);
            }
            Message::Directory(number, event)
                if self.directory.is_some() && number == self.directory_number =>
            {
                self.handle_directory(event);
            }
            Message::Link(generation, event) if generation == self.generation => {
                self.handle_link(event);
            }
            Message::Viewer(generation, event) if generation == self.generation => {
                self.handle_viewer(event);
            }
            Message::HostFailed(generation, reason) if generation == self.generation => {
                self.end(Some(format!("Couldn't share the screen: {reason}")));
            }
            Message::Covered(generation, covered) if generation == self.generation => {
                if let Some(session) = &mut self.session {
                    session.covered = covered;
                    session.tell_allowed();
                }
            }
            Message::Copied(generation, text) if generation == self.generation => {
                self.send_text(&text);
            }
            Message::Moving(generation, transfer) if generation == self.generation => {
                if let Some(session) = &mut self.session {
                    session.transfer = transfer;
                }
            }
            Message::Moved(generation, how) if generation == self.generation => {
                self.notice = Some(how);
            }
            Message::Moving(..)
            | Message::Moved(..)
            | Message::Signal(..)
            | Message::Visit(..)
            | Message::Directory(..)
            | Message::Covered(..)
            | Message::Link(..)
            | Message::Viewer(..)
            | Message::HostFailed(..)
            | Message::Copied(..) => {}
        }
    }

    fn connect(&mut self, target: &str, server: &str, code: String) {
        self.notice = None;
        if self.is_busy() {
            return;
        }
        self.lookup = None;
        if !is_valid_id(target) {
            self.look_up(target, code);
            return;
        }
        let found = match server.trim() {
            "" => Some(self.server.clone()),
            name => Server::parse(name),
        };
        match found {
            Some(server) => self.call(target.into(), server, code, None),
            None => self.notice = Some(not_a_server(server)),
        }
    }

    /// Asks the directory where a username lives, and calls it there.
    fn look_up(&mut self, target: &str, code: String) {
        let (name, key) = username::split(target);
        let Some(name) = username::clean_name(name) else {
            self.notice = Some("That isn't an ID or a username.".into());
            return;
        };
        let known = self.settings.contacts.get(&name);
        let Some(key) = key.or(known.map(String::as_str)) else {
            self.notice = Some(format!(
                "The first time, add {name}'s key, such as {name}-k7f2-9xqd."
            ));
            return;
        };
        let Some(username) = Username::from_parts(&name, key) else {
            self.notice = Some("That key isn't right. It has 8 letters and digits.".into());
            return;
        };
        if self
            .settings
            .username
            .as_ref()
            .is_some_and(|u| u.name == name)
        {
            self.notice = Some("That's this PC's own username.".into());
            return;
        }
        let scrambled = username.scramble();
        let Some(directory) = self.directory() else {
            return;
        };
        directory.find(&scrambled);
        self.lookup = Some(Lookup {
            username,
            scrambled,
            code,
            deadline: Instant::now() + ANSWER_WITHIN,
        });
    }

    fn call(&mut self, id: String, server: Server, code: String, username: Option<Username>) {
        let is_visit = server != self.server;
        if !is_visit && !self.online {
            self.notice = Some("This PC isn't online yet. Try again in a moment.".into());
            return;
        }
        if !is_visit && self.my_id.as_ref() == Some(&id) {
            self.notice = Some("That's this PC's own ID. Enter the other PC's ID.".into());
            return;
        }
        self.end(None);
        let mut number = [0; 4];
        getrandom::fill(&mut number).expect("the system provides random numbers");
        let number = u32::from_le_bytes(number);
        if is_visit {
            let events = self.messages.clone();
            let signal = Signal::start(&self.folder, &server, Purpose::Visit, move |event| {
                let _ = events.send(Message::Visit(number, event));
            });
            let visit = Visit {
                server,
                waiting: Some(code),
            };
            self.session = Some(Session::new(Role::Viewer, id, number, signal, Some(visit)));
        } else if let Some(my_id) = &self.my_id {
            let mut session = Session::new(Role::Viewer, id, number, self.signal.clone(), None);
            session.say_hello(&code, my_id);
            self.session = Some(session);
        }
        if let (Some(session), Some(username)) = (&mut self.session, username) {
            session.username_key = Some(username.key().to_owned());
            session.username = Some(username.name);
        }
        self.ask_ice_servers();
    }

    /// The person here, or the password, says yes.
    fn accept(&mut self, control: bool) {
        let Some(session) = &mut self.session else {
            return;
        };
        if session.role != Role::Host || session.name.is_none() || session.accepted {
            return;
        }
        session.accepted = true;
        session.control = control;
        session.deadline = Some(Instant::now() + ANSWER_WITHIN);
        if !session.by_password {
            let peer = session.peer.clone();
            let caller = self.caller(&peer);
            if self.settings.known.insert(caller) {
                self.save_settings();
            }
            // It was a one-time code, and that was the one time.
            self.change_code();
        }
        self.start_link_if_ready();
    }

    fn set_password(&mut self, password: &str) {
        self.notice = None;
        // Nobody who is connected right now gets to open a door for later.
        if self.is_busy() {
            return;
        }
        if password.is_empty() {
            self.settings.password = None;
        } else if let Some(problem) = password::problem(password) {
            self.notice = Some(problem.into());
            return;
        } else {
            let Some(id) = &self.my_id else {
                self.notice = Some("This PC isn't online yet. Try again in a moment.".into());
                return;
            };
            match Password::new(password, id) {
                Ok(password) => self.settings.password = Some(password),
                Err(error) => {
                    self.notice = Some(format!("{error:#}"));
                    return;
                }
            }
        }
        self.tries = Tries::default();
        self.save_settings();
    }

    fn files(&self) -> Option<&Files> {
        self.session.as_ref()?.files.as_ref()
    }

    fn send_files(&mut self, paths: Vec<PathBuf>) {
        self.notice = None;
        let Some(session) = &self.session else {
            return;
        };
        if session.role == Role::Viewer && !session.control {
            self.notice = Some("The other PC only lets you watch, so it takes no files.".into());
        } else if let Some(files) = &session.files {
            files.send(paths);
        }
    }

    /// Something is going on that a new call or another server would interrupt.
    fn is_busy(&self) -> bool {
        self.session.as_ref().is_some_and(|s| !s.is_unproven())
    }

    /// How a PC that calls us is remembered. Its server has checked the ID.
    fn caller(&self, id: &str) -> String {
        format!("{id}@{}", self.server.address())
    }

    fn save_settings(&mut self) {
        if let Err(error) = self.settings.save(&self.folder) {
            self.notice = Some(format!("{error:#}"));
        }
    }

    fn set_username(&mut self, name: &str) {
        self.notice = None;
        let old = self.settings.username.clone();
        if old.as_ref().map_or("", |u| &u.name) == name.trim().to_ascii_lowercase() {
            return;
        }
        if name.trim().is_empty() {
            self.wanted = None;
            self.claim = None;
            if let (Some(old), Some(directory)) = (old, self.directory()) {
                directory.release(&old.scramble());
                self.settings.username = None;
                self.save_settings();
            }
            return;
        }
        self.wanted = Username::new(name);
        if self.wanted.is_none() {
            self.notice = Some(
                "A username has 3 to 30 letters, digits, dots or underscores, and at least one letter."
                    .into(),
            );
        }
        self.list_username();
    }

    /// Claims the new username, or tells the directory where this PC is now.
    fn list_username(&mut self) {
        let Some(id) = self.my_id.clone().filter(|_| self.online) else {
            return;
        };
        let renewal = self.wanted.is_none();
        let wanted = self.wanted.take();
        let current = || self.settings.username.clone().filter(|_| !self.listed);
        let Some(username) = wanted.or_else(current) else {
            return;
        };
        let Some(directory) = self.directory() else {
            return;
        };
        let scrambled = username.scramble();
        let home = Home {
            id,
            server: self.server.address().to_owned(),
        };
        directory.claim(&scrambled, &scrambled.seal(&home));
        self.claim = Some(Claim {
            username,
            name: scrambled.name,
            renewal,
            deadline: Instant::now() + ANSWER_WITHIN,
        });
    }

    /// A connection to the server that lists usernames. A PC can only have one
    /// connection to each server, so this shares the one that's there.
    fn directory(&mut self) -> Option<Signal> {
        let server = directory_server();
        if self.server == server {
            if !self.online {
                self.notice = Some("This PC isn't online yet. Try again in a moment.".into());
            }
            return self.online.then(|| self.signal.clone());
        }
        if let Some(session) = &self.session
            && session.visit.as_ref().is_some_and(|v| v.server == server)
        {
            return Some(session.signal.clone());
        }
        if self.directory.is_none() {
            self.directory_number += 1;
            let (events, number) = (self.messages.clone(), self.directory_number);
            let signal = Signal::start(&self.folder, &server, Purpose::Visit, move |event| {
                let _ = events.send(Message::Directory(number, event));
            });
            self.directory = Some(signal);
        }
        self.directory.clone()
    }

    fn leave_directory(&mut self) {
        if self.lookup.is_none() && self.claim.is_none() {
            self.directory = None;
        }
    }

    /// Answers about usernames, from whichever connection they came through.
    fn handle_directory(&mut self, event: signal::Event) {
        match event {
            signal::Event::Found { name, data } => {
                let Some(lookup) = self.lookup.take_if(|l| l.scrambled.name == name) else {
                    return;
                };
                self.leave_directory();
                let home = lookup.scrambled.open(&data).and_then(|home| {
                    let server = Server::parse(&home.server)?;
                    is_valid_id(&home.id).then_some((home.id, server))
                });
                match home {
                    Some((id, server)) => {
                        self.call(id, server, lookup.code, Some(lookup.username));
                    }
                    None => self.notice = Some("That username can't be used right now.".into()),
                }
            }
            signal::Event::Unknown { name } => {
                if let Some(lookup) = self.lookup.take_if(|l| l.scrambled.name == name) {
                    let name = lookup.username.name;
                    // A remembered key that stopped working only gets in the way.
                    if self.settings.contacts.remove(&name).is_some() {
                        self.save_settings();
                    }
                    self.notice = Some(format!(
                        "Couldn't find {name} with that key. Ask for the newest one."
                    ));
                }
            }
            signal::Event::Claimed { name } => {
                if let Some(claim) = self.claim.take_if(|c| c.name == name) {
                    self.listed = true;
                    if self.settings.username.as_ref() != Some(&claim.username) {
                        self.settings.username = Some(claim.username);
                        self.save_settings();
                    }
                }
            }
            signal::Event::Taken { name } => {
                if let Some(claim) = self.claim.take_if(|c| c.name == name) {
                    let name = claim.username.name;
                    self.notice = Some(if claim.renewal {
                        self.settings.username = None;
                        self.save_settings();
                        format!("The username {name} belongs to another PC now.")
                    } else {
                        format!("The username {name} is taken. Try another one.")
                    });
                }
            }
            signal::Event::TooMany => self.give_up_on_directory("Too many tries. Try again later."),
            signal::Event::Offline { .. } | signal::Event::Locked | signal::Event::NotSetUp => {
                self.give_up_on_directory("Couldn't reach the list of usernames. Try again later.");
            }
            _ => {}
        }
        // Being online isn't an answer yet.
        self.leave_directory();
    }

    fn give_up_on_directory(&mut self, notice: &str) {
        let claimed = self.claim.take().is_some_and(|c| !c.renewal);
        if self.lookup.take().is_some() || claimed {
            self.notice = Some(notice.into());
        }
    }

    fn set_server(&mut self, name: &str, key: &str) {
        self.notice = None;
        if self.is_busy() {
            return;
        }
        let key = Some(key.trim().to_owned()).filter(|key| !key.is_empty());
        let server = match name.trim() {
            "" => Some(Server::standard()),
            name => Server::parse(name),
        };
        let Some(server) = server else {
            self.notice = Some(not_a_server(name));
            return;
        };
        if server == self.server && key == self.settings.server_key {
            return;
        }
        self.settings.set_server(&server);
        self.settings.server_key = key;
        self.save_settings();
        self.end(None);
        self.lookup = None;
        self.claim = None;
        self.directory = None;
        self.listed = false;
        self.locked = false;
        self.not_set_up = false;
        // This PC has another ID there.
        self.last_call = None;
        self.change_code();
        self.server_number += 1;
        self.signal = go_online(
            &self.folder,
            &server,
            &self.settings,
            self.server_number,
            &self.messages,
        );
        self.server = server;
        self.my_id = None;
        self.online = false;
        self.unreachable = false;
    }

    /// Each PC uses the relay of its own server, so nobody pays for the traffic of
    /// PCs on other servers. One relay is enough for a connection.
    fn ask_ice_servers(&self) {
        if self.online {
            self.signal.ask_ice_servers();
        } else if let Some(session) = &self.session {
            session.signal.ask_ice_servers();
        }
    }

    fn handle_signal(&mut self, event: signal::Event) {
        let is_visiting = self.session.as_ref().is_some_and(|s| s.visit.is_some());
        match event {
            signal::Event::Online { id } => {
                // A new ID has to be listed again.
                self.listed &= self.my_id.as_ref() == Some(&id);
                self.my_id = Some(id);
                self.online = true;
                self.unreachable = false;
                self.locked = false;
                self.not_set_up = false;
                self.list_username();
                // The server may have missed the last news. Hearing it twice is fine.
                if self.session.as_ref().is_some_and(|s| s.connected.is_some()) {
                    self.report_call(None);
                } else if let Some(call) = &self.last_call {
                    self.signal.report(call);
                }
            }
            // A running session doesn't need the server, so it carries on.
            signal::Event::Offline { .. } | signal::Event::Locked | signal::Event::NotSetUp => {
                self.online = false;
                self.unreachable = true;
                self.locked = event == signal::Event::Locked;
                self.not_set_up = event == signal::Event::NotSetUp;
            }
            signal::Event::PeerOffline { id } if !is_visiting => self.peer_is_offline(&id),
            signal::Event::PeerOffline { .. } => {}
            signal::Event::IceServers { servers, room, .. } => {
                let room = room.map(|id| Room::new(&self.server, id));
                self.use_ice_servers(servers, room);
            }
            signal::Event::Message { from, data } => match serde_json::from_value(data) {
                Ok(Wire::Hello {
                    version,
                    session,
                    pake,
                    password,
                }) => self.handle_hello(from, version, session, &pake, password),
                Ok(wire) if !is_visiting => self.handle_wire(&from, wire),
                _ => {}
            },
            answer => self.handle_directory(answer),
        }
    }

    /// Something from the server of the PC we call. It can't start a session.
    fn handle_visit(&mut self, event: signal::Event) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(visit) = &mut session.visit else {
            return;
        };
        match event {
            signal::Event::Online { id } => {
                if let Some(code) = visit.waiting.take() {
                    session.say_hello(&code, &id);
                }
            }
            signal::Event::Offline { .. } | signal::Event::Locked | signal::Event::NotSetUp
                if session.link.is_none() =>
            {
                let notice = match &session.username {
                    Some(name) => format!("Couldn't reach {name}'s server. Try again later."),
                    None => format!(
                        "Couldn't reach the server “{}”. Is the name right?",
                        visit.server.name()
                    ),
                };
                self.end(Some(notice));
            }
            signal::Event::Offline { .. } | signal::Event::Locked | signal::Event::NotSetUp => {}
            signal::Event::PeerOffline { id } => self.peer_is_offline(&id),
            signal::Event::IceServers { servers, room, .. } => {
                let room = room.map(|id| Room::new(&visit.server, id));
                if !self.online {
                    self.use_ice_servers(servers, room);
                }
            }
            signal::Event::Message { from, data } => {
                if let Ok(wire) = serde_json::from_value(data) {
                    self.handle_wire(&from, wire);
                }
            }
            answer => self.handle_directory(answer),
        }
    }

    fn peer_is_offline(&mut self, id: &str) {
        if let Some(session) = &self.session
            && session.peer == id
            && session.link.is_none()
        {
            let notice = (session.role == Role::Viewer)
                .then(|| format!("{} isn't online. Is popdesk open there?", session.who()));
            self.end(notice);
        }
    }

    fn use_ice_servers(&mut self, servers: Vec<IceServer>, room: Option<Room>) {
        if let Some(session) = &mut self.session {
            session.servers = Some((servers, room));
            self.start_link_if_ready();
        }
    }

    fn handle_wire(&mut self, from: &str, wire: Wire) {
        let number = match &wire {
            Wire::Hello { session, .. }
            | Wire::Welcome { session, .. }
            | Wire::Sealed { session, .. }
            | Wire::Refuse { session, .. }
            | Wire::Bye { session } => *session,
        };
        let Some(session) = &mut self.session else {
            return;
        };
        if session.peer != from || session.number != number {
            return;
        }
        match wire {
            Wire::Welcome { pake, .. } => {
                let channel = session
                    .handshake
                    .take()
                    .zip(from_hex(&pake))
                    .and_then(|(handshake, pake)| handshake.finish(&pake).ok());
                if channel.is_none() {
                    return;
                }
                session.channel = channel;
                session.deadline = Some(Instant::now() + ACCEPT_WITHIN + ANSWER_WITHIN);
                self.post_sealed(&Sealed::Name(crate::computer_name()));
                if let Some(username) = &self.settings.username {
                    let name = username.name.clone();
                    self.post_sealed(&Sealed::Username(name));
                }
                self.start_link_if_ready();
            }
            Wire::Sealed { place, data, .. } => {
                session.arrivals.add(place, data);
                // Handling one can end the session, and the rest with it.
                while let Some(data) = self.session.as_mut().and_then(|s| s.arrivals.next()) {
                    self.handle_sealed(&data);
                }
            }
            Wire::Refuse { reason, .. }
                if session.role == Role::Viewer && session.connected.is_none() =>
            {
                let notice = match reason {
                    Reason::WrongCode if session.by_password => {
                        "That password isn't right, or the other PC doesn't have one."
                    }
                    Reason::Wait => {
                        "Too many wrong passwords. Try again later, or use the one-time code."
                    }
                    Reason::WrongCode => "That code isn't right. Check it on the other PC.",
                    Reason::Declined => "The other PC declined.",
                    Reason::Busy => "The other PC is already in a session.",
                    Reason::Version => "The two PCs have different versions. Update both.",
                };
                self.end(Some(notice.into()));
            }
            Wire::Bye { .. } if session.connected.is_none() => {
                let notice = (!session.is_unproven()).then(|| "The other PC cancelled.".into());
                self.end(notice);
            }
            _ => {}
        }
    }

    fn handle_hello(
        &mut self,
        from: String,
        version: u32,
        number: u32,
        pake: &str,
        by_password: bool,
    ) {
        let caller = self.caller(&from);
        if self.settings.blocked.contains(&caller) {
            refuse(&self.signal, &from, number, Reason::Declined);
            return;
        }
        if version != VERSION {
            refuse(&self.signal, &from, number, Reason::Version);
            return;
        }
        // Someone who hasn't shown the code yet mustn't keep others out. And a PC
        // that starts over has clearly lost its previous session.
        let replaceable = self
            .session
            .as_ref()
            .is_none_or(|s| s.is_unproven() || (s.role == Role::Host && s.peer == from));
        if !replaceable {
            refuse(&self.signal, &from, number, Reason::Busy);
            return;
        }
        let (Some(my_id), Some(pake)) = (&self.my_id, from_hex(pake)) else {
            return;
        };
        let secret = if !by_password {
            self.code.clone()
        } else if !self.tries.may_try(Instant::now()) {
            refuse(&self.signal, &from, number, Reason::Wait);
            return;
        } else {
            let password = self.settings.password.as_ref();
            let Some(stretched) = password.and_then(|p| p.stretched(my_id)) else {
                refuse(&self.signal, &from, number, Reason::WrongCode);
                return;
            };
            stretched
        };
        let (handshake, ours) = Handshake::start(Role::Host, &secret, &from, my_id);
        let Ok(channel) = handshake.finish(&pake) else {
            return;
        };
        self.end(None);
        let mut session = Session::new(Role::Host, from, number, self.signal.clone(), None);
        session.known = self.settings.known.contains(&caller);
        session.by_password = by_password;
        session.channel = Some(channel);
        session.post(&Wire::Welcome {
            session: number,
            pake: to_hex(&ours),
        });
        self.session = Some(session);
    }

    fn handle_sealed(&mut self, data: &str) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(channel) = &mut session.channel else {
            return;
        };
        let opened = from_hex(data).and_then(|data| channel.open(&data).ok());
        let Some(opened) = opened else {
            if session.is_unproven() {
                let by_password = session.by_password;
                session.refuse(Reason::WrongCode);
                self.session = None;
                if by_password {
                    if self.tries.wrong(Instant::now()) {
                        self.notice =
                            Some("Someone tried wrong passwords, so they have to wait now.".into());
                    }
                    return;
                }
                self.wrong_codes += 1;
                if self.wrong_codes >= MAX_WRONG_CODES {
                    self.change_code();
                    self.notice =
                        Some("Someone entered wrong codes, so this PC has a new one.".into());
                }
            } else {
                self.end(Some(
                    "The connection was tampered with, so it's closed.".into(),
                ));
            }
            return;
        };
        match (serde_json::from_slice(&opened), session.role) {
            (Ok(Sealed::Name(name)), Role::Host) if session.name.is_none() => {
                session.name = Some(clean_name(&name));
                session.deadline = Some(Instant::now() + ACCEPT_WITHIN);
                self.notice = None;
                if session.by_password {
                    self.tries.right();
                    self.accept(true);
                } else {
                    self.wrong_codes = 0;
                }
                self.ask_ice_servers();
            }
            (Ok(Sealed::Username(name)), Role::Host) if !session.is_unproven() => {
                session.username = username::clean_name(&name);
            }
            (Ok(Sealed::Setup(setup)), _) if !session.is_unproven() => {
                if matches!(setup, Setup::Answer(_)) {
                    // Accepted. From here the link has its own time limit.
                    session.deadline = None;
                }
                match &session.link {
                    Some(link) => link.setup(setup),
                    None => session.early.push(setup),
                }
            }
            _ => {}
        }
    }

    fn start_link_if_ready(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let agreed = match session.role {
            Role::Viewer => session.channel.is_some(),
            Role::Host => session.accepted,
        };
        if !agreed || session.link.is_some() {
            return;
        }
        let Some((servers, room)) = session.servers.take() else {
            return;
        };
        self.generation += 1;
        let (messages, generation) = (self.messages.clone(), self.generation);
        let options = Options {
            role: session.role,
            servers,
            room,
            relay_only: false,
        };
        let link = Link::start(options, move |event| {
            let _ = messages.send(Message::Link(generation, event));
        });
        for setup in session.early.drain(..) {
            link.setup(setup);
        }
        session.link = Some(link);
        if session.role == Role::Host {
            session.deadline = None;
        }
    }

    fn handle_link(&mut self, event: LinkEvent) {
        if let LinkEvent::Setup(setup) = event {
            self.post_sealed(&Sealed::Setup(setup));
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        match event {
            LinkEvent::Setup(_) => unreachable!("handled above"),
            LinkEvent::Connected => self.start_streaming(),
            LinkEvent::Video { data, intact } => {
                if let Some(viewer) = &session.viewer {
                    viewer.video(data, intact);
                }
            }
            LinkEvent::Control(data) => {
                if let Some(host) = &session.host {
                    match decode(&data) {
                        Some(ToHost::Clipboard { text, last }) => session.receive_text(&text, last),
                        Some(ToHost::Files(message)) => {
                            session.receive_files(message);
                        }
                        Some(message) => host.control(&message),
                        None => {}
                    }
                } else if let Some(viewer) = &session.viewer {
                    match decode::<ToViewer>(&data) {
                        Some(ToViewer::Pong { sent_us }) => {
                            let sent = Duration::from_micros(sent_us);
                            session.round_trip = Some(clock().saturating_sub(sent));
                            let (who, details) = (session.who(), session.details());
                            viewer.set_title(format!("{who} ({details}) - popdesk"));
                        }
                        Some(ToViewer::Clipboard { text, last }) => {
                            session.receive_text(&text, last);
                        }
                        Some(ToViewer::Files(message)) => {
                            session.receive_files(message);
                        }
                        Some(ToViewer::Allowed { control, picture }) => {
                            session.control = control;
                            session.covered = !picture;
                        }
                        Some(cursor) => viewer.cursor(cursor),
                        None => {}
                    }
                }
            }
            LinkEvent::Pointer(data) => {
                if let Some(host) = &session.host {
                    host.pointer(&data);
                }
            }
            LinkEvent::KeyframeWanted => {
                if let Some(host) = &session.host {
                    host.keyframe_wanted();
                }
            }
            LinkEvent::Bitrate(bits) => {
                if let Some(host) = &session.host {
                    host.set_bitrate(bits);
                }
                if let Some(files) = &session.files {
                    files.set_video_rate(bits);
                }
            }
            LinkEvent::Quality(quality) => session.quality = Some(quality),
            LinkEvent::Closed(reason) => {
                // The link is already gone, so there's nothing to close.
                session.link = None;
                self.end(Some(format!("Session ended: {reason}.")));
            }
        }
    }

    fn start_streaming(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(link) = &session.link else {
            return;
        };
        session.connected = Some(Instant::now());
        session.next_report = Some(Instant::now() + FIRST_REPORT_AFTER);
        session.deadline = None;
        let (messages, generation) = (self.messages.clone(), self.generation);
        if self.may_control {
            let copied = messages.clone();
            // Without a clipboard the rest of the session still works.
            session.clipboard = Clipboard::watch(move |text| {
                let _ = copied.send(Message::Copied(generation, text));
            })
            .ok();
        }
        let (role, sending, moves) = (session.role, link.clone(), messages.clone());
        let (rule, line) = (session.file_rule(), link.clone());
        let is_fast = move || line.has_fast_files() && !line.is_near();
        let pack = move |message| match role {
            Role::Viewer => encode(&ToHost::Files(message)),
            Role::Host => encode(&ToViewer::Files(message)),
        };
        let downloads = self.downloads.clone();
        session.files = Some(Files::start(downloads, rule, is_fast, move |event| {
            let _ = match event {
                FileEvent::Message(message) => {
                    if matches!(message, FileMessage::Stop { .. }) {
                        sending.forget_files();
                    }
                    sending.send_control(pack(message));
                    return;
                }
                FileEvent::FastMessage(message) => {
                    sending.send_file(pack(message));
                    return;
                }
                FileEvent::Progress(transfer) => moves.send(Message::Moving(generation, transfer)),
                FileEvent::Over(how) => moves.send(Message::Moved(generation, how)),
            };
        }));
        if session.role == Role::Host {
            let covers = messages.clone();
            let on_cover = move |covered| {
                let _ = covers.send(Message::Covered(generation, covered));
            };
            let on_error = move |reason| {
                let _ = messages.send(Message::HostFailed(generation, reason));
            };
            let control = self.may_control && session.control;
            let is_owner = session.by_password;
            let link = link.clone();
            session.host = Some(Host::start(link, control, is_owner, on_cover, on_error));
            return;
        }
        // The call worked, so next time the username is enough.
        if let (Some(name), Some(key)) = (&session.username, session.username_key.take())
            && self.settings.contacts.get(name) != Some(&key)
        {
            self.settings.contacts.insert(name.clone(), key);
            if let Err(error) = self.settings.save(&self.folder) {
                self.notice = Some(format!("{error:#}"));
            }
        }
        let title = format!("{} - popdesk", session.who());
        let opened = Viewer::open(&title, move |event| {
            let _ = messages.send(Message::Viewer(generation, event));
        });
        match opened {
            Ok(viewer) => {
                session.viewer = Some(viewer);
                session.next_ping = Some(Instant::now());
            }
            Err(error) => self.end(Some(format!("Couldn't open the window: {error:#}"))),
        }
    }

    /// Sends copied text in parts, so a long one doesn't hold up the connection.
    fn send_text(&self, text: &str) {
        let Some(session) = &self.session else {
            return;
        };
        let Some(link) = session.link.as_ref().filter(|_| session.shares_text()) else {
            return;
        };
        let mut rest = text;
        loop {
            let (part, after) = rest.split_at(rest.floor_char_boundary(TEXT_PART));
            let (text, last) = (part.to_owned(), after.is_empty());
            link.send_control(match session.role {
                Role::Viewer => encode(&ToHost::Clipboard { text, last }),
                Role::Host => encode(&ToViewer::Clipboard { text, last }),
            });
            if last {
                return;
            }
            rest = after;
        }
    }

    fn handle_viewer(&mut self, event: ViewerEvent) {
        if let ViewerEvent::Dropped(paths) = event {
            self.send_files(paths);
            return;
        }
        let Some(link) = self.session.as_ref().and_then(|s| s.link.as_ref()) else {
            return;
        };
        match event {
            ViewerEvent::Input(_) | ViewerEvent::Pointer(_) if !self.may_control => {}
            ViewerEvent::Input(input) => link.send_small(encode(&input)),
            ViewerEvent::Pointer(to) => link.send_pointer(encode(&to)),
            ViewerEvent::KeyframeNeeded => link.request_keyframe(),
            ViewerEvent::Dropped(_) => unreachable!("handled above"),
            ViewerEvent::Closed(reason) => {
                self.end(reason.map(|r| format!("Couldn't show the other screen: {r}")));
            }
        }
    }

    fn handle_deadlines(&mut self) {
        let now = Instant::now();
        let late = self.lookup.as_ref().is_some_and(|l| l.deadline <= now)
            || self.claim.as_ref().is_some_and(|c| c.deadline <= now);
        if late {
            self.give_up_on_directory("Couldn't reach the list of usernames. Try again later.");
            self.leave_directory();
        }
        let next_report = self.session.as_ref().and_then(|s| s.next_report);
        if next_report.is_some_and(|at| at <= now) {
            self.report_call(None);
        }
        let Some(session) = &mut self.session else {
            return;
        };
        if session.next_ping.is_some_and(|at| at <= now)
            && let Some(link) = &session.link
        {
            session.next_ping = Some(now + PING_EVERY);
            let sent_us = clock().as_micros() as u64;
            link.send_small(encode(&ToHost::Ping { sent_us }));
        }
        if session.deadline.is_none_or(|at| at > now) {
            return;
        }
        let notice = match session.role {
            Role::Host if session.is_unproven() => None,
            Role::Host if !session.accepted => {
                session.refuse(Reason::Declined);
                None
            }
            _ => Some("The other PC didn't answer.".into()),
        };
        self.end(notice);
    }

    /// Tells this PC's own server how long the call has been, never what's in it.
    fn report_call(&mut self, ended: Option<Instant>) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(connected) = session.connected else {
            return;
        };
        session.next_report = Some(Instant::now() + REPORT_EVERY);
        let call = Call {
            with: session.peer.clone(),
            number: session.number,
            called: session.role == Role::Viewer,
            length: connected.elapsed(),
            relayed: session.quality.is_some_and(|q| q.relayed),
            round_trip: session
                .round_trip
                .or(session.quality.and_then(|q| q.round_trip)),
            ended,
        };
        self.signal.report(&call);
        self.last_call = Some(call);
    }

    /// Ends the session, if there is one, and frees everything it used.
    fn end(&mut self, notice: Option<String>) {
        if notice.is_some() {
            self.notice = notice;
        }
        self.report_call(Some(Instant::now()));
        if let Some(session) = self.session.take() {
            // Anything that still arrives from this session is out of date.
            self.generation += 1;
            if session.connected.is_none() {
                let number = session.number;
                session.post(&Wire::Bye { session: number });
            }
            // Releases held keys before the connection goes.
            drop(session.host);
            if let Some(link) = &session.link {
                link.close();
            }
        }
    }

    fn shut_down(&mut self, inbox: &Receiver<Message>) {
        let linked = self.session.as_ref().is_some_and(|s| s.link.is_some());
        let generation = self.generation;
        self.end(None);
        if !linked {
            return;
        }
        // Give the last report and the goodbye time to leave this PC.
        std::thread::sleep(Duration::from_millis(60));
        let until = Instant::now() + Duration::from_millis(500);
        loop {
            match inbox.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Message::Link(from, LinkEvent::Closed(_))) if from == generation => return,
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }

    fn change_code(&mut self) {
        self.code = new_code();
        self.wrong_codes = 0;
    }

    fn post_sealed(&mut self, message: &Sealed) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(channel) = &mut session.channel else {
            return;
        };
        let bytes = serde_json::to_vec(message).expect("messages always encode");
        let wire = Wire::Sealed {
            session: session.number,
            place: session.sealed_sent,
            data: to_hex(&channel.seal(&bytes)),
        };
        session.sealed_sent += 1;
        session.post(&wire);
    }
}

/// The server that lists usernames. It can't read what it lists.
fn directory_server() -> Server {
    #[cfg(test)]
    if let Ok(name) = std::env::var("POPDESK_DIRECTORY") {
        return Server::parse(&name).expect("a valid server");
    }
    Server::standard()
}

fn go_online(
    folder: &Path,
    server: &Server,
    settings: &Settings,
    number: u32,
    messages: &Sender<Message>,
) -> Signal {
    let events = messages.clone();
    let key = settings.server_key.clone();
    Signal::start(folder, server, Purpose::Live { key }, move |event| {
        let _ = events.send(Message::Signal(number, event));
    })
}

/// Such as "123 456 789 @ friend", or only the ID on the standard server.
pub fn address(id: &str, server: &Server) -> String {
    if *server == Server::standard() {
        return spaced(id);
    }
    format!("{} @ {}", spaced(id), server.name())
}

fn not_a_server(name: &str) -> String {
    format!(
        "“{}” isn't a server. Enter the name of its Cloudflare account, or its address.",
        name.trim()
    )
}

fn post(signal: &Signal, to: &str, wire: &Wire) {
    let data = serde_json::to_value(wire).expect("messages always encode");
    signal.send(to, data);
}

fn refuse(signal: &Signal, to: &str, session: u32, reason: Reason) {
    post(signal, to, &Wire::Refuse { session, reason });
}

/// Time since this process first asked. Only ever compared with itself.
fn clock() -> Duration {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

/// The name comes from the other PC, so it can't be trusted to be sensible.
fn clean_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() || " -_.'".contains(*c))
        .take(MAX_NAME)
        .collect();
    match name.trim() {
        "" => "Unnamed PC".into(),
        name => name.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pc {
        core: Core,
        statuses: Receiver<Status>,
        folder: PathBuf,
    }

    impl Pc {
        fn start(name: &str) -> Self {
            Self::start_on(&Server::standard(), name)
        }

        fn start_on(server: &Server, name: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("popdesk-core-{name}-{}", std::process::id()));
            let mut settings = Settings::default();
            settings.set_server(server);
            settings.save(&folder).unwrap();
            let (sender, statuses) = channel();
            let downloads = folder.join("downloads");
            // Only for a PC that nobody is using, such as a container.
            let may_control = std::env::var_os("POPDESK_CONTROL").is_some();
            let core = Core::start(folder.clone(), downloads, may_control, move |status| {
                let _ = sender.send(status);
            });
            Self {
                core,
                statuses,
                folder,
            }
        }

        fn wait(&self, what: &str, until: impl Fn(&Status) -> bool) -> Status {
            let deadline = Instant::now() + Duration::from_secs(25);
            let mut last = None;
            loop {
                match self
                    .statuses
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    Ok(status) if until(&status) => return status,
                    Ok(status) => last = Some(status),
                    Err(_) => panic!("timed out waiting for {what}, last was {last:?}"),
                }
            }
        }
    }

    impl Drop for Pc {
        fn drop(&mut self) {
            self.core.shutdown();
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }

    fn notice(status: &Status, text: &str) -> bool {
        status.notice.as_deref().is_some_and(|n| n.contains(text))
    }

    /// Calls a copy of the app that's already running, to try its prompt by hand:
    /// `POPDESK_CALL="<id> <code>" cargo test -- --ignored --nocapture calls`.
    #[test]
    #[ignore]
    fn calls_a_running_app() {
        let Ok(target) = std::env::var("POPDESK_CALL") else {
            return;
        };
        let (id, code) = target.split_once(' ').expect("an ID and a code");
        crate::net::use_precise_timers();
        let friend = Pc::start("friend");
        friend.wait("being online", |s| s.online);
        friend.core.connect(id.into(), String::new(), code.into());
        let status = friend.wait("an answer", |s| {
            s.notice.is_some()
                || matches!(&s.activity, Activity::Viewing { details, .. } if details.contains("ms"))
        });
        println!("{:?} {:?}", status.activity, status.notice);
        // Also offers it a file, if there is one to offer.
        if let Ok(file) = std::env::var("POPDESK_SEND") {
            friend.core.send_files(vec![file.into()]);
            let status = friend.wait("the end of the file", |s| {
                s.transfer.is_none() && s.notice.is_some()
            });
            println!("{:?}", status.notice);
        }
        std::thread::sleep(stay(5));
    }

    /// `POPDESK_STAY` leaves more time to try things out by hand.
    fn stay(otherwise: u64) -> Duration {
        let seconds = std::env::var("POPDESK_STAY").ok();
        Duration::from_secs(seconds.and_then(|s| s.parse().ok()).unwrap_or(otherwise))
    }

    /// Lets in the first PC that calls, such as an older version of the app. Writes
    /// its ID and code to the file in `POPDESK_WAIT`.
    #[test]
    #[ignore]
    fn waits_for_a_call() {
        let Ok(file) = std::env::var("POPDESK_WAIT") else {
            return;
        };
        crate::net::use_precise_timers();
        let host = Pc::start("waiting");
        let ready = host.wait("being online", |s| s.online);
        std::fs::write(file, format!("{} {}", ready.my_id.unwrap(), ready.code)).unwrap();
        host.wait("the question", |s| {
            matches!(s.activity, Activity::Asking { .. })
        });
        host.core.accept(true);
        let status = host.wait("the session", |s| {
            matches!(s.activity, Activity::Hosting { .. })
        });
        println!("{:?}", status.activity);
        std::thread::sleep(stay(6));
        host.core.allow_control(false);
        std::thread::sleep(Duration::from_secs(2));
        let now = host.statuses.try_iter().last();
        println!("still there: {:?}", now.map(|s| s.activity));
    }

    /// The whole app except its main window. Needs the internet and a screen, and
    /// briefly shows a window: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn two_pcs_share_a_screen_through_the_live_server() {
        crate::net::use_precise_timers();
        let (host, viewer) = (Pc::start("host"), Pc::start("viewer"));
        let ready = host.wait("the host to be online", |s| s.online);
        viewer.wait("the viewer to be online", |s| s.online);
        let id = ready.my_id.clone().unwrap();

        // Three wrong codes, after which the host changes its code.
        let wrong = if ready.code == "000000" {
            "111111"
        } else {
            "000000"
        };
        for _ in 0..MAX_WRONG_CODES {
            viewer.core.connect(id.clone(), String::new(), wrong.into());
            viewer.wait("the wrong code", |s| notice(s, "code isn't right"));
        }
        let ready = host.wait("a new code", |s| s.code != ready.code);
        assert_eq!(ready.activity, Activity::Idle, "nobody was asked to accept");

        viewer
            .core
            .connect(id.clone(), String::new(), ready.code.clone());
        host.wait("the question", |s| {
            matches!(s.activity, Activity::Asking { .. })
        });
        host.core.disconnect();
        viewer.wait("the refusal", |s| notice(s, "declined"));

        viewer.core.connect(id, String::new(), ready.code.clone());
        host.wait("the question", |s| {
            matches!(s.activity, Activity::Asking { .. })
        });
        viewer.wait("the wait", |s| {
            matches!(s.activity, Activity::WaitingForAccept { .. })
        });
        // Longer than the link's own limit: people take time to press Accept.
        std::thread::sleep(Duration::from_secs(22));
        host.core.accept(true);
        let accepted = Instant::now();
        let status = viewer.wait(
            "the session",
            |s| matches!(&s.activity, Activity::Viewing { details, .. } if details.contains("ms")),
        );
        println!("{:?} after {:?}", status.activity, accepted.elapsed());
        host.wait("hosting", |s| {
            matches!(s.activity, Activity::Hosting { .. }) && s.code != ready.code
        });
        std::thread::sleep(Duration::from_secs(3));
        let difference = crate::viewer::tests::difference_from_the_real_screen();
        println!("the picture differs from the real screen by {difference:.1} of 255");
        assert!(difference < 12.0, "the window doesn't show the screen");

        viewer.core.disconnect();
        let left = Instant::now();
        host.wait("the end", |s| s.activity == Activity::Idle);
        println!("host noticed the end after {:?}", left.elapsed());
        assert!(left.elapsed() < Duration::from_secs(1));
    }

    fn is_viewing(status: &Status) -> bool {
        matches!(&status.activity, Activity::Viewing { details, .. } if details.contains("ms"))
    }

    /// Nobody says yes on the host here: the password is enough. Needs the internet
    /// and a screen, and briefly shows a window: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn a_password_opens_the_door_and_files_go_both_ways() {
        crate::net::use_precise_timers();
        let (host, viewer) = (Pc::start("host-pw"), Pc::start("viewer-pw"));
        let ready = host.wait("the host to be online", |s| s.online);
        viewer.wait("the viewer to be online", |s| s.online);
        let id = ready.my_id.unwrap();
        let call = |secret: &str| {
            let (id, secret) = (id.clone(), secret.to_owned());
            viewer.core.connect(id, String::new(), secret);
        };
        call("correct-horse");
        viewer.wait("no password", |s| notice(s, "doesn't have one"));
        host.core.set_password("12345678901".into());
        host.wait("the weak password", |s| notice(s, "too easy"));
        host.core.set_password("correct-horse".into());
        host.wait("the password", |s| s.has_password);
        call("wrong-horse-1");
        viewer.wait("the wrong password", |s| notice(s, "password isn't right"));

        let started = Instant::now();
        call("correct-horse");
        let status = viewer.wait("the session", is_viewing);
        println!("{:?} after {:?}", status.activity, started.elapsed());
        let status = host.wait("hosting", |s| {
            matches!(s.activity, Activity::Hosting { control: true, .. })
        });
        assert_eq!(status.code, ready.code, "the code wasn't used");
        host.core.set_password(String::new());

        let content: Vec<u8> = (0..20_000_000u32).map(|n| (n % 251) as u8).collect();
        let file = |pc: &Pc, name: &str| pc.folder.join(name);
        std::fs::write(file(&viewer, "to-host.bin"), &content).unwrap();
        std::fs::write(file(&host, "to-viewer.txt"), "hello").unwrap();
        let started = Instant::now();
        viewer.core.send_files(vec![file(&viewer, "to-host.bin")]);
        viewer.wait("progress", |s| {
            s.transfer.as_ref().is_some_and(|t| t.sending && t.done > 0)
        });
        host.wait("the file", |s| notice(s, "Saved to-host.bin"));
        let speed = 20. * 8. / started.elapsed().as_secs_f64();
        println!("20 MB took {:?}, {speed:.0} Mbit/s", started.elapsed());
        viewer.wait("the confirmation", |s| notice(s, "Sent to-host.bin"));
        let saved = std::fs::read(host.folder.join("downloads/to-host.bin")).unwrap();
        assert!(saved == content);

        // The person at the viewer still decides what's saved there.
        host.core.send_files(vec![file(&host, "to-viewer.txt")]);
        viewer.wait(
            "the question",
            |s| matches!(&s.transfer, Some(t) if t.stage == crate::files::Stage::Asking),
        );
        assert!(!viewer.folder.join("downloads").exists());
        viewer.core.answer_files(true);
        viewer.wait("the file", |s| notice(s, "Saved to-viewer.txt"));

        // Without control, nothing gets in.
        viewer.core.disconnect();
        let status = host.wait("the end", |s| s.activity == Activity::Idle);
        assert!(status.has_password, "can't be changed during a session");
        call(&ready.code);
        host.wait("the question", |s| {
            matches!(s.activity, Activity::Asking { .. })
        });
        host.core.accept(false);
        viewer.wait("watching", |s| {
            matches!(&s.activity, Activity::Viewing { details, .. } if details.contains("view only"))
        });
        viewer.core.send_files(vec![file(&viewer, "to-host.bin")]);
        viewer.wait("the refusal", |s| notice(s, "takes no files"));
        viewer.core.disconnect();
        host.wait("the end", |s| s.activity == Activity::Idle);

        for _ in 0..5 {
            call("wrong-horse-2");
            viewer.wait("the wrong password", |s| notice(s, "password isn't right"));
        }
        call("correct-horse");
        viewer.wait("the wait", |s| notice(s, "Too many wrong passwords"));
    }

    /// Needs a second server, such as one started with `npm run dev`:
    /// `POPDESK_OTHER_SERVER=127.0.0.1:8787 cargo test -- --ignored different_servers`.
    #[test]
    #[ignore]
    fn pcs_on_different_servers_connect_both_ways() {
        let Ok(other) = std::env::var("POPDESK_OTHER_SERVER") else {
            return;
        };
        crate::net::use_precise_timers();
        let (mine, other) = (Server::standard(), Server::parse(&other).unwrap());
        for (host_on, viewer_on, name) in [(&mine, &other, "there"), (&other, &mine, "here")] {
            let host = Pc::start_on(host_on, &format!("host-{name}"));
            let viewer = Pc::start_on(viewer_on, &format!("viewer-{name}"));
            let ready = host.wait("the host to be online", |s| s.online);
            viewer.wait("the viewer to be online", |s| s.online);
            let id = ready.my_id.clone().unwrap();
            let call = |code: &str| {
                let server = host_on.name().to_owned();
                viewer.core.connect(id.clone(), server, code.into());
            };

            let wrong = if ready.code == "000000" { "1" } else { "0" }.repeat(6);
            call(&wrong);
            viewer.wait("the wrong code", |s| notice(s, "code isn't right"));
            // Without the server, it looks in the wrong place.
            let code = ready.code.clone();
            viewer.core.connect(id.clone(), String::new(), code);
            viewer.wait("nobody there", |s| notice(s, "isn't online"));

            call(&ready.code);
            // The caller doesn't tell where it lives.
            let status = host.wait("the question", |s| {
                matches!(s.activity, Activity::Asking { known: false, .. })
            });
            let shown = format!("{:?}", status.activity);
            assert!(!shown.contains(viewer_on.name()), "{shown}");
            host.core.accept(true);
            let started = Instant::now();
            let status = viewer.wait("the session", |s| {
                matches!(&s.activity, Activity::Viewing { details, .. } if details.contains("ms"))
            });
            println!("{:?} after {:?}", status.activity, started.elapsed());
            viewer.core.disconnect();
            host.wait("the end", |s| s.activity == Activity::Idle);
        }
    }

    /// Needs a server that's set up, in `POPDESK_OTHER_SERVER`. Its owner's page then
    /// has to show the time that's printed here.
    #[test]
    #[ignore]
    fn a_call_is_reported_with_its_real_length() {
        let Ok(server) = std::env::var("POPDESK_OTHER_SERVER") else {
            return;
        };
        crate::net::use_precise_timers();
        let server = Server::parse(&server).unwrap();
        let host = Pc::start_on(&server, "host-timed");
        let viewer = Pc::start_on(&server, "viewer-timed");
        let ready = host.wait("the host to be online", |s| s.online);
        viewer.wait("the viewer to be online", |s| s.online);
        let id = ready.my_id.unwrap();
        viewer.core.connect(id.clone(), String::new(), ready.code);
        host.wait("the question", |s| {
            matches!(s.activity, Activity::Asking { .. })
        });
        host.core.accept(true);
        viewer.wait("the session", |s| {
            matches!(s.activity, Activity::Viewing { .. })
        });
        let started = Instant::now();
        std::thread::sleep(Duration::from_millis(7400));
        viewer.core.disconnect();
        println!("call to {id} took {:?}", started.elapsed());
        host.wait("the end", |s| s.activity == Activity::Idle);
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Only the server of the PC you call has to work.
    #[test]
    #[ignore]
    fn calls_out_while_its_own_server_is_down() {
        crate::net::use_precise_timers();
        let nowhere = Server::parse("127.0.0.1:1").unwrap();
        let (host, viewer) = (Pc::start("host-up"), Pc::start_on(&nowhere, "viewer-down"));
        let ready = host.wait("the host to be online", |s| s.online);
        viewer.wait("the failure", |s| s.unreachable);

        let id = ready.my_id.unwrap();
        let missing = "no-such-account-popdesk-test";
        viewer
            .core
            .connect(id.clone(), missing.into(), "000000".into());
        viewer.wait("no server", |s| notice(s, missing));
        viewer
            .core
            .connect(id.clone(), "not a name".into(), "000000".into());
        viewer.wait("no name", |s| notice(s, "isn't a server"));

        let server = Server::standard().name().to_owned();
        viewer.core.connect(id, server.clone(), ready.code);
        host.wait("the question", |s| {
            matches!(s.activity, Activity::Asking { .. })
        });
        host.core.accept(true);
        viewer.wait(
            "the session",
            |s| matches!(&s.activity, Activity::Viewing { details, .. } if details.contains("ms")),
        );
        viewer.core.disconnect();

        // Moving to a server that works brings it online, under a new ID.
        viewer.core.set_server(server, String::new());
        let status = viewer.wait("the move", |s| s.online);
        assert_eq!(status.server, Server::standard());
    }

    /// Needs a server that lists usernames, such as one started with `npm run dev`:
    /// `POPDESK_DIRECTORY=127.0.0.1:8787 cargo test -- --ignored username_leads`.
    #[test]
    #[ignore]
    fn a_username_leads_to_its_pc() {
        let Ok(directory) = std::env::var("POPDESK_DIRECTORY") else {
            return;
        };
        crate::net::use_precise_timers();
        let (live, directory) = (Server::standard(), Server::parse(&directory).unwrap());
        for (host_on, viewer_on, name) in [(&live, &directory, "a"), (&directory, &live, "b")] {
            let host = Pc::start_on(host_on, &format!("named-{name}"));
            let viewer = Pc::start_on(viewer_on, &format!("caller-{name}"));
            let name = format!("tester_{name}{}", std::process::id());
            host.core.set_username("no spaces".into());
            host.wait("the refusal", |s| notice(s, "3 to 30"));
            // Asked for before it's online, so it has to wait.
            host.core.set_username(name.to_uppercase());
            let ready = host.wait("the username", |s| s.username.is_some());
            let username = ready.username.clone().unwrap();
            assert_eq!((&username.name, ready.claiming), (&name, false));
            viewer.wait("the viewer to be online", |s| s.online);
            let call = |target: &str, code: &str| {
                viewer
                    .core
                    .connect(target.into(), String::new(), code.into());
            };

            viewer.core.set_username(name.clone());
            viewer.wait("someone else's name", |s| notice(s, "is taken"));
            call(&name, &ready.code);
            viewer.wait("the missing key", |s| notice(s, "add"));
            call(&format!("{name}-0000-0000"), &ready.code);
            viewer.wait("the wrong key", |s| notice(s, "Couldn't find"));
            call(&username.to_string(), &ready.code);
            host.wait("the first question", |s| {
                matches!(s.activity, Activity::Asking { known: false, .. })
            });
            host.core.accept(false);
            let status = viewer.wait("the session", |s| {
                matches!(&s.activity, Activity::Viewing { details, .. } if details.contains("view only"))
            });
            let shown = format!("{:?}", status.activity);
            assert!(shown.contains(&name), "{shown}");
            assert!(!shown.contains(host_on.name()), "{shown}");
            assert!(
                !shown.contains(&spaced(ready.my_id.as_ref().unwrap())),
                "{shown}"
            );
            host.core.allow_control(true);
            viewer.wait("control", |s| {
                matches!(&s.activity, Activity::Viewing { details, .. } if !details.contains("view only"))
            });
            viewer.core.disconnect();
            let ready = host.wait("the end", |s| s.activity == Activity::Idle);

            // The second time, the name is enough, and the host knows the caller.
            call(&name, &ready.code);
            host.wait("the second question", |s| {
                matches!(s.activity, Activity::Asking { known: true, .. })
            });
            host.core.block();
            viewer.wait("the refusal", |s| notice(s, "declined"));
            let ready = host.wait("the block", |s| s.blocked == 1);
            call(&name, &ready.code);
            viewer.wait("the next try", |s| {
                matches!(s.activity, Activity::Connecting { .. })
            });
            viewer.wait("the refusal", |s| notice(s, "declined"));

            // A new key shuts everyone out who has the old one.
            host.core.new_username_key();
            host.wait("the new key", |s| {
                s.username
                    .as_ref()
                    .is_some_and(|u| u.name == name && *u != username)
            });
            call(&name, &ready.code);
            viewer.wait("the old key", |s| notice(s, "Couldn't find"));
            host.core.set_username(String::new());
            host.wait("no username", |s| s.username.is_none());
            // Now it's free again.
            std::thread::sleep(Duration::from_secs(1));
            viewer.core.set_username(name.clone());
            viewer.wait("the free name", |s| s.username.is_some());
            viewer.core.set_username(String::new());
            viewer.wait("no username", |s| s.username.is_none());
        }
    }

    /// Needs a locked server: `npm run dev -- --port 8789 --var SERVER_KEY:open-sesame`,
    /// then `POPDESK_LOCKED_SERVER=127.0.0.1:8789 cargo test -- --ignored locked`.
    #[test]
    #[ignore]
    fn a_locked_server_needs_its_key() {
        let Ok(locked) = std::env::var("POPDESK_LOCKED_SERVER") else {
            return;
        };
        crate::net::use_precise_timers();
        let host = Pc::start_on(&Server::parse(&locked).unwrap(), "locked-out");
        let visitor = Pc::start("visitor");
        visitor.wait("the visitor to be online", |s| s.online);
        host.wait("the closed door", |s| s.locked && !s.online);
        host.core.set_server(locked.clone(), "wrong".into());
        host.wait("another try", |s| !s.locked);
        host.wait("the closed door again", |s| s.locked && !s.online);
        host.core.set_server(locked.clone(), "open-sesame".into());
        let ready = host.wait("the open door", |s| s.online && !s.locked);

        // Anyone may still call the PCs that live there.
        let id = ready.my_id.unwrap();
        visitor.core.connect(id, locked, ready.code);
        host.wait("the question", |s| {
            matches!(s.activity, Activity::Asking { .. })
        });
        host.core.accept(true);
        let status = visitor.wait(
            "the session",
            |s| matches!(&s.activity, Activity::Viewing { details, .. } if details.contains("ms")),
        );
        println!("{:?}", status.activity);
    }

    #[cfg(windows)]
    fn bank_window() -> std::process::Command {
        let window = "Add-Type -AssemblyName System.Windows.Forms; \
             $f = New-Object Windows.Forms.Form; $f.Text = 'Test Netbank'; \
             $f.StartPosition = 'Manual'; $f.Location = '40,40'; [void]$f.ShowDialog()";
        let mut command = std::process::Command::new("powershell");
        command.args(["-NoProfile", "-Command", window]);
        command
    }

    #[cfg(target_os = "linux")]
    fn bank_window() -> std::process::Command {
        let mut command = std::process::Command::new("xterm");
        // Small and in the corner, or it would lie on top of the picture that the test checks.
        command.args(["-T", "Test Netbank", "-geometry", "12x1+0+0"]);
        command.args(["-e", "sleep", "60"]);
        command
    }

    #[cfg(target_os = "macos")]
    fn bank_window() -> std::process::Command {
        // Behind the others, or it would lie on top of the picture that the test checks.
        let window = "ObjC.import('Cocoa'); \
             const app = $.NSApplication.sharedApplication; app.setActivationPolicy(1); \
             const f = $.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer( \
                 $.NSMakeRect(40, 200, 300, 200), 1, 2, false); \
             f.setTitle($('Test Netbank')); f.orderBack(null); app.run";
        let mut command = std::process::Command::new("osascript");
        command.args(["-l", "JavaScript", "-e", window]);
        command
    }

    /// Opens a window that looks like a bank's, for a few seconds.
    #[test]
    #[ignore]
    fn a_bank_window_hides_the_screen() {
        crate::net::use_precise_timers();
        let (host, viewer) = (Pc::start("host-bank"), Pc::start("viewer-bank"));
        let ready = host.wait("the host to be online", |s| s.online);
        viewer.wait("the viewer to be online", |s| s.online);
        let id = ready.my_id.unwrap();
        viewer.core.connect(id, String::new(), ready.code);
        host.wait("the question", |s| {
            matches!(s.activity, Activity::Asking { .. })
        });
        host.core.accept(true);
        let sees = |status: &Status, hidden: bool| {
            matches!(&status.activity, Activity::Viewing { details, .. }
                if details.contains("ms") && details.contains("hidden") == hidden)
        };
        viewer.wait("the screen (is a bank open on this PC?)", |s| {
            sees(s, false)
        });
        std::thread::sleep(Duration::from_secs(2));
        let cover = [28, 23, 20];
        let open = crate::viewer::tests::difference_from_colour(cover);

        let mut bank = bank_window().spawn().unwrap();
        let hidden = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            viewer.wait("the cover", |s| sees(s, true));
            host.wait("the warning", |s| {
                matches!(s.activity, Activity::Hosting { covered: true, .. })
            });
            std::thread::sleep(Duration::from_secs(1));
            crate::viewer::tests::difference_from_colour(cover)
        }));
        bank.kill().unwrap();
        bank.wait().unwrap();
        let hidden = hidden.unwrap();
        println!("difference from the cover: {open:.1} before, {hidden:.1} with a bank open");
        assert!(hidden < 3., "the viewer shows only the cover");
        assert!(open > 5., "and showed something else before");
        viewer.wait("the screen again", |s| sees(s, false));
    }

    #[test]
    fn swapped_messages_are_put_back_in_order() {
        let mut arrivals = InOrder::default();
        let mut got = Vec::new();
        for place in [2, 0, 3, 3, 0, 1, 5, 9999] {
            arrivals.add(place, place.to_string());
            got.extend(std::iter::from_fn(|| arrivals.next()));
        }
        assert_eq!(got, ["0", "1", "2", "3"], "4 is still missing");
        arrivals.add(4, "4".into());
        assert_eq!(arrivals.next().as_deref(), Some("4"));
        assert_eq!(arrivals.next().as_deref(), Some("5"));
        assert_eq!(arrivals.next(), None);
    }

    #[test]
    fn names_from_other_pcs_are_cleaned() {
        assert_eq!(clean_name("Hämim's-PC_2"), "Hämim's-PC_2");
        assert_eq!(clean_name("a\n\u{202e}<b>"), "ab");
        assert_eq!(clean_name(" \u{0} "), "Unnamed PC");
        assert_eq!(clean_name(&"x".repeat(500)).len(), MAX_NAME);
    }

    #[test]
    fn hex_survives_garbage() {
        assert_eq!(from_hex(&to_hex(&[0, 171, 255])), Some(vec![0, 171, 255]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex("é"), None);
    }
}
