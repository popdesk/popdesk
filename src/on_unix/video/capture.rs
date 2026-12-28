//! Copies the main screen as it changes.

use super::I420;
pub use crate::on_unix::system::capture::{Capture, Pixels};
use crate::protocol::ToViewer;

/// Something that can be encoded.
pub enum Picture {
    Screen(Pixels),
    /// Blue, green and red.
    Plain {
        size: (u32, u32),
        colour: [u8; 3],
    },
}

impl Picture {
    /// The colour of a plain picture, and nothing for the screen.
    pub fn colour(&self) -> Option<[u8; 3]> {
        match self {
            Self::Screen(_) => None,
            Self::Plain { colour, .. } => Some(*colour),
        }
    }

    /// Copies what's different since the last copy, or everything if `target` holds
    /// something else. Returns how much that is, from 0 to 1.
    pub fn copy_to(&self, target: &mut I420, everything: bool) -> f64 {
        match self {
            Self::Screen(pixels) => pixels.copy_to(target, everything),
            Self::Plain { size, colour } if everything => {
                target.fill(*size, *colour);
                1.
            }
            Self::Plain { .. } => 0.,
        }
    }
}

#[derive(Default)]
pub struct Update {
    /// `picture` has changed.
    pub picture: bool,
    pub cursor: Option<ToViewer>,
}

/// The system ended the capture. This is normal when the resolution changes. Start
/// a new one.
#[derive(Debug, thiserror::Error)]
#[error("screen capture was interrupted")]
pub struct Interrupted;

/// The colours in `bgra` come darkened by how see-through they are.
pub fn cursor_message(size: (u16, u16), hotspot: (u16, u16), mut bgra: Vec<u8>) -> ToViewer {
    // Programs hide the cursor by showing an empty one.
    if bgra.iter().skip(3).step_by(4).all(|alpha| *alpha == 0) {
        return ToViewer::CursorHidden;
    }
    for [blue, green, red, alpha] in bgra.as_chunks_mut::<4>().0 {
        for part in [blue, green, red] {
            *part = match *alpha {
                0 => 0,
                alpha => (u32::from(*part) * 255 / u32::from(alpha)).min(255) as u8,
            };
        }
    }
    ToViewer::Cursor {
        width: size.0,
        height: size.1,
        hotspot_x: hotspot.0,
        hotspot_y: hotspot.1,
        bgra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_get_their_full_colours_back() {
        let half_red = [0, 0, 100, 128];
        let ToViewer::Cursor { bgra, .. } =
            cursor_message((1, 2), (0, 0), [half_red, [0; 4]].concat())
        else {
            panic!("it isn't hidden");
        };
        assert_eq!(bgra, [0, 0, 199, 128, 0, 0, 0, 0]);
        let empty = cursor_message((1, 1), (0, 0), vec![0; 4]);
        assert!(matches!(empty, ToViewer::CursorHidden));
    }
}
