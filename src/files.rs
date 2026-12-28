//! Sends files to the other PC, one batch at a time in each direction.
//!
//! Reading and writing happens on its own thread, because a slow disk mustn't
//! hold up the mouse. The receiver confirms what it has written, and the sender
//! never runs far ahead of that, so nothing piles up on the way.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::folders;

const PART: usize = 8 << 10;
const MAX_FILES: usize = 500;
const MAX_NAME: usize = 120;
const REPORT_EVERY: Duration = Duration::from_millis(200);
/// A version that knows about files says at once that it has seen the question.
const SEEN_WITHIN: Duration = Duration::from_secs(6);

/// Travels in both directions. `batch` tells apart two batches after each other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileMessage {
    Offer {
        batch: u32,
        files: Vec<Offered>,
    },
    Seen {
        batch: u32,
    },
    Answer {
        batch: u32,
        accepted: bool,
    },
    /// The files' contents, one after the other.
    Data {
        batch: u32,
        bytes: Vec<u8>,
    },
    /// Everything up to here is safely on the disk.
    Written {
        batch: u32,
        total: u64,
    },
    /// From either side.
    Stop {
        batch: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offered {
    pub name: String,
    pub size: u64,
}

/// What the main window shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Transfer {
    pub sending: bool,
    /// Such as "holiday.jpg" or "3 files".
    pub what: String,
    pub done: u64,
    pub total: u64,
    pub stage: Stage,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stage {
    /// The other PC offers files, and the user hasn't answered yet.
    Asking,
    /// The other PC hasn't answered yet.
    Waiting,
    Moving,
}

pub enum FileEvent {
    /// Pass this to the other PC.
    Message(FileMessage),
    /// For the other PC too, the way that's made for long distances.
    FastMessage(FileMessage),
    Progress(Option<Transfer>),
    /// It's over. Says how it went.
    Over(String),
}

enum Command {
    Send(Vec<PathBuf>),
    Answer(bool),
    Stop,
    Message(FileMessage),
    /// Whether offers are taken without asking.
    Rule(Rule),
    Video(u64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rule {
    Ask,
    Accept,
    Refuse,
}

/// Dropping it stops everything and removes unfinished files.
pub struct Files(Sender<Command>);

impl Files {
    pub fn start(
        downloads: PathBuf,
        rule: Rule,
        is_fast: impl Fn() -> bool + Send + 'static,
        on_event: impl Fn(FileEvent) + Send + 'static,
    ) -> Self {
        let (sender, inbox) = channel();
        std::thread::Builder::new()
            .name("files".into())
            .spawn(move || {
                let worker = Worker {
                    downloads,
                    rule,
                    is_fast: &is_fast,
                    on_event: &on_event,
                    video: None,
                    batches: 0,
                    outgoing: None,
                    incoming: None,
                    reported: None,
                };
                worker.run(&inbox);
            })
            .expect("the system can start a thread");
        Self(sender)
    }

    pub fn send(&self, paths: Vec<PathBuf>) {
        self.post(Command::Send(paths));
    }

    pub fn answer(&self, accepted: bool) {
        self.post(Command::Answer(accepted));
    }

    pub fn stop(&self) {
        self.post(Command::Stop);
    }

    pub fn receive(&self, message: FileMessage) {
        self.post(Command::Message(message));
    }

    /// How many bits a second the picture gets on the same line. Files give way to
    /// it when that's little.
    pub fn set_video_rate(&self, bits: u64) {
        self.post(Command::Video(bits));
    }

    pub fn set_rule(&self, rule: Rule) {
        self.post(Command::Rule(rule));
    }

    fn post(&self, command: Command) {
        let _ = self.0.send(command);
    }
}

/// Decides how much may be on its way. A transfer that fills the line would make
/// the mouse and the picture late, so it backs off as soon as confirmations take
/// longer than they have to.
struct Flow {
    room: u64,
    /// Doubles its speed until the line is full for the first time.
    starting: bool,
    quickest: Option<Duration>,
    /// The total after each part that isn't confirmed yet, and when it left.
    parts: VecDeque<(u64, Instant)>,
    /// What was on its way at the last cut. It can't feel the change yet.
    cut_at: u64,
    /// Since when it has been as slow as it gets.
    slowest_since: Option<Instant>,
    /// Bits per second for the picture, if it goes the same way.
    video: Option<u64>,
    /// The link finds the right speed by itself.
    is_fast: bool,
}

impl Flow {
    const LEAST: u64 = 2 * PART as u64;
    /// Enough for a fast line to the other side of the world.
    const MOST: u64 = 4 << 20;
    /// This much waiting on the way is fine.
    const MAY_WAIT: Duration = Duration::from_millis(30);
    /// Then the route has probably changed, so measure it again.
    const FORGET_AFTER: Duration = Duration::from_secs(5);

    fn new(is_fast: bool, video: Option<u64>) -> Self {
        Self {
            is_fast,
            room: Self::LEAST,
            starting: true,
            quickest: None,
            parts: VecDeque::new(),
            cut_at: 0,
            slowest_since: None,
            video,
        }
    }

    /// How much may be on its way right now.
    fn may_have(&self) -> u64 {
        if self.is_fast {
            return Self::MOST;
        }
        let (Some(video), Some(trip)) = (self.video, self.quickest) else {
            return self.room;
        };
        // As fast as the picture at 4 Mbit/s, half of it at 2, twice as fast at 8.
        let bits = video as f64 * (video as f64 / 4e6);
        let share = (bits / 8. * trip.as_secs_f64()) as u64;
        self.room.min(share.max(Self::LEAST))
    }

    fn sent(&mut self, total: u64, now: Instant) {
        self.parts.push_back((total, now));
    }

    fn written(&mut self, total: u64, now: Instant) {
        let mut newest = None;
        while let Some((_, at)) = self.parts.pop_front_if(|(end, _)| *end <= total) {
            newest = Some(now - at);
        }
        let Some(took) = newest else {
            return;
        };
        let quickest = self.quickest.map_or(took, |quickest| quickest.min(took));
        self.quickest = Some(quickest);
        let goal = quickest + Self::MAY_WAIT;
        if took <= goal {
            let part = PART as u64;
            // Afterwards about one part more for every trip there and back.
            self.room += if self.starting {
                part
            } else {
                part * part / self.room
            };
        } else if total > self.cut_at {
            self.cut_at = self.parts.back().map_or(total, |(end, _)| *end);
            self.starting = false;
            // As much as would have arrived in time.
            let share = (quickest + Self::MAY_WAIT / 2).as_secs_f64() / took.as_secs_f64();
            self.room = (self.room as f64 * share) as u64;
        }
        self.room = self.room.clamp(Self::LEAST, Self::MOST);
        if self.room > Self::LEAST {
            self.slowest_since = None;
        } else if now - *self.slowest_since.get_or_insert(now) > Self::FORGET_AFTER {
            self.slowest_since = None;
            self.quickest = None;
        }
    }
}

struct Outgoing {
    batch: u32,
    what: String,
    files: VecDeque<(PathBuf, u64)>,
    current: Option<(File, u64)>,
    total: u64,
    sent: u64,
    written: u64,
    flow: Flow,
    accepted: bool,
    /// Gone once the other PC has seen the offer.
    give_up_at: Option<Instant>,
}

struct Incoming {
    batch: u32,
    what: String,
    files: VecDeque<Offered>,
    current: Option<Unfinished>,
    saved: Vec<PathBuf>,
    total: u64,
    written: u64,
    accepted: bool,
}

struct Worker<'a> {
    downloads: PathBuf,
    rule: Rule,
    /// Whether to send the next files the way that's made for long distances.
    is_fast: &'a dyn Fn() -> bool,
    on_event: &'a dyn Fn(FileEvent),
    video: Option<u64>,
    batches: u32,
    outgoing: Option<Outgoing>,
    incoming: Option<Incoming>,
    reported: Option<(Instant, Transfer)>,
}

impl Worker<'_> {
    fn run(mut self, inbox: &Receiver<Command>) {
        loop {
            let wait = match &self.outgoing {
                Some(outgoing) if outgoing.can_send() => Duration::ZERO,
                Some(Outgoing {
                    give_up_at: Some(at),
                    ..
                }) => at.saturating_duration_since(Instant::now()),
                _ => Duration::from_secs(3600),
            };
            match inbox.recv_timeout(wait) {
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => self.go_on(),
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.report();
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Send(paths) => self.offer(paths),
            Command::Answer(accepted) => self.answer(accepted),
            Command::Stop => {
                let batches = [
                    self.outgoing.take().map(|o| o.batch),
                    self.incoming.take().map(|i| i.batch),
                ];
                for batch in batches.into_iter().flatten() {
                    self.tell(FileMessage::Stop { batch });
                }
                self.over("Stopped.".into());
            }
            Command::Rule(rule) => {
                self.rule = rule;
                if rule == Rule::Refuse
                    && let Some(Incoming { batch, .. }) = self.incoming.take()
                {
                    self.tell(FileMessage::Stop { batch });
                    self.over("Stopped the files.".into());
                }
            }
            Command::Video(bits) => {
                self.video = Some(bits);
                if let Some(outgoing) = &mut self.outgoing {
                    outgoing.flow.video = self.video;
                }
            }
            Command::Message(message) => self.receive(message),
        }
    }

    fn offer(&mut self, paths: Vec<PathBuf>) {
        if self.outgoing.is_some() || self.incoming.is_some() {
            return self.over("Wait until the other files have arrived.".into());
        }
        let files: Result<VecDeque<(PathBuf, u64)>> = paths
            .into_iter()
            .map(|path| {
                let about = std::fs::metadata(&path)
                    .with_context(|| format!("Couldn't open {}", shown(&path)))?;
                ensure!(
                    about.is_file(),
                    "{} is a folder. Put it in a zip file first.",
                    shown(&path)
                );
                Ok((path, about.len()))
            })
            .collect();
        let files = match files {
            Ok(files) if files.is_empty() => return,
            Ok(files) if files.len() > MAX_FILES => {
                return self.over(format!("That's too many files. {MAX_FILES} fit at once."));
            }
            Ok(files) => files,
            Err(error) => return self.over(format!("{error}")),
        };
        self.batches += 1;
        let batch = self.batches;
        let offered: Vec<Offered> = files
            .iter()
            .map(|(path, size)| Offered {
                name: shown(path),
                size: *size,
            })
            .collect();
        self.outgoing = Some(Outgoing {
            batch,
            what: describe(&offered),
            total: files.iter().map(|(_, size)| size).sum(),
            files,
            current: None,
            sent: 0,
            written: 0,
            flow: Flow::new((self.is_fast)(), self.video),
            accepted: false,
            give_up_at: Some(Instant::now() + SEEN_WITHIN),
        });
        self.tell(FileMessage::Offer {
            batch,
            files: offered,
        });
    }

    fn answer(&mut self, accepted: bool) {
        let Some(incoming) = self.incoming.as_mut().filter(|i| !i.accepted) else {
            return;
        };
        let batch = incoming.batch;
        incoming.accepted = accepted;
        if !accepted {
            self.incoming = None;
        }
        self.tell(FileMessage::Answer { batch, accepted });
        // There may be nothing but empty files.
        self.write(&[]);
    }

    fn receive(&mut self, message: FileMessage) {
        match message {
            FileMessage::Offer { batch, files } => {
                self.tell(FileMessage::Seen { batch });
                let busy = self.outgoing.is_some() || self.incoming.is_some();
                let total = files
                    .iter()
                    .try_fold(0u64, |sum, f| sum.checked_add(f.size));
                let valid = !files.is_empty() && files.len() <= MAX_FILES;
                let (Some(total), true, false) = (total, valid, busy) else {
                    let accepted = false;
                    return self.tell(FileMessage::Answer { batch, accepted });
                };
                let files: Vec<Offered> = files
                    .into_iter()
                    .map(|file| Offered {
                        name: safe_name(&file.name),
                        ..file
                    })
                    .collect();
                self.incoming = Some(Incoming {
                    batch,
                    what: describe(&files),
                    files: files.into(),
                    current: None,
                    saved: Vec::new(),
                    total,
                    written: 0,
                    accepted: false,
                });
                match self.rule {
                    Rule::Ask => {}
                    Rule::Accept => self.answer(true),
                    Rule::Refuse => self.answer(false),
                }
            }
            FileMessage::Data { batch, bytes } => {
                if self
                    .incoming
                    .as_ref()
                    .is_some_and(|i| i.batch == batch && i.accepted)
                {
                    self.write(&bytes);
                }
            }
            FileMessage::Seen { batch } => {
                if let Some(outgoing) = self.sending(batch) {
                    outgoing.give_up_at = None;
                }
            }
            FileMessage::Answer { batch, accepted } => {
                if let Some(outgoing) = self.sending(batch) {
                    outgoing.accepted = accepted;
                    outgoing.give_up_at = None;
                    if !accepted {
                        self.outgoing = None;
                        self.over("The other PC didn't take the files.".into());
                    }
                }
            }
            FileMessage::Written { batch, total } => {
                if let Some(outgoing) = self.sending(batch) {
                    outgoing.written = total.min(outgoing.sent);
                    outgoing.flow.written(outgoing.written, Instant::now());
                    if outgoing.accepted && outgoing.written == outgoing.total {
                        let what = std::mem::take(&mut outgoing.what);
                        self.outgoing = None;
                        self.over(format!("Sent {what}."));
                    }
                }
            }
            FileMessage::Stop { batch } => {
                let incoming = self.incoming.take_if(|i| i.batch == batch).is_some();
                // Both PCs count their own batches, so only one of them is meant.
                let outgoing = !incoming && self.outgoing.take_if(|o| o.batch == batch).is_some();
                if incoming || outgoing {
                    self.over("The other PC stopped the files.".into());
                }
            }
        }
    }

    fn sending(&mut self, batch: u32) -> Option<&mut Outgoing> {
        self.outgoing.as_mut().filter(|o| o.batch == batch)
    }

    /// Sends the next part, or gives up on an answer.
    fn go_on(&mut self) {
        let Some(outgoing) = &mut self.outgoing else {
            return;
        };
        let batch = outgoing.batch;
        if outgoing.can_send() {
            match outgoing.next_part() {
                Ok(bytes) => {
                    let is_fast = outgoing.flow.is_fast;
                    let message = FileMessage::Data { batch, bytes };
                    (self.on_event)(if is_fast {
                        FileEvent::FastMessage(message)
                    } else {
                        FileEvent::Message(message)
                    });
                }
                Err(error) => {
                    self.outgoing = None;
                    self.tell(FileMessage::Stop { batch });
                    self.over(format!("Couldn't send the files: {error:#}."));
                }
            }
        } else if outgoing.give_up_at.is_some_and(|at| at <= Instant::now()) {
            self.outgoing = None;
            self.over("The other PC needs a newer popdesk to get files.".into());
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        let Some(incoming) = self.incoming.as_mut().filter(|i| i.accepted) else {
            return;
        };
        let batch = incoming.batch;
        if let Err(error) = incoming.write(bytes, &self.downloads) {
            self.incoming = None;
            self.tell(FileMessage::Stop { batch });
            return self.over(format!("Couldn't save the files: {error:#}."));
        }
        let (total, done) = (incoming.written, incoming.written == incoming.total);
        self.tell(FileMessage::Written { batch, total });
        if done && let Some(incoming) = self.incoming.take() {
            self.over(format!("Saved {} in Downloads.", incoming.what));
        }
    }

    fn tell(&self, message: FileMessage) {
        (self.on_event)(FileEvent::Message(message));
    }

    fn over(&self, how: String) {
        (self.on_event)(FileEvent::Over(how));
    }

    /// Tells the window what's going on, but not for every part.
    fn report(&mut self) {
        let now = Instant::now();
        let transfer = match (&self.outgoing, &self.incoming) {
            (Some(o), _) => Some(Transfer {
                sending: true,
                what: o.what.clone(),
                done: o.written,
                total: o.total,
                stage: if o.accepted {
                    Stage::Moving
                } else {
                    Stage::Waiting
                },
            }),
            (None, Some(i)) => Some(Transfer {
                sending: false,
                what: i.what.clone(),
                done: i.written,
                total: i.total,
                stage: if i.accepted {
                    Stage::Moving
                } else {
                    Stage::Asking
                },
            }),
            (None, None) => None,
        };
        let is_news = match (&self.reported, &transfer) {
            (None, None) => false,
            (Some((at, old)), Some(new)) => {
                old.stage != new.stage || (old != new && now - *at >= REPORT_EVERY)
            }
            _ => true,
        };
        if is_news {
            self.reported = transfer.clone().map(|transfer| (now, transfer));
            (self.on_event)(FileEvent::Progress(transfer));
        }
    }
}

impl Outgoing {
    fn can_send(&self) -> bool {
        self.accepted && self.sent < self.total && self.sent - self.written < self.flow.may_have()
    }

    fn next_part(&mut self) -> Result<Vec<u8>> {
        loop {
            if let Some((file, left)) = &mut self.current
                && *left > 0
            {
                let mut bytes = vec![0; PART.min(usize::try_from(*left).unwrap_or(PART))];
                file.read_exact(&mut bytes)
                    .context("a file changed while it was being sent")?;
                *left -= bytes.len() as u64;
                self.sent += bytes.len() as u64;
                self.flow.sent(self.sent, Instant::now());
                return Ok(bytes);
            }
            let (path, size) = self.files.pop_front().context("the files ended early")?;
            let file = File::open(&path).with_context(|| format!("can't open {}", shown(&path)))?;
            self.current = Some((file, size));
        }
    }
}

impl Incoming {
    fn write(&mut self, mut bytes: &[u8], downloads: &Path) -> Result<()> {
        loop {
            let unfinished = match &mut self.current {
                Some(unfinished) => unfinished,
                None => match self.files.pop_front() {
                    Some(file) => self.current.insert(Unfinished::create(downloads, file)?),
                    None if bytes.is_empty() => return Ok(()),
                    None => bail!("more arrived than was announced"),
                },
            };
            let fits = usize::try_from(unfinished.left).unwrap_or(usize::MAX);
            let (now, later) = bytes.split_at(fits.min(bytes.len()));
            unfinished.write(now)?;
            self.written += now.len() as u64;
            bytes = later;
            if unfinished.left > 0 {
                return Ok(());
            }
            if let Some(unfinished) = self.current.take() {
                self.saved.push(unfinished.finish(downloads)?);
            }
        }
    }
}

/// A file that's still arriving. Dropping it deletes what's there.
struct Unfinished {
    file: Option<File>,
    path: PathBuf,
    name: String,
    left: u64,
}

impl Unfinished {
    fn create(downloads: &Path, Offered { name, size }: Offered) -> Result<Self> {
        std::fs::create_dir_all(downloads).context("there's no Downloads folder")?;
        let path = free_path(downloads, &format!("{name}.part"));
        let file = File::create_new(&path).context("can't write to the Downloads folder")?;
        Ok(Self {
            file: Some(file),
            path,
            name,
            left: size,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let file = self.file.as_mut().context("the file is already closed")?;
        file.write_all(bytes).context("the disk may be full")?;
        self.left -= bytes.len() as u64;
        Ok(())
    }

    fn finish(mut self, downloads: &Path) -> Result<PathBuf> {
        self.file = None;
        folders::mark_as_download(&self.path);
        let path = free_path(downloads, &self.name);
        std::fs::rename(&self.path, &path).context("can't rename the finished file")?;
        Ok(path)
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        // Does nothing after `finish`, which has moved the file away.
        self.file = None;
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Adds a number if the name is taken: "photo.jpg", "photo (2).jpg".
fn free_path(folder: &Path, name: &str) -> PathBuf {
    let (stem, ending) = match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    };
    let mut path = folder.join(name);
    let mut number = 2;
    while path.exists() {
        path = folder.join(format!("{stem} ({number}){ending}"));
        number += 1;
    }
    path
}

/// The name comes from the other PC, so it mustn't lead out of the folder or mean
/// anything special to Windows.
fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = last
        .chars()
        // The second group can make "gpj.exe" look like "exe.jpg".
        .filter(|c| !c.is_control() && !"\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}\u{200e}\u{200f}".contains(*c))
        .map(|c| if "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_end_matches(['.', ' ']);
    // Shorten the front, so the ending still tells what kind of file it is.
    let (stem, ending) = match clean.rfind('.') {
        Some(at) if at > 0 && clean.len() - at <= 16 => clean.split_at(at),
        _ => (clean, ""),
    };
    let stem = &stem[..stem.floor_char_boundary(MAX_NAME - ending.len())];
    let device = stem
        .split('.')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();
    let is_device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&&*device)
        || (device.chars().count() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && !device.ends_with(|c: char| c.is_ascii_alphabetic()));
    match (stem.is_empty(), is_device) {
        (true, _) => format!("file{ending}"),
        (_, true) => format!("_{stem}{ending}"),
        _ => format!("{stem}{ending}"),
    }
}

fn shown(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into(),
    )
}

fn describe(files: &[Offered]) -> String {
    match files {
        [file] => file.name.clone(),
        many => format!("{} files", many.len()),
    }
}

/// Such as "3.4 MB".
pub fn size(bytes: u64) -> String {
    let (mut size, mut units) = (bytes as f64, ["bytes", "KB", "MB", "GB", "TB"].iter());
    let mut unit = units.next().expect("there are five");
    while size >= 1000. {
        let Some(next) = units.next() else {
            break;
        };
        (size, unit) = (size / 1000., next);
    }
    if *unit == "bytes" || size >= 100. {
        format!("{size:.0} {unit}")
    } else {
        format!("{size:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Side {
        files: Files,
        events: Receiver<FileEvent>,
        folder: PathBuf,
    }

    impl Side {
        fn new(name: &str, rule: Rule) -> Self {
            Self::with(name, rule, false)
        }

        fn with(name: &str, rule: Rule, is_fast: bool) -> Self {
            let folder =
                std::env::temp_dir().join(format!("popdesk-files-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(&folder).unwrap();
            let (sender, events) = channel();
            let files = Files::start(
                folder.join("downloads"),
                rule,
                move || is_fast,
                move |event| {
                    let _ = sender.send(event);
                },
            );
            Self {
                files,
                events,
                folder,
            }
        }

        fn file(&self, name: &str, content: &[u8]) -> PathBuf {
            let path = self.folder.join(name);
            std::fs::write(&path, content).unwrap();
            path
        }

        fn saved(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.folder.join("downloads"))
                .map(|entries| entries.map(|e| shown(&e.unwrap().path())).collect())
                .unwrap_or_default();
            names.sort();
            names
        }
    }

    impl Drop for Side {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }

    /// Passes messages between the two until both have said how it went.
    fn exchange(a: &Side, b: &Side, mut on_progress: impl FnMut(bool, &Transfer)) -> [String; 2] {
        let mut over = [None, None];
        let deadline = Instant::now() + Duration::from_secs(20);
        while over.iter().any(Option::is_none) {
            assert!(Instant::now() < deadline, "took too long: {over:?}");
            for (at, (from, to)) in [(a, b), (b, a)].into_iter().enumerate() {
                match from.events.recv_timeout(Duration::from_millis(1)) {
                    Ok(FileEvent::Message(message) | FileEvent::FastMessage(message)) => {
                        to.files.receive(message)
                    }
                    Ok(FileEvent::Over(how)) => over[at] = Some(how),
                    Ok(FileEvent::Progress(Some(transfer))) => on_progress(at == 0, &transfer),
                    _ => {}
                }
            }
        }
        over.map(Option::unwrap)
    }

    #[test]
    fn files_arrive_unchanged_and_are_marked_as_downloads() {
        for is_fast in [false, true] {
            files_arrive(is_fast);
        }
    }

    fn files_arrive(is_fast: bool) {
        let (a, b) = (
            Side::with("from", Rule::Refuse, is_fast),
            Side::with("to", Rule::Accept, is_fast),
        );
        let big: Vec<u8> = (0..3_000_000u32).map(|n| (n * 7 / 3) as u8).collect();
        let paths = vec![
            a.file("big.bin", &big),
            a.file("empty.txt", b""),
            a.file("bangla-\u{9ac}.txt", "\u{9ac}".as_bytes()),
            a.file("last.txt", b""),
        ];
        a.files.send(paths.clone());
        let mut moved = false;
        let over = exchange(&a, &b, |_, t| moved |= t.stage == Stage::Moving);
        assert_eq!(over, ["Sent 4 files.", "Saved 4 files in Downloads."]);
        assert!(moved, "shows progress");
        let expected = ["bangla-\u{9ac}.txt", "big.bin", "empty.txt", "last.txt"];
        assert_eq!(b.saved(), expected);
        let saved = b.folder.join("downloads").join("big.bin");
        assert!(std::fs::read(&saved).unwrap() == big);
        #[cfg(windows)]
        {
            let mark = format!("{}:Zone.Identifier", saved.display());
            assert!(std::fs::read_to_string(mark).unwrap().contains("ZoneId=3"));
        }

        // The same name again doesn't replace anything.
        a.files.send(vec![a.file("big.bin", b"new")]);
        exchange(&a, &b, |_, _| {});
        assert!(
            b.saved().contains(&"big (2).bin".to_owned()),
            "{:?}",
            b.saved()
        );
        assert!(std::fs::read(&saved).unwrap() == big);
    }

    #[test]
    fn nothing_is_saved_without_a_yes() {
        let (a, b) = (Side::new("asks", Rule::Ask), Side::new("asked", Rule::Ask));
        a.files.send(vec![a.file("photo.jpg", b"picture")]);
        let answered = std::cell::Cell::new(false);
        let answer = |yes| {
            let b = &b;
            let answered = &answered;
            move |from_a: bool, t: &Transfer| {
                if !from_a && t.stage == Stage::Asking && !answered.replace(true) {
                    assert_eq!((t.what.as_str(), t.total), ("photo.jpg", 7));
                    assert_eq!(b.saved(), [""; 0]);
                    b.files.answer(yes);
                    if !yes {
                        b.files.send(Vec::new());
                        b.files.stop();
                    }
                }
            }
        };
        let [how, _] = exchange(&a, &b, answer(false));
        assert_eq!(how, "The other PC didn't take the files.");
        assert_eq!(b.saved(), [""; 0]);
        answered.set(false);
        a.files.send(vec![a.folder.join("photo.jpg")]);
        exchange(&a, &b, answer(true));
        assert_eq!(b.saved(), ["photo.jpg"]);
    }

    #[test]
    fn stopping_leaves_nothing_behind() {
        let (a, b) = (
            Side::new("stops", Rule::Ask),
            Side::new("stopped", Rule::Accept),
        );
        a.files.send(vec![a.file("big.bin", &vec![1; 40_000_000])]);
        let over = exchange(&a, &b, |from_a, t| {
            if from_a && t.stage == Stage::Moving {
                a.files.stop();
            }
        });
        assert_eq!(over, ["Stopped.", "The other PC stopped the files."]);
        assert_eq!(b.saved(), [""; 0]);
    }

    /// A line that carries `rate` bytes a second and takes `trip` there and back.
    /// Returns the share of the line that was used, and the longest queue.
    fn send_over(rate: f64, trip: Duration, seconds: u64) -> (f64, Duration) {
        let start = Instant::now();
        let (mut now, mut flow) = (start, Flow::new(false, None));
        let (mut sent, mut written, mut free_at) = (0, 0, start);
        let mut arriving = VecDeque::new();
        let (mut measured, mut longest) = (0, Duration::ZERO);
        while now - start < Duration::from_secs(seconds) {
            while sent - written < flow.room {
                sent += PART as u64;
                flow.sent(sent, now);
                free_at = free_at.max(now) + Duration::from_secs_f64(PART as f64 / rate);
                arriving.push_back((sent, free_at + trip));
            }
            let settled = now - start > Duration::from_secs(seconds / 2);
            if settled {
                longest = longest.max(free_at.saturating_duration_since(now));
            }
            let (total, at) = arriving.pop_front().unwrap();
            now = at;
            measured += if settled { total - written } else { 0 };
            written = total;
            flow.written(written, now);
        }
        (measured as f64 / (rate * seconds as f64 / 2.), longest)
    }

    #[test]
    fn uses_the_line_without_filling_it_up() {
        for (megabits, trip) in [(100., 5), (20., 40), (20., 200), (5., 200), (2., 60)] {
            let rate = megabits * 1e6 / 8.;
            let (used, queue) = send_over(rate, Duration::from_millis(trip), 60);
            println!(
                "{megabits} Mbit/s, {trip} ms: {:.0}% used, {queue:?} queue",
                used * 100.
            );
            assert!(used > 0.6, "{megabits} Mbit/s, {trip} ms: {used}");
            // One part has to be on its way at least, and that takes its time.
            let part = Duration::from_secs_f64(PART as f64 / rate);
            assert!(queue < Duration::from_millis(60) + 2 * part, "{queue:?}");
        }
    }

    #[test]
    fn says_what_cannot_be_sent() {
        let a = Side::new("folder", Rule::Ask);
        let how = |paths| {
            a.files.send(paths);
            loop {
                match a.events.recv_timeout(Duration::from_secs(9)).unwrap() {
                    FileEvent::Over(how) => return how,
                    _ => continue,
                }
            }
        };
        assert!(how(vec![a.folder.clone()]).contains("is a folder"));
        assert!(how(vec![a.folder.join("missing.txt")]).contains("Couldn't open missing.txt"));
        // An older version never answers.
        assert!(how(vec![a.file("x.txt", b"x")]).contains("newer popdesk"));
    }

    #[test]
    fn a_broken_sender_cannot_write_more_than_announced() {
        let b = Side::new("broken", Rule::Accept);
        let file = |name: &str, size| Offered {
            name: name.into(),
            size,
        };
        let batch = 1;
        b.files.receive(FileMessage::Data {
            batch,
            bytes: vec![1; 9],
        });
        b.files.receive(FileMessage::Offer {
            batch,
            files: vec![file("..\\..\\evil.exe", 3)],
        });
        b.files.receive(FileMessage::Data {
            batch,
            bytes: vec![1; 5],
        });
        let how = b.events.iter().find_map(|event| match event {
            FileEvent::Over(how) => Some(how),
            _ => None,
        });
        assert!(how.unwrap().contains("more arrived"));
        assert!(!b.folder.join("evil.exe").exists());
        let endless = vec![file("a", u64::MAX), file("b", u64::MAX)];
        b.files.receive(FileMessage::Offer {
            batch: 2,
            files: endless,
        });
        let refused = b.events.iter().find_map(|event| match event {
            FileEvent::Message(FileMessage::Answer { batch: 2, accepted }) => Some(!accepted),
            _ => None,
        });
        assert_eq!(refused, Some(true));
    }

    #[test]
    fn names_are_made_harmless() {
        for (name, safe) in [
            ("photo.jpg", "photo.jpg"),
            ("..\\..\\Startup\\run.exe", "run.exe"),
            ("C:/Windows/x.dll", "x.dll"),
            ("a:b?.txt", "a_b_.txt"),
            ("CON", "_CON"),
            ("nul.txt", "_nul.txt"),
            ("com1.log", "_com1.log"),
            ("comb.log", "comb.log"),
            ("...", "file"),
            ("", "file"),
            ("x. . ", "x"),
            ("exe\u{202e}gpj.exe", "exegpj.exe"),
        ] {
            assert_eq!(safe_name(name), safe, "{name}");
        }
        let long = safe_name(&format!("{}.jpeg", "\u{9ac}".repeat(300)));
        assert!(long.len() <= MAX_NAME && long.ends_with(".jpeg"));
    }

    #[test]
    fn sizes_are_short() {
        let sizes = [0, 999, 1000, 3_440_000, 250_000_000, 7_900_000_000].map(size);
        let expected = [
            "0 bytes",
            "999 bytes",
            "1.0 KB",
            "3.4 MB",
            "250 MB",
            "7.9 GB",
        ];
        assert_eq!(sizes, expected);
    }
}
