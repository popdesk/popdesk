//! What the app and its picture window tell each other, through pipes.

use std::io::{self, Read, Write};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::protocol::{PointerMove, ToHost, ToViewer, decode, encode};

const VIDEO: u8 = 0;
const VIDEO_AFTER_A_GAP: u8 = 1;
const CURSOR: u8 = 2;
const TITLE: u8 = 3;
const EVENT: u8 = 4;
/// Far more than any frame needs.
const MAX_LENGTH: u32 = 64 << 20;

#[derive(Debug, Clone, PartialEq)]
pub enum ToWindow {
    Video { data: Arc<[u8]>, intact: bool },
    Cursor(ToViewer),
    Title(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FromWindow {
    Input(ToHost),
    Pointer(PointerMove),
    KeyframeNeeded,
    /// File names can be any bytes here, not just text.
    Dropped(Vec<Vec<u8>>),
    Closed(Option<String>),
}

impl ToWindow {
    pub fn write(&self, to: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Video { data, intact: true } => write(to, VIDEO, data),
            Self::Video { data, .. } => write(to, VIDEO_AFTER_A_GAP, data),
            Self::Cursor(cursor) => write(to, CURSOR, &encode(cursor)),
            Self::Title(title) => write(to, TITLE, title.as_bytes()),
        }
    }

    pub fn read(from: &mut impl Read) -> io::Result<Self> {
        let (kind, content) = read(from)?;
        Ok(match kind {
            VIDEO | VIDEO_AFTER_A_GAP => Self::Video {
                data: content.into(),
                intact: kind == VIDEO,
            },
            CURSOR => Self::Cursor(decode(&content).ok_or(io::ErrorKind::InvalidData)?),
            TITLE => Self::Title(String::from_utf8_lossy(&content).into_owned()),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        })
    }
}

impl FromWindow {
    pub fn write(&self, to: &mut impl Write) -> io::Result<()> {
        write(to, EVENT, &encode(self))
    }

    pub fn read(from: &mut impl Read) -> io::Result<Self> {
        let (_, content) = read(from)?;
        decode(&content).ok_or(io::ErrorKind::InvalidData.into())
    }
}

fn write(to: &mut impl Write, kind: u8, content: &[u8]) -> io::Result<()> {
    let mut start = [kind; 5];
    start[1..].copy_from_slice(&(content.len() as u32).to_le_bytes());
    if content.len() < 4096 {
        // In one go, so the other side wakes up only once.
        to.write_all(&[&start, content].concat())?;
    } else {
        to.write_all(&start)?;
        to.write_all(content)?;
    }
    to.flush()
}

fn read(from: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut start = [0; 5];
    from.read_exact(&mut start)?;
    let [kind, length @ ..] = start;
    let length = u32::from_le_bytes(length);
    if length > MAX_LENGTH {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut content = vec![0; length as usize];
    from.read_exact(&mut content)?;
    Ok((kind, content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_arrives_as_it_was() {
        let video = |length, intact| ToWindow::Video {
            data: vec![7; length].into(),
            intact,
        };
        let messages = [
            video(10, true),
            video(100_000, false),
            ToWindow::Cursor(ToViewer::CursorHidden),
            ToWindow::Title("Bank \u{0986}".into()),
            video(0, true),
        ];
        let mut pipe = Vec::new();
        for message in &messages {
            message.write(&mut pipe).unwrap();
        }
        let mut rest = &pipe[..];
        for message in &messages {
            assert_eq!(ToWindow::read(&mut rest).unwrap(), *message);
        }
        assert!(ToWindow::read(&mut rest).is_err(), "the pipe is closed");

        let event = FromWindow::Dropped(vec![vec![0xFF, 1], Vec::new()]);
        let mut pipe = Vec::new();
        event.write(&mut pipe).unwrap();
        assert_eq!(FromWindow::read(&mut &pipe[..]).unwrap(), event);
        assert!(FromWindow::read(&mut &[4, 255, 255, 255, 255][..]).is_err());
    }
}
