//! Asks the X server which windows are open.

use std::sync::OnceLock;

use anyhow::Result;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, MapState};

use super::{Atoms, Screen, is_wayland};
use crate::protocol::Position;

/// The desktop number of windows that are on every desktop.
const EVERY_DESKTOP: u32 = u32::MAX;

pub struct Window {
    /// 0 if the program doesn't say.
    pub process: u32,
    /// Its title, and what kind of program it belongs to.
    pub names: Vec<String>,
}

struct Desk {
    screen: Screen,
    atoms: Atoms,
}

fn desk() -> Option<&'static Desk> {
    static DESK: OnceLock<Option<Desk>> = OnceLock::new();
    DESK.get_or_init(|| {
        let screen = Screen::connect().ok()?;
        let atoms = Atoms::new(&screen.server).ok()?.reply().ok()?;
        Some(Desk { screen, atoms })
    })
    .as_ref()
}

/// Wayland tells no program about the windows of others.
pub fn are_known() -> bool {
    !is_wayland()
}

/// All windows except minimised ones and those on other desktops.
pub fn on_screen() -> Vec<Window> {
    let Some(desk) = desk() else {
        return Vec::new();
    };
    let open = desk.open_windows().unwrap_or_default();
    // A window can be gone before it was looked at.
    open.into_iter()
        .filter_map(|window| desk.describe(window).ok())
        .collect()
}

pub fn process_at(at: Position) -> Option<u32> {
    desk()?.process_at(at).ok()?
}

pub fn active_process() -> Option<u32> {
    let desk = desk()?;
    let root = desk.screen.root;
    let active = desk.numbers(root, desk.atoms._NET_ACTIVE_WINDOW).ok()?;
    desk.process(*active.first()?).ok()?
}

impl Desk {
    fn open_windows(&self) -> Result<Vec<u32>> {
        let root = self.screen.root;
        let listed = self.numbers(root, self.atoms._NET_CLIENT_LIST)?;
        if listed.is_empty() {
            // Without a window manager, every window lies directly on the root.
            let all = self.screen.server.query_tree(root)?.reply()?.children;
            return Ok(all.into_iter().filter(|w| self.is_shown(*w)).collect());
        }
        let current = self.numbers(root, self.atoms._NET_CURRENT_DESKTOP)?;
        let is_here = |window: &u32| {
            let state = self.numbers(*window, self.atoms._NET_WM_STATE);
            let hidden = state.is_ok_and(|s| s.contains(&self.atoms._NET_WM_STATE_HIDDEN));
            let desktop = self.numbers(*window, self.atoms._NET_WM_DESKTOP);
            let desktop = desktop.ok().and_then(|d| d.first().copied());
            let elsewhere = desktop.is_some_and(|desktop| {
                desktop != EVERY_DESKTOP && current.first().is_some_and(|c| *c != desktop)
            });
            !hidden && !elsewhere
        };
        Ok(listed.into_iter().filter(is_here).collect())
    }

    fn is_shown(&self, window: u32) -> bool {
        let look = self.screen.server.get_window_attributes(window);
        look.ok()
            .and_then(|look| look.reply().ok())
            .is_some_and(|look| look.map_state == MapState::VIEWABLE)
    }

    fn describe(&self, window: u32) -> Result<Window> {
        let mut title = self.text(window, self.atoms._NET_WM_NAME)?;
        if title.is_empty() {
            title = self.text(window, AtomEnum::WM_NAME.into())?;
        }
        // Two names with a zero after each.
        let class = self.text(window, AtomEnum::WM_CLASS.into())?;
        let mut names = vec![title];
        names.extend(class.split('\0').map(str::to_owned));
        Ok(Window {
            process: self.process(window)?.unwrap_or(0),
            names,
        })
    }

    fn process_at(&self, at: Position) -> Result<Option<u32>> {
        let (x, y) = self.screen.main_monitor()?.pixel(at);
        let (server, root) = (&self.screen.server, self.screen.root);
        let (mut window, mut process) = (root, None);
        // Window managers put a frame around a program's window, so look inside.
        loop {
            let inside = server.translate_coordinates(root, window, x, y)?;
            window = inside.reply()?.child;
            if window == x11rb::NONE {
                return Ok(process);
            }
            process = self.process(window)?.or(process);
        }
    }

    fn process(&self, window: u32) -> Result<Option<u32>> {
        let number = self.numbers(window, self.atoms._NET_WM_PID)?;
        Ok(number.first().copied())
    }

    fn numbers(&self, window: u32, property: Atom) -> Result<Vec<u32>> {
        let any = AtomEnum::ANY;
        let server = &self.screen.server;
        let value = server.get_property(false, window, property, any, 0, 4096)?;
        let value = value.reply()?;
        Ok(value.value32().map(Iterator::collect).unwrap_or_default())
    }

    fn text(&self, window: u32, property: Atom) -> Result<String> {
        let any = AtomEnum::ANY;
        let server = &self.screen.server;
        let value = server.get_property(false, window, property, any, 0, 256)?;
        Ok(String::from_utf8_lossy(&value.reply()?.value).into_owned())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::on_unix::viewer::is_window;

    /// The place of the picture window's inside: left, top, width and height.
    pub fn picture_window() -> (i32, i32, u32, u32) {
        let desk = desk().unwrap();
        let windows = desk.open_windows().unwrap();
        let window = windows
            .into_iter()
            .find(|w| desk.process(*w).unwrap().is_some_and(is_window))
            .expect("the window is open");
        let server = &desk.screen.server;
        let size = server.get_geometry(window).unwrap().reply().unwrap();
        let place = server.translate_coordinates(window, desk.screen.root, 0, 0);
        let place = place.unwrap().reply().unwrap();
        (
            place.dst_x.into(),
            place.dst_y.into(),
            size.width.into(),
            size.height.into(),
        )
    }
}
