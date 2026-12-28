//! Moves the mouse and presses keys the way macOS wants it: every event says itself
//! which modifier keys are held and whether it's a double click.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use objc2_application_services::AXIsProcessTrusted;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGScrollEventUnit,
};

use super::{main_monitor, point};
use crate::on_unix::input::Act;
use crate::protocol::Button;

const LOOK_AGAIN_AFTER: Duration = Duration::from_secs(1);
const DOUBLE_CLICK_WITHIN: Duration = Duration::from_millis(500);
/// The mouse may slip this many points between the clicks.
const DOUBLE_CLICK_AREA: f64 = 4.;
/// One notch of the wheel is 120 units, and scrolls 60 points.
const UNITS_PER_POINT: i32 = 2;

const CAPS_LOCK: u32 = 0x39;
/// The keys that change what others do, from HIToolbox/Events.h.
const MODIFIERS: [(u32, CGEventFlags); 8] = [
    (0x38, CGEventFlags::MaskShift),
    (0x3C, CGEventFlags::MaskShift),
    (0x3B, CGEventFlags::MaskControl),
    (0x3E, CGEventFlags::MaskControl),
    (0x3A, CGEventFlags::MaskAlternate),
    (0x3D, CGEventFlags::MaskAlternate),
    (0x37, CGEventFlags::MaskCommand),
    (0x36, CGEventFlags::MaskCommand),
];

pub struct Input {
    source: CFRetained<CGEventSource>,
    monitor: CGRect,
    looked: Instant,
    mouse: CGPoint,
    held: Held,
    clicks: Clicks,
    /// Scrolling that doesn't fill a whole point yet.
    scrolled: (i32, i32),
}

// Any thread may use an event source, as long as it's one at a time.
unsafe impl Send for Input {}

/// What is held down now.
#[derive(Default)]
struct Held {
    modifiers: Vec<u32>,
    caps_lock: bool,
    buttons: Vec<Button>,
}

impl Input {
    pub fn new() -> Result<Self> {
        ensure!(
            unsafe { AXIsProcessTrusted() },
            "macOS doesn't let popdesk use the mouse and keyboard yet"
        );
        let state = CGEventSourceStateID::HIDSystemState;
        let source = CGEventSource::new(state).context("couldn't reach the mouse and keyboard")?;
        // Otherwise, the person here can't move the mouse for a moment after each event.
        CGEventSource::set_local_events_suppression_interval(Some(&source), 0.);
        let caps_lock = CGEventSource::flags_state(state).contains(CGEventFlags::MaskAlphaShift);
        let now = CGEvent::new(None);
        Ok(Self {
            source,
            monitor: main_monitor(),
            looked: Instant::now(),
            mouse: CGEvent::location(now.as_deref()),
            held: Held {
                caps_lock,
                ..Held::default()
            },
            clicks: Clicks::default(),
            scrolled: (0, 0),
        })
    }

    pub fn send(&mut self, acts: &[Act]) -> Result<()> {
        // The resolution can change at any time.
        if self.looked.elapsed() > LOOK_AGAIN_AFTER {
            self.monitor = main_monitor();
            self.looked = Instant::now();
        }
        for act in acts {
            match *act {
                Act::Move(to) => {
                    self.mouse = point(self.monitor, to);
                    let (kind, button) = self.held.moving();
                    self.mouse_event(kind, button, self.clicks.count)?;
                }
                Act::Key { code, down, again } => self.key(code, down, again)?,
                Act::Button { button, down } => {
                    self.held.buttons.retain(|held| *held != button);
                    if down {
                        self.held.buttons.push(button);
                        self.clicks
                            .add(button, (self.mouse.x, self.mouse.y), Instant::now());
                    }
                    let (pressed, released, _, number) = kinds(button);
                    let kind = if down { pressed } else { released };
                    self.mouse_event(kind, number, self.clicks.count)?;
                }
                Act::Wheel {
                    horizontal,
                    vertical,
                } => {
                    let (right, up) = &mut self.scrolled;
                    let (right, up) = (points(right, horizontal), points(up, vertical));
                    if (right, up) != (0, 0) {
                        // To macOS, left is positive.
                        let event = CGEvent::new_scroll_wheel_event2(
                            Some(&self.source),
                            CGScrollEventUnit::Pixel,
                            2,
                            up,
                            -right,
                            0,
                        );
                        self.post(event, CGEventFlags::empty())?;
                    }
                }
            }
        }
        Ok(())
    }

    fn key(&mut self, code: u32, down: bool, again: bool) -> Result<()> {
        if code == CAPS_LOCK {
            // Its light doesn't follow, but the letters do.
            self.held.caps_lock ^= down && !again;
            return Ok(());
        }
        if MODIFIERS.iter().any(|(modifier, _)| *modifier == code) {
            self.held.modifiers.retain(|held| *held != code);
            if down {
                self.held.modifiers.push(code);
            }
        }
        let code = u16::try_from(code).context("no such key")?;
        let event = CGEvent::new_keyboard_event(Some(&self.source), code, down);
        if again {
            let field = CGEventField::KeyboardEventAutorepeat;
            CGEvent::set_integer_value_field(event.as_deref(), field, 1);
        }
        // Arrows and function keys come with flags of their own.
        let own = CGEvent::flags(event.as_deref())
            & (CGEventFlags::MaskSecondaryFn | CGEventFlags::MaskNumericPad);
        self.post(event, own)
    }

    fn mouse_event(&self, kind: CGEventType, button: u32, clicks: i64) -> Result<()> {
        let button = CGMouseButton(button);
        let event = CGEvent::new_mouse_event(Some(&self.source), kind, self.mouse, button);
        let clicks = if kind == CGEventType::MouseMoved {
            0
        } else {
            clicks
        };
        let field = CGEventField::MouseEventClickState;
        CGEvent::set_integer_value_field(event.as_deref(), field, clicks);
        self.post(event, CGEventFlags::empty())
    }

    fn post(&self, event: Option<CFRetained<CGEvent>>, own: CGEventFlags) -> Result<()> {
        let event = event.context("couldn't use the mouse and keyboard")?;
        CGEvent::set_flags(Some(&event), self.held.flags() | own);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        Ok(())
    }
}

impl Held {
    fn flags(&self) -> CGEventFlags {
        let mut flags = CGEventFlags::empty();
        for (code, flag) in MODIFIERS {
            if self.modifiers.contains(&code) {
                flags |= flag;
            }
        }
        flags.set(CGEventFlags::MaskAlphaShift, self.caps_lock);
        flags
    }

    /// The kind of event when the mouse moves now.
    fn moving(&self) -> (CGEventType, u32) {
        self.buttons
            .first()
            .map_or((CGEventType::MouseMoved, 0), |button| {
                let (_, _, dragged, number) = kinds(*button);
                (dragged, number)
            })
    }
}

/// The events for pressing, releasing and dragging, and the button's number.
fn kinds(button: Button) -> (CGEventType, CGEventType, CGEventType, u32) {
    let other = |number| {
        (
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGEventType::OtherMouseDragged,
            number,
        )
    };
    match button {
        Button::Left => (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGEventType::LeftMouseDragged,
            0,
        ),
        Button::Right => (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGEventType::RightMouseDragged,
            1,
        ),
        Button::Middle => other(2),
        Button::Back => other(3),
        Button::Forward => other(4),
    }
}

/// Counts double and triple clicks, because macOS leaves that to us.
#[derive(Default)]
struct Clicks {
    count: i64,
    last: Option<(Button, (f64, f64), Instant)>,
}

impl Clicks {
    fn add(&mut self, button: Button, at: (f64, f64), now: Instant) {
        let follows = self.last.is_some_and(|(last, place, time)| {
            last == button
                && now.duration_since(time) <= DOUBLE_CLICK_WITHIN
                && (place.0 - at.0).abs() <= DOUBLE_CLICK_AREA
                && (place.1 - at.1).abs() <= DOUBLE_CLICK_AREA
        });
        self.count = if follows { self.count + 1 } else { 1 };
        self.last = Some((button, at, now));
    }
}

/// Adds up small amounts and returns the whole points.
fn points(scrolled: &mut i32, amount: i16) -> i32 {
    *scrolled += i32::from(amount);
    let whole = *scrolled / UNITS_PER_POINT;
    *scrolled %= UNITS_PER_POINT;
    whole
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::on_unix::input::Injector;
    use crate::protocol::{Position, ToHost};

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn counts_clicks_that_belong_together() {
        let (mut clicks, start) = (Clicks::default(), Instant::now());
        let mut click = |button, x, ms: u32| {
            clicks.add(button, (x, 5.), start + ms * MS);
            clicks.count
        };
        assert_eq!(click(Button::Left, 10., 0), 1);
        assert_eq!(click(Button::Left, 12., 200), 2);
        assert_eq!(click(Button::Left, 12., 400), 3);
        assert_eq!(click(Button::Left, 40., 500), 1, "somewhere else");
        assert_eq!(click(Button::Right, 40., 600), 1, "another button");
        assert_eq!(click(Button::Right, 40., 1200), 1, "too late");
    }

    #[test]
    fn small_amounts_add_up_to_points() {
        let mut scrolled = 0;
        let mut turn = |amount| points(&mut scrolled, amount);
        assert_eq!([turn(120), turn(-120)], [60, -60]);
        assert_eq!([turn(1), turn(1), turn(-3)], [0, 1, -1]);
    }

    #[test]
    fn dragging_and_modifiers_are_part_of_every_event() {
        let mut held = Held::default();
        assert_eq!(held.moving(), (CGEventType::MouseMoved, 0));
        held.buttons.push(Button::Middle);
        assert_eq!(held.moving(), (CGEventType::OtherMouseDragged, 2));
        held.modifiers.extend([0x37, 0x3C]);
        let expected = CGEventFlags::MaskCommand | CGEventFlags::MaskShift;
        assert_eq!(held.flags(), expected);
    }

    /// Moves the real mouse and taps F20, a key no program listens to:
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs a screen"]
    fn really_moves_the_mouse_and_presses_keys() {
        let monitor = main_monitor();
        let mut injector = Injector::default();
        for (x, y) in [(0, 0), (32768, 32768), (65535, 65535), (12345, 54321)] {
            let to = Position { x, y };
            injector.move_to(to);
            std::thread::sleep(50 * MS);
            let mouse = CGEvent::location(CGEvent::new(None).as_deref());
            let wanted = point(monitor, to);
            let apart = (mouse.x - wanted.x).abs().max((mouse.y - wanted.y).abs());
            assert!(apart <= 1., "{mouse:?} instead of {wanted:?}");
        }
        let is_down = || CGEventSource::key_state(CGEventSourceStateID::HIDSystemState, 0x5A);
        injector.apply(&ToHost::Key {
            scan_code: 0x6B,
            extended: false,
            down: true,
        });
        std::thread::sleep(50 * MS);
        assert!(is_down());
        injector.release_all();
        std::thread::sleep(50 * MS);
        assert!(!is_down());
    }
}
