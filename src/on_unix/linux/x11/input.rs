//! Moves the mouse and presses keys through the X server.

use std::time::{Duration, Instant};

use anyhow::Result;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
    MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;

use super::super::input::notches;
use super::super::{Monitor, Screen};
use crate::on_unix::input::Act;
use crate::protocol::Button;

const LOOK_AGAIN_AFTER: Duration = Duration::from_secs(1);

pub struct Input {
    screen: Screen,
    monitor: Monitor,
    looked: Instant,
    /// Scrolling that doesn't fill a whole notch yet.
    scrolled: (i32, i32),
}

impl Input {
    pub fn new() -> Result<Self> {
        let screen = Screen::connect()?;
        screen.server.xtest_get_version(2, 2)?.reply()?;
        let monitor = screen.main_monitor()?;
        Ok(Self {
            screen,
            monitor,
            looked: Instant::now(),
            scrolled: (0, 0),
        })
    }

    pub fn send(&mut self, acts: &[Act]) -> Result<()> {
        // The resolution can change at any time.
        if self.looked.elapsed() > LOOK_AGAIN_AFTER {
            self.monitor = self.screen.main_monitor()?;
            self.looked = Instant::now();
        }
        for act in acts {
            match *act {
                Act::Move(to) => {
                    let to = self.monitor.pixel(to);
                    self.fake(MOTION_NOTIFY_EVENT, 0, to)?;
                }
                // The X server repeats held keys by itself.
                Act::Key { again: true, .. } => {}
                Act::Key { code, down, .. } => {
                    let kind = if down {
                        KEY_PRESS_EVENT
                    } else {
                        KEY_RELEASE_EVENT
                    };
                    // X counts from 8 for historical reasons, and knows no more than 255.
                    if let Ok(code) = u8::try_from(code + 8) {
                        self.fake(kind, code, (0, 0))?;
                    }
                }
                Act::Button { button, down } => {
                    let number = match button {
                        Button::Left => 1,
                        Button::Middle => 2,
                        Button::Right => 3,
                        Button::Back => 8,
                        Button::Forward => 9,
                    };
                    self.press(number, down)?;
                }
                Act::Wheel {
                    horizontal,
                    vertical,
                } => {
                    let (right, up) = &mut self.scrolled;
                    let clicks = [
                        (notches(right, horizontal), 7, 6),
                        (notches(up, vertical), 4, 5),
                    ];
                    // X sees the wheel as buttons that are clicked once per notch.
                    for (notches, positive, negative) in clicks {
                        let number = if notches > 0 { positive } else { negative };
                        for _ in 0..notches.unsigned_abs() {
                            self.press(number, true)?;
                            self.press(number, false)?;
                        }
                    }
                }
            }
        }
        self.screen.server.flush()?;
        Ok(())
    }

    fn press(&self, button: u8, down: bool) -> Result<()> {
        let kind = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        self.fake(kind, button, (0, 0))
    }

    fn fake(&self, kind: u8, detail: u8, (x, y): (i16, i16)) -> Result<()> {
        let (server, root) = (&self.screen.server, self.screen.root);
        server.xtest_fake_input(kind, detail, 0, root, x, y, 0)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::on_unix::input::Injector;
    use crate::protocol::{Position, ToHost};
    use x11rb::protocol::xproto::ConnectionExt as _;

    /// Moves the real mouse and taps F24, a key no program listens to:
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs a screen"]
    fn really_moves_the_mouse_and_presses_keys() {
        let screen = Screen::connect().unwrap();
        let monitor = screen.main_monitor().unwrap();
        let mut injector = Injector::default();
        for (x, y) in [(0, 0), (32768, 32768), (65535, 65535), (12345, 54321)] {
            let to = Position { x, y };
            injector.move_to(to);
            std::thread::sleep(Duration::from_millis(30));
            let mouse = screen.server.query_pointer(screen.root).unwrap();
            let mouse = mouse.reply().unwrap();
            assert_eq!((mouse.root_x, mouse.root_y), monitor.pixel(to));
        }
        let is_down = || {
            let keys = screen.server.query_keymap().unwrap().reply().unwrap().keys;
            let code = 194 + 8;
            keys[code / 8] & 1 << (code % 8) != 0
        };
        injector.apply(&ToHost::Key {
            scan_code: 0x76,
            extended: false,
            down: true,
        });
        std::thread::sleep(Duration::from_millis(30));
        assert!(is_down());
        injector.release_all();
        std::thread::sleep(Duration::from_millis(30));
        assert!(!is_down());
    }
}
