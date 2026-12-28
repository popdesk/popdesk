//! What only works on Linux. There, either the X server draws the screen, or a desktop
//! that uses Wayland.

pub mod capture;
pub mod clipboard;
pub mod graphics;
pub mod input;
mod wayland;
pub mod windows;
mod x11;

use anyhow::{Context as _, Result, ensure};
use x11rb::connection::Connection as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::Window;
use x11rb::rust_connection::RustConnection;

use crate::protocol::Position;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        POPDESK,
        UTF8_STRING,
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST,
        _NET_CURRENT_DESKTOP,
        _NET_WM_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        SECRET: b"x-kde-passwordManagerHint",
    }
}

/// The name that others see when this PC calls them.
pub fn computer_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default()
}

/// There, no program may simply look at the screen.
fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland")
}

/// A connection to the X server.
struct Screen {
    server: RustConnection,
    /// The window behind all others. It covers every monitor.
    root: Window,
}

/// The main monitor's place among the others.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Monitor {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

impl Screen {
    fn connect() -> Result<Self> {
        ensure!(!is_wayland(), "this desktop doesn't use the X server");
        let (server, number) = x11rb::connect(None).context("couldn't reach the screen")?;
        let root = server.setup().roots[number].root;
        Ok(Self { server, root })
    }

    fn main_monitor(&self) -> Result<Monitor> {
        let monitors = self
            .server
            .randr_get_monitors(self.root, true)?
            .reply()?
            .monitors;
        let main = monitors.iter().find(|m| m.primary).or(monitors.first());
        let main = main.context("there's no monitor")?;
        Ok(Monitor {
            x: main.x,
            y: main.y,
            width: main.width,
            height: main.height,
        })
    }
}

impl Monitor {
    /// The pixel at a position, counted across all monitors.
    fn pixel(&self, at: Position) -> (i16, i16) {
        let scale = |start: i16, part: u16, length: u16| {
            let last = u32::from(length.saturating_sub(1));
            let pixel = (u32::from(part) * last + 32767) / 65535;
            start.saturating_add(pixel as i16)
        };
        (
            scale(self.x, at.x, self.width),
            scale(self.y, at.y, self.height),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_reach_every_edge() {
        let monitor = Monitor {
            x: 1920,
            y: -10,
            width: 1280,
            height: 1024,
        };
        let pixel = |x, y| monitor.pixel(Position { x, y });
        assert_eq!(pixel(0, 0), (1920, -10));
        assert_eq!(pixel(65535, 65535), (1920 + 1279, 1023 - 10));
        assert_eq!(pixel(32768, 32768), (1920 + 640, 512 - 10));
    }
}
