//! Copies the main screen, whichever system draws it.

use anyhow::Result;

use super::{is_wayland, wayland, x11};
use crate::on_unix::video::I420;
use crate::on_unix::video::capture::{Picture, Update};
use crate::on_unix::video::gpu::Gpu;

pub struct Capture {
    pub gpu: Gpu,
    /// Rounded down to even numbers, because video encoders need that.
    pub size: (u32, u32),
    /// The latest picture of the screen, without the mouse cursor.
    pub picture: Picture,
    source: Source,
}

enum Source {
    X11(Box<x11::capture::Source>),
    Wayland(wayland::Source),
}

pub enum Pixels {
    X11(x11::capture::Pixels),
    Wayland(wayland::Pixels),
}

impl Capture {
    pub fn new() -> Result<Self> {
        let (source, pixels, size) = if is_wayland() {
            let (source, pixels, size) = wayland::Source::new()?;
            (Source::Wayland(source), Pixels::Wayland(pixels), size)
        } else {
            let (source, pixels, size) = x11::capture::Source::new()?;
            (Source::X11(Box::new(source)), Pixels::X11(pixels), size)
        };
        Ok(Self {
            gpu: Gpu,
            size: (size.0 as u32 & !1, size.1 as u32 & !1),
            picture: Picture::Screen(pixels),
            source,
        })
    }

    /// Waits up to `timeout_ms` for something on the screen to change.
    pub fn next(&mut self, timeout_ms: u32) -> Result<Update> {
        match (&mut self.source, &self.picture) {
            (Source::X11(source), Picture::Screen(Pixels::X11(pixels))) => {
                source.next(pixels, timeout_ms)
            }
            (Source::Wayland(source), _) => source.next(timeout_ms),
            _ => unreachable!("they are made together"),
        }
    }
}

impl Pixels {
    pub fn copy_to(&self, target: &mut I420, everything: bool) -> f64 {
        match self {
            Self::X11(pixels) => pixels.copy_to(target, everything),
            Self::Wayland(pixels) => pixels.copy_to(target, everything),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The main screen's pixels: blue, green, red and an unused one.
    pub fn screen_pixels() -> (Vec<u8>, (usize, usize)) {
        let mut capture = Capture::new().unwrap();
        capture.next(1000).unwrap();
        match &capture.picture {
            Picture::Screen(Pixels::X11(pixels)) => pixels.to_vec(),
            Picture::Screen(Pixels::Wayland(pixels)) => pixels.to_vec(),
            Picture::Plain { .. } => unreachable!(),
        }
    }

    #[test]
    #[ignore = "needs a screen"]
    fn starts_with_the_whole_picture_and_the_cursor() {
        let mut capture = Capture::new().unwrap();
        let first = capture.next(1000).unwrap();
        assert!(first.picture && first.cursor.is_some());
        let mut copy = I420::default();
        assert_eq!(capture.picture.copy_to(&mut copy, true), 1.);
    }
}
