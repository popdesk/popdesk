//! Messages sent between the two PCs over WebRTC data channels.
//!
//! Mouse movement uses its own channel that never resends: a late position is
//! worthless, and waiting for it would delay everything behind it.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::files::FileMessage;

/// Reliable and ordered: keys, clicks, cursor shapes, timing.
pub const CONTROL_CHANNEL: &str = "control";
/// Unreliable and unordered: mouse positions only.
pub const POINTER_CHANNEL: &str = "pointer";

/// A position on the shared screen, from 0 (left/top) to 65535 (right/bottom).
/// It doesn't depend on either PC's resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Viewer to host, on the control channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToHost {
    /// A physical key, so the host's own keyboard layout applies.
    Key {
        scan_code: u16,
        extended: bool,
        down: bool,
    },
    Button {
        button: Button,
        down: bool,
        at: Position,
    },
    /// 120 units are one notch of the wheel.
    Wheel {
        horizontal: i16,
        vertical: i16,
    },
    /// Sent when the viewer loses focus, so no key stays stuck down.
    ReleaseAll,
    Ping {
        sent_us: u64,
    },
    /// Copied text, in parts. Older versions ignore this.
    Clipboard {
        text: String,
        last: bool,
    },
    /// Older versions ignore this.
    Files(FileMessage),
}

/// Viewer to host, on the pointer channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerMove {
    pub sequence: u32,
    pub to: Position,
}

/// Host to viewer, on the control channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToViewer {
    /// The viewer draws this cursor itself, so it moves without any network delay.
    Cursor {
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        bgra: Vec<u8>,
    },
    CursorHidden,
    Pong {
        sent_us: u64,
    },
    /// Copied text, in parts. Older versions ignore this.
    Clipboard {
        text: String,
        last: bool,
    },
    /// What the viewer may do right now. Older versions ignore this.
    Allowed {
        /// Use the mouse and keyboard.
        control: bool,
        /// See the screen. Not while something private is open.
        picture: bool,
    },
    /// Older versions ignore this.
    Files(FileMessage),
}

pub fn encode(message: &impl Serialize) -> Vec<u8> {
    postcard::to_allocvec(message).expect("these message types always encode")
}

/// Returns `None` for anything malformed. The other PC isn't trusted.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    postcard::from_bytes(bytes).ok()
}

/// Drops mouse positions that arrive after a newer one.
#[derive(Default)]
pub struct NewestOnly {
    last: Option<u32>,
}

impl NewestOnly {
    pub fn accept(&mut self, sequence: u32) -> bool {
        // Wrapping comparison, so it keeps working after the counter overflows.
        let newer = self
            .last
            .is_none_or(|last| (sequence.wrapping_sub(last) as i32) > 0);
        if newer {
            self.last = Some(sequence);
        }
        newer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_a_round_trip() {
        let at = Position { x: 0, y: 65535 };
        for message in [
            ToHost::Key {
                scan_code: 0x1D,
                extended: true,
                down: false,
            },
            ToHost::Button {
                button: Button::Forward,
                down: true,
                at,
            },
            ToHost::Wheel {
                horizontal: -120,
                vertical: i16::MIN,
            },
            ToHost::ReleaseAll,
            ToHost::Ping { sent_us: u64::MAX },
        ] {
            assert_eq!(decode(&encode(&message)), Some(message));
        }
    }

    #[test]
    fn mouse_moves_stay_tiny() {
        let to = Position { x: 65535, y: 65535 };
        assert!(
            encode(&PointerMove {
                sequence: u32::MAX,
                to
            })
            .len()
                <= 11
        );
    }

    #[test]
    fn malformed_messages_are_dropped() {
        assert_eq!(decode::<ToHost>(&[]), None);
        assert_eq!(decode::<ToHost>(&[200, 1, 2]), None);
        assert_eq!(
            decode::<ToViewer>(&[0, 1, 1, 0, 0, 255, 255, 255, 127]),
            None
        );
    }

    #[test]
    fn late_mouse_positions_are_dropped() {
        let mut newest = NewestOnly::default();
        assert!(newest.accept(5));
        assert!(!newest.accept(4));
        assert!(!newest.accept(5));
        assert!(newest.accept(9));
        let mut newest = NewestOnly {
            last: Some(u32::MAX),
        };
        assert!(newest.accept(0), "the counter wraps");
    }
}
