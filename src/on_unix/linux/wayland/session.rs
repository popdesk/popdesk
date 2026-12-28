//! Asks the desktop for permission, and passes the mouse and the keyboard on to it.
//! All desktops offer this in the same way, through the "portals" of freedesktop.org.

use std::io::Write as _;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context as _, Result};
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions,
};
use ashpd::desktop::screencast::{
    CursorMode, IsScreencastSession, Screencast, SelectSourcesOptions, SourceType, Stream,
};
use ashpd::desktop::{PersistMode, ResponseError};
use futures_lite::{StreamExt as _, future};

use super::frames::{self, Frames};
use crate::folders;
use crate::host::Refused;
use crate::on_unix::input::Act;
use crate::on_unix::linux::input::notches;
use crate::protocol::{Button, Position};

const STOPPED: &str = "this desktop has stopped it";

/// Permission to see the screen and to use the mouse and the keyboard.
/// It ends when this is dropped.
pub struct Session {
    pub frames: Arc<Frames>,
    acts: async_channel::Sender<Vec<Act>>,
    _stream: frames::Stream,
}

/// What the desktop allowed.
struct Granted {
    /// The way to the pictures, and their number there.
    pipewire: OwnedFd,
    node: u32,
    /// How large the desktop thinks the screen is. It counts the mouse's place in this.
    size: Option<(i32, i32)>,
}

/// The only one. The screen isn't shared twice at a time.
static CURRENT: Mutex<Weak<Session>> = Mutex::new(Weak::new());

impl Session {
    /// The one that's already there, or a new one.
    pub fn open() -> Result<Arc<Self>> {
        let mut current = CURRENT.lock().unwrap();
        if let Some(session) = current.upgrade().filter(|s| !s.frames.have_ended()) {
            return Ok(session);
        }
        let session = Arc::new(Self::start()?);
        *current = Arc::downgrade(&session);
        Ok(session)
    }

    /// Doesn't wait while the desktop asks the person.
    pub fn current() -> Option<Arc<Self>> {
        CURRENT.try_lock().ok()?.upgrade()
    }

    pub fn act(&self, acts: &[Act]) -> Result<()> {
        self.acts.try_send(acts.to_vec()).context(STOPPED)
    }

    fn start() -> Result<Self> {
        let frames = Arc::new(Frames::default());
        let (acts, to_do) = async_channel::unbounded();
        let (answer, wait) = channel();
        let shared = frames.clone();
        std::thread::Builder::new()
            .name("screen permission".into())
            .spawn(move || {
                future::block_on(run(&answer, &to_do, &shared));
                shared.end(STOPPED);
            })?;
        let granted = wait.recv().context("the desktop doesn't answer")??;
        let stream = frames::Stream::start(granted.pipewire, granted.node, frames.clone())?;
        Ok(Self {
            frames,
            acts,
            _stream: stream,
        })
    }
}

/// Lasts until the desktop or popdesk ends it.
async fn run(
    answer: &Sender<Result<Granted>>,
    to_do: &async_channel::Receiver<Vec<Act>>,
    frames: &Frames,
) {
    let result = match with_control(answer, to_do, frames).await {
        // Smaller desktops can show their screen, but not let anyone control it.
        Err(ashpd::Error::PortalNotFound(_)) => only_watching(answer, to_do).await,
        result => result,
    };
    if let Err(error) = result {
        let _ = answer.send(Err(explain(error)));
    }
}

fn explain(error: ashpd::Error) -> anyhow::Error {
    let reason = match error {
        ashpd::Error::Response(ResponseError::Cancelled) => {
            "it wasn't allowed when this desktop asked".into()
        }
        ashpd::Error::PortalNotFound(_) => "this desktop needs xdg-desktop-portal for that".into(),
        error => format!("this desktop refused: {error}"),
    };
    Refused(reason).into()
}

async fn with_control(
    answer: &Sender<Result<Granted>>,
    to_do: &async_channel::Receiver<Vec<Act>>,
    frames: &Frames,
) -> Result<(), ashpd::Error> {
    let desktop = RemoteDesktop::new().await?;
    let screencast = Screencast::new().await?;
    let session = desktop.create_session(Default::default()).await?;
    let devices = SelectDevicesOptions::default()
        .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(last_permission().as_deref());
    desktop
        .select_devices(&session, devices)
        .await?
        .response()?;
    let sources = sources(&screencast).await;
    screencast
        .select_sources(&session, sources)
        .await?
        .response()?;
    let allowed = desktop
        .start(&session, None, Default::default())
        .await?
        .response()?;
    remember(allowed.restore_token());
    // The person can allow watching alone.
    let may_control = allowed
        .devices()
        .contains(DeviceType::KEYBOARD | DeviceType::POINTER);
    let granted = granted(&screencast, &session, allowed.streams()).await?;
    let (stream, size) = (granted.node, granted.size);
    let mut closed = Box::pin(session.receive_closed().await?);
    let _ = answer.send(Ok(granted));

    let mut scrolled = (0, 0);
    loop {
        let next = future::or(async { to_do.recv().await.ok() }, async {
            closed.next().await;
            None
        });
        let Some(mut acts) = next.await else {
            break;
        };
        while let Ok(more) = to_do.try_recv() {
            acts.extend(more);
        }
        if !may_control {
            continue;
        }
        let size = size_now(size, frames.sizes());
        for (index, act) in acts.iter().enumerate() {
            // Only the newest place of the mouse matters.
            let is_old = matches!(
                (act, acts.get(index + 1)),
                (Act::Move(_), Some(Act::Move(_)))
            );
            if !is_old {
                // One key that doesn't work is no reason to stop.
                let _ = pass_on(&desktop, &session, (stream, size), *act, &mut scrolled).await;
            }
        }
    }
    let _ = session.close().await;
    Ok(())
}

async fn only_watching(
    answer: &Sender<Result<Granted>>,
    to_do: &async_channel::Receiver<Vec<Act>>,
) -> Result<(), ashpd::Error> {
    let screencast = Screencast::new().await?;
    let session = screencast.create_session(Default::default()).await?;
    let sources = sources(&screencast)
        .await
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(last_permission().as_deref());
    screencast
        .select_sources(&session, sources)
        .await?
        .response()?;
    let allowed = screencast
        .start(&session, None, Default::default())
        .await?
        .response()?;
    remember(allowed.restore_token());
    let granted = granted(&screencast, &session, allowed.streams()).await?;
    let mut closed = Box::pin(session.receive_closed().await?);
    let _ = answer.send(Ok(granted));
    let stopped = async {
        closed.next().await;
    };
    future::or(stopped, async { while to_do.recv().await.is_ok() {} }).await;
    let _ = session.close().await;
    Ok(())
}

async fn sources(screencast: &Screencast) -> SelectSourcesOptions {
    let modes = screencast.available_cursor_modes().await;
    // The viewer draws the cursor itself, because that's faster.
    let cursor = match modes {
        Ok(modes) if !modes.contains(CursorMode::METADATA) => CursorMode::EMBEDDED,
        _ => CursorMode::METADATA,
    };
    SelectSourcesOptions::default()
        .set_cursor_mode(cursor)
        .set_sources(SourceType::MONITOR)
        .set_multiple(false)
}

async fn granted(
    screencast: &Screencast,
    session: &ashpd::desktop::Session<impl IsScreencastSession>,
    streams: &[Stream],
) -> Result<Granted, ashpd::Error> {
    let stream = streams.first().ok_or(ashpd::Error::NoResponse)?;
    Ok(Granted {
        pipewire: screencast
            .open_pipe_wire_remote(session, Default::default())
            .await?,
        node: stream.pipe_wire_node_id(),
        size: stream.size(),
    })
}

async fn pass_on(
    desktop: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    (stream, size): (u32, (f64, f64)),
    act: Act,
    scrolled: &mut (i32, i32),
) -> Result<(), ashpd::Error> {
    let state = |down| match down {
        true => KeyState::Pressed,
        false => KeyState::Released,
    };
    match act {
        Act::Move(to) => {
            let (x, y) = place(to, size);
            desktop
                .notify_pointer_motion_absolute(session, stream, x, y, Default::default())
                .await
        }
        // The desktop repeats held keys by itself.
        Act::Key { again: true, .. } => Ok(()),
        Act::Key { code, down, .. } => {
            desktop
                .notify_keyboard_keycode(session, code as i32, state(down), Default::default())
                .await
        }
        Act::Button { button, down } => {
            // From linux/input-event-codes.h.
            let code = match button {
                Button::Left => 0x110,
                Button::Right => 0x111,
                Button::Middle => 0x112,
                Button::Back => 0x113,
                Button::Forward => 0x114,
            };
            desktop
                .notify_pointer_button(session, code, state(down), Default::default())
                .await
        }
        Act::Wheel {
            horizontal,
            vertical,
        } => {
            let right = notches(&mut scrolled.0, horizontal);
            // Here, down is positive.
            let down = -notches(&mut scrolled.1, vertical);
            for (axis, steps) in [(Axis::Horizontal, right), (Axis::Vertical, down)] {
                if steps != 0 {
                    desktop
                        .notify_pointer_axis_discrete(session, axis, steps, Default::default())
                        .await?;
                }
            }
            Ok(())
        }
    }
}

/// How large the desktop thinks the screen is now. It only said so at the start, and the
/// pictures are larger than that by however much the desktop enlarges everything.
fn size_now(
    at_start: Option<(i32, i32)>,
    (now, first): ((usize, usize), (usize, usize)),
) -> (f64, f64) {
    let scale = |at_start: Option<i32>, now: usize, first: usize| match at_start {
        Some(length) if length > 0 && first > 0 => f64::from(length) * now as f64 / first as f64,
        _ => now as f64,
    };
    (
        scale(at_start.map(|size| size.0), now.0, first.0),
        scale(at_start.map(|size| size.1), now.1, first.1),
    )
}

/// The place on a screen of this size.
fn place(at: Position, (width, height): (f64, f64)) -> (f64, f64) {
    let scale = |part: u16, length: f64| f64::from(part) / 65535. * (length - 1.).max(0.);
    (scale(at.x, width), scale(at.y, height))
}

/// With this, the desktop recognises popdesk and doesn't ask every time.
fn permission_file() -> PathBuf {
    folders::settings_folder().join("screen-permission")
}

fn last_permission() -> Option<String> {
    std::fs::read_to_string(permission_file()).ok()
}

/// Each one works only once, so there's a new one every time.
fn remember(permission: Option<&str>) {
    let file = permission_file();
    let Some(permission) = permission else {
        let _ = std::fs::remove_file(file);
        return;
    };
    let _ = file.parent().map(std::fs::create_dir_all);
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        // Nobody else on this PC may use it.
        .mode(0o600)
        .open(file);
    if let Ok(mut file) = opened {
        let _ = file.write_all(permission.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_reach_every_edge() {
        let at = |x, y| place(Position { x, y }, (1921., 1081.));
        assert_eq!(at(0, 0), (0., 0.));
        assert_eq!(at(65535, 65535), (1920., 1080.));
        let (x, y) = at(32768, 32768);
        assert!((x - 960.).abs() < 0.1 && (y - 540.).abs() < 0.1);
    }

    #[test]
    fn follows_the_size_of_the_screen() {
        let (full, half) = ((3840, 2160), (1920, 1080));
        // Everything is twice as large there.
        let start = Some((1920, 1080));
        assert_eq!(size_now(start, (full, full)), (1920., 1080.));
        assert_eq!(size_now(start, (half, full)), (960., 540.));
        assert_eq!(size_now(None, (half, full)), (1920., 1080.));
    }
}
