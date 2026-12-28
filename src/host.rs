//! The PC being controlled: streams its screen and replays the viewer's input.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::guard;
use crate::input::Injector;
use crate::net::{Link, MAX_BITRATE};
use crate::protocol::{NewestOnly, PointerMove, ToHost, ToViewer, decode, encode};
use crate::video::capture::{Capture, Interrupted};
use crate::video::encoder::Encoder;
use crate::video::gpu;

const FPS: u32 = 60;
const MIN_BITRATE: u64 = 300_000;
/// Viewers send a ping twice a second, so this much silence means trouble.
const RELEASE_KEYS_AFTER: Duration = Duration::from_secs(3);
/// After the screen stops changing, a few more frames sharpen the last picture.
const SHARPENING_FRAMES: u32 = 8;
const SHARPENING_EVERY: Duration = Duration::from_millis(80);
/// While the network is behind, nothing can be sent. Without this pause, checking
/// again and again would keep a whole processor core busy.
const CONGESTED_PAUSE: Duration = Duration::from_millis(1);
/// How often to look for windows that nobody else should see.
const GUARD_EVERY: Duration = Duration::from_millis(150);
/// Sent instead of the screen while one is open.
const COVER: [f32; 4] = [0.08, 0.09, 0.11, 1.0];

/// Everything the network thread and the video thread share.
struct Shared {
    may_control: AtomicBool,
    /// The other person has the password, so this is their PC.
    is_owner: bool,
    /// Something private is on the screen, so the viewer sees and does nothing.
    covered: AtomicBool,
    running: AtomicBool,
    keyframe: AtomicBool,
    bits_per_second: AtomicU64,
    input: Mutex<Input>,
}

/// The screen can't be shared, and trying again wouldn't change that.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Refused(pub String);

struct Input {
    injector: Injector,
    newest: NewestOnly,
    last_heard: Instant,
}

/// A running host session. Dropping it stops the stream and releases all keys.
pub struct Host {
    shared: Arc<Shared>,
    link: Link,
}

impl Host {
    /// `on_cover` hears when something private appears on the screen, or is gone.
    /// `on_error` is called at most once, if the screen can't be shared at all.
    pub fn start(
        link: Link,
        may_control: bool,
        is_owner: bool,
        on_cover: impl Fn(bool) + Send + 'static,
        on_error: impl FnOnce(String) + Send + 'static,
    ) -> Self {
        let covered = guard::something_private_is_open();
        let shared = Arc::new(Shared {
            may_control: AtomicBool::new(may_control),
            is_owner,
            covered: AtomicBool::new(covered),
            running: AtomicBool::new(true),
            keyframe: AtomicBool::new(true),
            bits_per_second: AtomicU64::new(4_000_000),
            input: Mutex::new(Input {
                injector: Injector::default(),
                newest: NewestOnly::default(),
                last_heard: Instant::now(),
            }),
        });
        let (thread_shared, thread_link) = (shared.clone(), link.clone());
        std::thread::Builder::new()
            .name("host video".into())
            .spawn(move || {
                if let Err(error) = stream(&thread_shared, &thread_link) {
                    on_error(format!("{error:#}"));
                }
            })
            .expect("the system can start a thread");
        let watched = shared.clone();
        std::thread::Builder::new()
            .name("guard".into())
            .spawn(move || {
                on_cover(covered);
                while watched.is_running() {
                    std::thread::sleep(GUARD_EVERY);
                    let covered = guard::something_private_is_open();
                    if watched.covered.swap(covered, Ordering::Relaxed) != covered {
                        watched.release_all();
                        on_cover(covered);
                    }
                }
            })
            .expect("the system can start a thread");
        Self { shared, link }
    }

    pub fn set_control(&self, may_control: bool) {
        self.shared
            .may_control
            .store(may_control, Ordering::Relaxed);
        self.shared.release_all();
    }

    pub fn keyframe_wanted(&self) {
        self.shared.keyframe.store(true, Ordering::Relaxed);
    }

    /// `network` is how much video the connection can carry.
    pub fn set_bitrate(&self, network: u64) {
        let video = network.clamp(MIN_BITRATE, MAX_BITRATE);
        self.shared.bits_per_second.store(video, Ordering::Relaxed);
    }

    pub fn control(&self, message: &ToHost) {
        if let ToHost::Ping { sent_us } = *message {
            self.link.send_small(encode(&ToViewer::Pong { sent_us }));
        }
        let mut input = self.shared.input.lock().unwrap();
        input.last_heard = Instant::now();
        if self.shared.accepts_input() && (self.shared.is_owner || !guard::is_for_popdesk(message))
        {
            if !self.shared.is_owner {
                guard::remote_input(message);
            }
            input.injector.apply(message);
        }
    }

    pub fn pointer(&self, message: &[u8]) {
        if let Some(PointerMove { sequence, to }) = decode(message) {
            let mut input = self.shared.input.lock().unwrap();
            input.last_heard = Instant::now();
            if input.newest.accept(sequence) && self.shared.accepts_input() {
                input.injector.move_to(to);
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::Relaxed);
        self.shared.release_all();
    }
}

impl Shared {
    fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Ask while holding the lock on `input`, so nothing gets in after `release_all`.
    fn accepts_input(&self) -> bool {
        self.may_control.load(Ordering::Relaxed) && !self.covered.load(Ordering::Relaxed)
    }

    fn release_all(&self) {
        self.input.lock().unwrap().release_all();
    }

    fn release_stuck_keys(&self) {
        let mut input = self.input.lock().unwrap();
        if input.last_heard.elapsed() > RELEASE_KEYS_AFTER {
            input.release_all();
        }
    }
}

impl Input {
    fn release_all(&mut self) {
        guard::remote_input(&ToHost::ReleaseAll);
        self.injector.release_all();
    }
}

fn stream(shared: &Shared, link: &Link) -> Result<()> {
    gpu::init_thread()?;
    let mut failures = 0;
    while shared.is_running() {
        let started = Instant::now();
        let error = match stream_until_interrupted(shared, link) {
            Ok(()) => return Ok(()),
            Err(error) if error.is::<Refused>() => return Err(error),
            Err(error) => error,
        };
        // The lock screen and admin prompts can stay up for as long as they like.
        // Anything else has to recover within a few tries.
        if !error.is::<Interrupted>() {
            failures = if started.elapsed() > Duration::from_secs(10) {
                1
            } else {
                failures + 1
            };
            if failures > 5 {
                return Err(error);
            }
        }
        shared.release_stuck_keys();
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn stream_until_interrupted(shared: &Shared, link: &Link) -> Result<()> {
    let mut capture = Capture::new()?;
    let mut bitrate = shared.bits_per_second.load(Ordering::Relaxed);
    let mut encoder = Encoder::new(&capture.gpu, capture.size, FPS, bitrate as u32)?;
    shared.keyframe.store(true, Ordering::Relaxed);

    let mut pace = Pace::new(Instant::now());
    let mut has_picture = false;
    let cover = capture.gpu.plain(capture.size, COVER)?;
    let mut covered = shared.covered.load(Ordering::Relaxed);
    while shared.is_running() {
        let mut wait = pace.wait(Instant::now());
        if link.is_congested() {
            wait = wait.max(CONGESTED_PAUSE);
        }
        let update = capture.next(wait.as_millis() as u32)?;
        if let Some(cursor) = update.cursor {
            link.send_control(encode(&cursor));
        }
        if update.picture {
            has_picture = true;
            pace.changed();
        }
        // Asked after the capture, so a new picture can't slip past.
        if covered != shared.covered.load(Ordering::Relaxed) {
            covered = !covered;
            pace.changed();
            // Later pictures must not build on what was there before.
            shared.keyframe.store(true, Ordering::Relaxed);
        }
        shared.release_stuck_keys();

        let now = Instant::now();
        let keyframe = shared.keyframe.load(Ordering::Relaxed);
        if !has_picture || !(keyframe || pace.is_due(now)) || link.is_congested() {
            continue;
        }
        let wanted = shared.bits_per_second.load(Ordering::Relaxed);
        // Small wobbles aren't worth disturbing the encoder for.
        if wanted.abs_diff(bitrate) > bitrate / 10 {
            bitrate = wanted;
            encoder.set_bitrate(bitrate as u32);
        }
        shared.keyframe.store(false, Ordering::Relaxed);
        let picture = if covered { &cover } else { &capture.picture };
        let data = encoder.encode(picture, keyframe)?;
        if !data.is_empty() {
            link.send_video(data, now);
        }
        pace.sent(now, now.elapsed());
    }
    Ok(())
}

/// Decides when to send the next frame.
struct Pace {
    last_sent: Option<Instant>,
    changed: bool,
    sharpening_left: u32,
    encode_time: Duration,
    started: Instant,
}

impl Pace {
    fn new(now: Instant) -> Self {
        Self {
            last_sent: None,
            changed: false,
            sharpening_left: 0,
            encode_time: Duration::ZERO,
            started: now,
        }
    }

    fn changed(&mut self) {
        self.changed = true;
        self.sharpening_left = SHARPENING_FRAMES;
    }

    fn sent(&mut self, now: Instant, took: Duration) {
        if !self.changed {
            self.sharpening_left = self.sharpening_left.saturating_sub(1);
        }
        self.changed = false;
        self.last_sent = Some(now);
        self.encode_time = (self.encode_time * 7 + took) / 8;
    }

    /// The shortest time between frames. A slow PC needs time for other things too.
    fn interval(&self) -> Duration {
        // Slightly under one screen refresh, so timing wobbles don't halve the rate.
        let screen = Duration::from_micros(1_000_000 / u64::from(FPS) * 9 / 10);
        screen.max(self.encode_time * 3 / 2)
    }

    fn next_due(&self) -> Option<Instant> {
        let last = self.last_sent.unwrap_or(self.started);
        if self.changed {
            Some(last + self.interval())
        } else if self.sharpening_left > 0 {
            Some(last + SHARPENING_EVERY.max(self.interval()))
        } else {
            None
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        self.last_sent.is_none() || self.next_due().is_some_and(|at| at <= now)
    }

    /// How long to wait for the screen to change.
    fn wait(&self, now: Instant) -> Duration {
        let idle = Duration::from_millis(100);
        self.next_due()
            .map_or(idle, |at| at.saturating_duration_since(now).min(idle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn sends_changes_at_once_but_not_faster_than_the_limit() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        assert!(pace.is_due(start), "the first picture goes out immediately");
        pace.changed();
        pace.sent(start, 4 * MS);
        pace.changed();
        assert!(!pace.is_due(start + 5 * MS));
        assert!(pace.is_due(start + 16 * MS), "60 frames per second");
        assert!(pace.is_due(start + 500 * MS));
    }

    #[test]
    fn slows_down_when_encoding_is_slow() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        for _ in 0..50 {
            pace.changed();
            pace.sent(start, 40 * MS);
        }
        pace.changed();
        assert!(!pace.is_due(start + 50 * MS));
        assert!(pace.is_due(start + 61 * MS));
    }

    #[test]
    fn sharpens_a_still_picture_then_goes_quiet() {
        let mut now = Instant::now();
        let mut pace = Pace::new(now);
        pace.changed();
        pace.sent(now, 4 * MS);
        let mut extra = 0;
        for _ in 0..100 {
            now += pace.wait(now).max(MS);
            if pace.is_due(now) {
                pace.sent(now, 4 * MS);
                extra += 1;
            }
        }
        assert_eq!(extra, SHARPENING_FRAMES);
        assert_eq!(pace.wait(now), 100 * MS, "a still screen costs nothing");
    }
}
