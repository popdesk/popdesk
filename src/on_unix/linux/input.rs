//! Moves the mouse and presses keys, whichever system draws the screen.

use anyhow::Result;

use super::{is_wayland, wayland, x11};
use crate::on_unix::input::Act;

/// Units in one notch of the wheel.
const NOTCH: i32 = 120;

pub enum Input {
    X11(Box<x11::input::Input>),
    Wayland(wayland::Input),
}

impl Input {
    pub fn new() -> Result<Self> {
        Ok(if is_wayland() {
            Self::Wayland(wayland::Input::new()?)
        } else {
            Self::X11(Box::new(x11::input::Input::new()?))
        })
    }

    pub fn send(&mut self, acts: &[Act]) -> Result<()> {
        match self {
            Self::X11(input) => input.send(acts),
            Self::Wayland(input) => input.send(acts),
        }
    }
}

/// Adds up small amounts and returns the whole notches.
pub fn notches(scrolled: &mut i32, amount: i16) -> i32 {
    let amount = i32::from(amount);
    // Turning around starts from zero again.
    if scrolled.signum() * amount.signum() < 0 {
        *scrolled = 0;
    }
    *scrolled += amount;
    let whole = *scrolled / NOTCH;
    *scrolled %= NOTCH;
    whole
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_amounts_add_up_to_notches() {
        let mut scrolled = 0;
        let mut turn = |amount| notches(&mut scrolled, amount);
        assert_eq!([turn(50), turn(50), turn(50)], [0, 0, 1]);
        assert_eq!(turn(240), 2);
        assert_eq!([turn(-120), turn(-119), turn(-1)], [-1, 0, -1]);
    }
}
