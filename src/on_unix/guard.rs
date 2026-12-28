//! Hides the screen while a bank, a wallet or a password manager is on it.
//!
//! Scammers talk people into opening their bank while they watch. Nobody can
//! switch this off during a session, because a scammer would ask for exactly that.
//! It goes by the titles of windows, so a page without a telling title slips by.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::{system::windows, viewer};
use crate::protocol::{Button, ToHost};
use crate::titles::is_private;

/// The desktop passes a click on much faster than this.
const LANDS_WITHIN: Duration = Duration::from_millis(500);

/// Whether popdesk can find out which windows are open. Without that, it can't hide
/// a bank, and `is_for_popdesk` never knows.
pub fn sees_windows() -> bool {
    windows::are_known()
}

/// Whether any window on the screen shows something private, even behind others.
pub fn something_private_is_open() -> bool {
    windows::on_screen().iter().any(|window| {
        // Our own windows show names that the other PC picks.
        !is_ours(window.process) && window.names.iter().any(|name| is_private(name))
    })
}

/// Whether this click or key press would land in popdesk itself. The other PC
/// mustn't answer questions that are meant for the person here.
pub fn is_for_popdesk(message: &ToHost) -> bool {
    let process = match message {
        ToHost::Button { down: true, at, .. } => windows::process_at(*at),
        ToHost::Key { down: true, .. } => windows::active_process(),
        _ => None,
    };
    process.is_some_and(is_ours)
}

/// Call this before the other PC's clicks and keys are passed on.
pub fn remote_input(message: &ToHost) {
    REMOTE.lock().unwrap().note(message, Instant::now());
}

/// Whether a click or key press in popdesk may come from the other PC, although
/// `is_for_popdesk` didn't notice.
pub fn may_be_remote() -> bool {
    !sees_windows() && REMOTE.lock().unwrap().is_busy(Instant::now())
}

static REMOTE: LazyLock<Mutex<Remote>> = LazyLock::new(Mutex::default);

/// What the other PC does with the mouse and the keyboard of this one.
#[derive(Default)]
struct Remote {
    keys: HashSet<(u16, bool)>,
    buttons: HashSet<Button>,
    last: Option<Instant>,
}

impl Remote {
    fn note(&mut self, message: &ToHost, now: Instant) {
        match *message {
            ToHost::Key {
                scan_code,
                extended,
                down: true,
            } => {
                self.keys.insert((scan_code, extended));
            }
            ToHost::Key {
                scan_code,
                extended,
                down: false,
            } => {
                self.keys.remove(&(scan_code, extended));
            }
            ToHost::Button {
                button, down: true, ..
            } => {
                self.buttons.insert(button);
            }
            ToHost::Button {
                button,
                down: false,
                ..
            } => {
                self.buttons.remove(&button);
            }
            ToHost::ReleaseAll if self.holds_something() => {
                self.keys.clear();
                self.buttons.clear();
            }
            _ => return,
        }
        self.last = Some(now);
    }

    /// The desktop repeats a held key for as long as it's held.
    fn holds_something(&self) -> bool {
        !self.keys.is_empty() || !self.buttons.is_empty()
    }

    fn is_busy(&self, now: Instant) -> bool {
        let is_recent = |last| now.saturating_duration_since(last) < LANDS_WITHIN;
        self.holds_something() || self.last.is_some_and(is_recent)
    }
}

/// The picture of another PC has a process of its own.
fn is_ours(process: u32) -> bool {
    process == std::process::id() || viewer::is_window(process)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_keys_count_while_they_are_held_and_a_moment_longer() {
        let start = Instant::now();
        let later = |ms| start + Duration::from_millis(ms);
        let key = |down| ToHost::Key {
            scan_code: 0x1C,
            extended: false,
            down,
        };
        let mut remote = Remote::default();
        assert!(!remote.is_busy(start));
        remote.note(&key(true), start);
        assert!(remote.is_busy(later(60_000)));
        remote.note(&key(false), later(60_000));
        assert!(remote.is_busy(later(60_400)));
        assert!(!remote.is_busy(later(60_600)));

        remote.note(&key(true), later(70_000));
        remote.note(&ToHost::ReleaseAll, later(70_100));
        assert!(!remote.is_busy(later(70_700)));
        // Nothing was held, so nothing happens on this PC.
        remote.note(&ToHost::ReleaseAll, later(80_000));
        assert!(!remote.is_busy(later(80_000)));
    }

    #[test]
    #[ignore = "needs a screen"]
    fn looks_at_the_real_windows() {
        let started = std::time::Instant::now();
        println!("private: {}", something_private_is_open());
        assert!(started.elapsed().as_millis() < 500);
    }
}
