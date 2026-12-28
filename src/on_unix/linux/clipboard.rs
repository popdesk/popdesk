//! Notices when something is copied.

use std::time::{Duration, Instant};

use anyhow::Result;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, Window, WindowClass};

use super::{Atoms, Screen, is_wayland};

/// Wayland doesn't say when something is copied, so look from time to time.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// Programs normally answer at once.
const ANSWER_WITHIN: Duration = Duration::from_millis(300);

pub struct Changes(Source);

enum Source {
    X11(Box<Desk>),
    Wayland { looked: Instant },
}

struct Desk {
    screen: Screen,
    atoms: Atoms,
    /// Answers need a window to go to. Nobody sees this one.
    window: Window,
}

impl Changes {
    pub fn watch() -> Result<Self> {
        if is_wayland() {
            let looked = Instant::now();
            return Ok(Self(Source::Wayland { looked }));
        }
        let screen = Screen::connect()?;
        let server = &screen.server;
        let atoms = Atoms::new(server)?.reply()?;
        server.xfixes_query_version(5, 0)?.reply()?;
        let window = server.generate_id()?;
        let (kind, look) = (WindowClass::INPUT_ONLY, CreateWindowAux::new());
        server.create_window(0, window, screen.root, 0, 0, 1, 1, 0, kind, 0, &look)?;
        server.xfixes_select_selection_input(
            window,
            atoms.CLIPBOARD,
            SelectionEventMask::SET_SELECTION_OWNER,
        )?;
        server.flush()?;
        Ok(Self(Source::X11(Box::new(Desk {
            screen,
            atoms,
            window,
        }))))
    }

    /// Whether something may have been copied since the last time.
    pub fn any(&mut self) -> bool {
        match &mut self.0 {
            Source::X11(desk) => {
                let mut found = false;
                while let Ok(Some(event)) = desk.screen.server.poll_for_event() {
                    found |= matches!(event, Event::XfixesSelectionNotify(_));
                }
                found
            }
            Source::Wayland { looked } => {
                let is_time = looked.elapsed() > LOOK_EVERY;
                if is_time {
                    *looked = Instant::now();
                }
                is_time
            }
        }
    }

    /// Password managers mark what they copy.
    pub fn is_private(&self) -> bool {
        match &self.0 {
            Source::X11(desk) => desk.is_secret().unwrap_or(false),
            Source::Wayland { .. } => false,
        }
    }
}

impl Desk {
    fn is_secret(&self) -> Result<bool> {
        let (server, atoms, window) = (&self.screen.server, &self.atoms, self.window);
        server.convert_selection(
            window,
            atoms.CLIPBOARD,
            atoms.SECRET,
            atoms.POPDESK,
            x11rb::CURRENT_TIME,
        )?;
        server.flush()?;
        let asked = Instant::now();
        while asked.elapsed() < ANSWER_WITHIN {
            match server.poll_for_event()? {
                Some(Event::SelectionNotify(answer)) if answer.property == x11rb::NONE => {
                    return Ok(false);
                }
                Some(Event::SelectionNotify(answer)) => {
                    let any = AtomEnum::ANY;
                    let hint = server.get_property(true, window, answer.property, any, 0, 16)?;
                    return Ok(hint.reply()?.value.starts_with(b"secret"));
                }
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        Ok(false)
    }
}
