//! Shows and controls a Wayland desktop. There, only the desktop itself sees the screen.
//! It asks the person in front of it, and then sends popdesk the picture.

mod frames;
mod session;

use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context as _, Result};

pub use frames::Pixels;
use session::Session;

use crate::on_unix::input::Act;
use crate::on_unix::video::capture::Update;

/// The desktop may still need the permission a moment after the picture is gone, such
/// as when the resolution changes. Asking the person again would be annoying.
const KEEP_FOR: Duration = Duration::from_secs(2);

pub struct Source {
    session: Arc<Session>,
    size: (usize, usize),
}

impl Source {
    /// Waits for the person's answer, if the desktop has to ask.
    pub fn new() -> Result<(Self, Pixels, (usize, usize))> {
        let session = Session::open()?;
        let size = session.frames.start_over()?;
        let pixels = Pixels::of(&session.frames);
        Ok((Self { session, size }, pixels, size))
    }

    pub fn next(&mut self, timeout_ms: u32) -> Result<Update> {
        let timeout = Duration::from_millis(timeout_ms.into());
        self.session.frames.next(self.size, timeout)
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let session = self.session.clone();
        std::thread::spawn(move || {
            std::thread::sleep(KEEP_FOR);
            drop(session);
        });
    }
}

pub struct Input(Weak<Session>);

impl Input {
    pub fn new() -> Result<Self> {
        let session = Session::current().context("the desktop hasn't allowed it yet")?;
        Ok(Self(Arc::downgrade(&session)))
    }

    pub fn send(&mut self, acts: &[Act]) -> Result<()> {
        let session = self
            .0
            .upgrade()
            .context("the screen isn't shared anymore")?;
        session.act(acts)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// Types into whatever is open, so only for a PC that nobody is using.
    #[test]
    #[ignore = "needs a Wayland desktop with a terminal in front"]
    fn soon_sees_what_was_typed() {
        const SPACE: u32 = 57;
        let (mut source, _pixels, size) = Source::new().unwrap();
        let mut input = Input::new().unwrap();
        let mut waits = Vec::new();
        for _ in 0..30 {
            while source.next(150).unwrap().picture {}
            let typed = Instant::now();
            for down in [true, false] {
                let (code, again) = (SPACE, false);
                input.send(&[Act::Key { code, down, again }]).unwrap();
            }
            while !source.next(1000).unwrap().picture {
                assert!(typed.elapsed().as_secs() < 5, "nothing changed");
            }
            waits.push(typed.elapsed());
        }
        waits.sort();
        println!(
            "{size:?}: seen after {:?}, at most {:?}",
            waits[15], waits[29]
        );
    }
}
