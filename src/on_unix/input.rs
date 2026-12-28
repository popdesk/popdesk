//! Replays the viewer's mouse and keyboard on this PC.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::system::input::Input;
use super::{keys, system};
use crate::protocol::{Button, Position, ToHost};

const TRY_AGAIN_AFTER: Duration = Duration::from_secs(1);

/// What the system has to do for a message.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Act {
    Move(Position),
    /// `again` is for a key that is held and repeats.
    Key {
        code: u32,
        down: bool,
        again: bool,
    },
    Button {
        button: Button,
        down: bool,
    },
    /// 120 units are one notch of the wheel. Up and right are positive.
    Wheel {
        horizontal: i16,
        vertical: i16,
    },
}

/// Remembers what is held down, so nothing stays stuck if the viewer vanishes.
#[derive(Default)]
pub struct Injector {
    keys: HashSet<u32>,
    buttons: HashSet<Button>,
    system: Option<Input>,
    failed: Option<Instant>,
}

impl Injector {
    pub fn move_to(&mut self, position: Position) {
        self.send(&[Act::Move(position)]);
    }

    pub fn apply(&mut self, message: &ToHost) {
        let acts = self.acts_for(message);
        self.send(&acts);
    }

    pub fn release_all(&mut self) {
        self.apply(&ToHost::ReleaseAll);
    }

    fn send(&mut self, acts: &[Act]) {
        if acts.is_empty() {
            return;
        }
        if self.system.is_none() {
            // Trying again for every bit of mouse movement would be slow.
            if self.failed.is_some_and(|at| at.elapsed() < TRY_AGAIN_AFTER) {
                return;
            }
            self.system = system::input::Input::new().ok();
        }
        let sent = self.system.as_mut().is_some_and(|s| s.send(acts).is_ok());
        if !sent {
            self.system = None;
        }
        self.failed = (!sent).then(Instant::now);
    }

    fn acts_for(&mut self, message: &ToHost) -> Vec<Act> {
        match *message {
            ToHost::Key {
                scan_code,
                extended,
                down,
            } => {
                let Some(code) = keys::to_system(scan_code, extended) else {
                    return Vec::new();
                };
                let was_down = if down {
                    !self.keys.insert(code)
                } else {
                    self.keys.remove(&code)
                };
                let again = down && was_down;
                vec![Act::Key { code, down, again }]
            }
            ToHost::Button { button, down, at } => {
                if down {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
                }
                // Move first, so the click can't land where the mouse was a moment ago.
                vec![Act::Move(at), Act::Button { button, down }]
            }
            ToHost::Wheel {
                horizontal,
                vertical,
            } => vec![Act::Wheel {
                horizontal,
                vertical,
            }],
            ToHost::ReleaseAll => {
                let keys = self.keys.drain().map(|code| Act::Key {
                    code,
                    down: false,
                    again: false,
                });
                let buttons = self.buttons.drain().map(|button| Act::Button {
                    button,
                    down: false,
                });
                keys.chain(buttons).collect()
            }
            ToHost::Ping { .. } | ToHost::Clipboard { .. } | ToHost::Files(_) => Vec::new(),
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    // These only check what would be sent.
    use super::*;

    /// Runs a check without `Drop` releasing keys for real.
    fn with(check: impl FnOnce(&mut Injector)) {
        let mut injector = Injector::default();
        check(&mut injector);
        std::mem::forget(injector);
    }

    const A: u16 = 0x1E;

    fn key(scan_code: u16, down: bool) -> ToHost {
        ToHost::Key {
            scan_code,
            extended: false,
            down,
        }
    }

    #[test]
    fn a_click_moves_there_first() {
        with(|injector| {
            let at = Position { x: 1000, y: 65535 };
            let (button, down) = (Button::Left, true);
            let acts = injector.acts_for(&ToHost::Button { button, down, at });
            assert_eq!(acts, [Act::Move(at), Act::Button { button, down }]);
        });
    }

    #[test]
    fn releases_exactly_what_is_still_held() {
        with(|injector| {
            injector.acts_for(&key(A, true));
            injector.acts_for(&key(0x2E, true));
            injector.acts_for(&key(0x2E, false));
            injector.acts_for(&ToHost::Button {
                button: Button::Right,
                down: true,
                at: Position { x: 0, y: 0 },
            });
            let released = injector.acts_for(&ToHost::ReleaseAll);
            let a = keys::to_system(A, false).unwrap();
            let expected = [
                Act::Key {
                    code: a,
                    down: false,
                    again: false,
                },
                Act::Button {
                    button: Button::Right,
                    down: false,
                },
            ];
            assert_eq!(released, expected);
            assert!(injector.acts_for(&ToHost::ReleaseAll).is_empty());
        });
    }

    #[test]
    fn notices_keys_that_repeat() {
        with(|injector| {
            let again = |acts: Vec<Act>| matches!(acts[..], [Act::Key { again: true, .. }]);
            assert!(!again(injector.acts_for(&key(A, true))));
            assert!(again(injector.acts_for(&key(A, true))));
            assert!(!again(injector.acts_for(&key(A, false))));
            assert!(!again(injector.acts_for(&key(A, true))));
            assert!(
                injector.acts_for(&key(0x21D, true)).is_empty(),
                "no such key"
            );
        });
    }
}
