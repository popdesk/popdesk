//! Replays the viewer's mouse and keyboard on this PC.

use std::collections::HashSet;

use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};

use crate::protocol::{Button, Position, ToHost};

/// Remembers what is held down, so nothing stays stuck if the viewer vanishes.
#[derive(Default)]
pub struct Injector {
    keys: HashSet<(u16, bool)>,
    buttons: HashSet<Button>,
}

impl Injector {
    pub fn move_to(&mut self, position: Position) {
        send(&[mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, position, 0)]);
    }

    pub fn apply(&mut self, message: &ToHost) {
        send(&self.inputs_for(message));
    }

    pub fn release_all(&mut self) {
        self.apply(&ToHost::ReleaseAll);
    }

    fn inputs_for(&mut self, message: &ToHost) -> Vec<INPUT> {
        match *message {
            ToHost::Key {
                scan_code,
                extended,
                down,
            } => {
                if down {
                    self.keys.insert((scan_code, extended));
                } else {
                    self.keys.remove(&(scan_code, extended));
                }
                vec![key(scan_code, extended, down)]
            }
            ToHost::Button { button, down, at } => {
                if down {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
                }
                // Move first, in the same batch, so the click can't land where
                // the mouse was a moment ago.
                let here = mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, at, 0);
                vec![here, click(button, down)]
            }
            ToHost::Wheel {
                horizontal,
                vertical,
            } => [
                (MOUSEEVENTF_WHEEL, vertical),
                (MOUSEEVENTF_HWHEEL, horizontal),
            ]
            .into_iter()
            .filter(|(_, amount)| *amount != 0)
            .map(|(axis, amount)| mouse(axis, NOWHERE, i32::from(amount) as u32))
            .collect(),
            ToHost::ReleaseAll => {
                let keys = self
                    .keys
                    .drain()
                    .map(|(code, extended)| key(code, extended, false));
                let buttons = self.buttons.drain().map(|button| click(button, false));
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

const NOWHERE: Position = Position { x: 0, y: 0 };

fn send(inputs: &[INPUT]) {
    if !inputs.is_empty() {
        // Windows blocks this while an admin window is in front. There's nothing
        // to undo, and the next input may well go through.
        unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    }
}

fn key(scan_code: u16, extended: bool, down: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wScan: scan_code,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

/// Positions run from 0 to 65535 across the main screen, exactly as in `Position`.
fn mouse(flags: MOUSE_EVENT_FLAGS, at: Position, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: i32::from(at.x),
                dy: i32::from(at.y),
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn click(button: Button, down: bool) -> INPUT {
    let (pressed, released, data) = match button {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        Button::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
        Button::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
    };
    mouse(if down { pressed } else { released }, NOWHERE, data)
}

#[cfg(test)]
mod tests {
    // Except for the last one, these only check what would be sent.
    use super::*;

    fn flags(input: &INPUT) -> u32 {
        match input.r#type {
            INPUT_KEYBOARD => unsafe { input.Anonymous.ki.dwFlags.0 },
            _ => unsafe { input.Anonymous.mi.dwFlags.0 },
        }
    }

    /// Runs a check without `Drop` releasing keys for real.
    fn with(check: impl FnOnce(&mut Injector)) {
        let mut injector = Injector::default();
        check(&mut injector);
        std::mem::forget(injector);
    }

    #[test]
    fn a_click_moves_there_first() {
        with(|injector| {
            let at = Position { x: 1000, y: 65535 };
            let inputs = injector.inputs_for(&ToHost::Button {
                button: Button::Left,
                down: true,
                at,
            });
            assert_eq!(inputs.len(), 2);
            let moved = unsafe { inputs[0].Anonymous.mi };
            assert_eq!((moved.dx, moved.dy), (1000, 65535));
            assert_eq!(flags(&inputs[1]), MOUSEEVENTF_LEFTDOWN.0);
        });
    }

    #[test]
    fn releases_exactly_what_is_still_held() {
        with(|injector| {
            let key = |scan_code, down| ToHost::Key {
                scan_code,
                extended: false,
                down,
            };
            injector.inputs_for(&key(0x1D, true));
            injector.inputs_for(&key(0x2E, true));
            injector.inputs_for(&key(0x2E, false));
            injector.inputs_for(&ToHost::Button {
                button: Button::Right,
                down: true,
                at: NOWHERE,
            });
            let released = injector.inputs_for(&ToHost::ReleaseAll);
            assert_eq!(released.len(), 2);
            assert_eq!(unsafe { released[0].Anonymous.ki.wScan }, 0x1D);
            assert_ne!(flags(&released[0]) & KEYEVENTF_KEYUP.0, 0);
            assert_eq!(flags(&released[1]), MOUSEEVENTF_RIGHTUP.0);
            assert!(injector.inputs_for(&ToHost::ReleaseAll).is_empty());
        });
    }

    #[test]
    fn scrolls_both_ways() {
        with(|injector| {
            let inputs = injector.inputs_for(&ToHost::Wheel {
                horizontal: 0,
                vertical: -120,
            });
            assert_eq!(inputs.len(), 1);
            assert_eq!(unsafe { inputs[0].Anonymous.mi.mouseData } as i32, -120);
        });
    }

    /// Nudges the real mouse and taps F24, a key no program listens to:
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn really_moves_the_mouse_and_presses_keys() {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::HiDpi::*;
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        use windows::Win32::UI::WindowsAndMessaging::*;
        let mouse = || {
            let mut at = POINT::default();
            unsafe { GetCursorPos(&mut at).unwrap() };
            (at.x, at.y)
        };
        let soon = || std::thread::sleep(std::time::Duration::from_millis(30));
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let (width, height) =
            unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let before = mouse();
        let mut injector = Injector::default();
        let mut worst = 0;
        for (x, y) in [(0, 0), (32768, 32768), (65535, 65535), (12345, 54321)] {
            injector.move_to(Position { x, y });
            soon();
            let want = |part: u16, length: i32| {
                (f64::from(part) / 65535.0 * f64::from(length - 1)).round() as i32
            };
            let at = mouse();
            let off = (at.0 - want(x, width))
                .abs()
                .max((at.1 - want(y, height)).abs());
            worst = worst.max(off);
        }
        unsafe { SetCursorPos(before.0, before.1).unwrap() };

        let is_down = || unsafe { GetAsyncKeyState(i32::from(VK_F24.0)) } < 0;
        let scan_code = unsafe { MapVirtualKeyW(u32::from(VK_F24.0), MAPVK_VK_TO_VSC) } as u16;
        let key = |down| ToHost::Key {
            scan_code,
            extended: false,
            down,
        };
        injector.apply(&key(true));
        soon();
        let pressed = is_down();
        injector.release_all();
        soon();
        let released = !is_down();
        println!("mouse within {worst} px, key pressed: {pressed}, released: {released}");
        assert!(worst <= 1 && pressed && released);
    }
}
