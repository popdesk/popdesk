//! What only works on macOS.

pub mod capture;
pub mod clipboard;
mod cursor;
pub mod input;
pub mod windows;

use std::process::Command;

use objc2_application_services::{AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt};
use objc2_core_foundation::{CFBoolean, CFDictionary, CGPoint, CGRect};
use objc2_core_graphics::{
    CGDisplayBounds, CGMainDisplayID, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess,
};

use crate::protocol::Position;

/// The name that others see when this PC calls them.
pub fn computer_name() -> String {
    Command::new("scutil")
        .args(["--get", "ComputerName"])
        .output()
        .map(|answer| String::from_utf8_lossy(&answer.stdout).into_owned())
        .unwrap_or_default()
}

/// macOS lets nobody see the screen or press keys without the user's permission. It
/// only counts after popdesk was opened again, so ask before the first call.
pub fn ask_for_permissions() {
    if !CGPreflightScreenCaptureAccess() {
        CGRequestScreenCaptureAccess();
    }
    // Asks if it's needed.
    let ask = unsafe { kAXTrustedCheckOptionPrompt };
    let options = CFDictionary::from_slices(&[ask], &[CFBoolean::new(true)]);
    unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) };
}

/// The place of the monitor with the menu bar, in points.
fn main_monitor() -> CGRect {
    CGDisplayBounds(CGMainDisplayID())
}

fn point(monitor: CGRect, at: Position) -> CGPoint {
    let scale = |start: f64, part: u16, length: f64| {
        start + (f64::from(part) * (length - 1.).max(0.) / 65535.).round()
    };
    CGPoint {
        x: scale(monitor.origin.x, at.x, monitor.size.width),
        y: scale(monitor.origin.y, at.y, monitor.size.height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::CGSize;

    #[test]
    fn positions_reach_every_edge() {
        let monitor = CGRect::new(CGPoint::new(100., -10.), CGSize::new(1280., 800.));
        let at = |x, y| {
            let point = point(monitor, Position { x, y });
            (point.x, point.y)
        };
        assert_eq!(at(0, 0), (100., -10.));
        assert_eq!(at(65535, 65535), (1379., 789.));
        assert_eq!(at(32768, 32768), (740., 390.));
    }

    #[test]
    fn this_computer_has_a_name() {
        assert!(!computer_name().is_empty());
    }
}
