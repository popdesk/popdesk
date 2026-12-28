//! Between the keys' numbers on this system and the ones that popdesk sends, which
//! are those of a PC keyboard ("scan code set 1"). Extended keys start with E0.

use winit::keyboard::KeyCode;
use winit::platform::scancode::PhysicalKeyExtScancode;

/// This system's own number for a key.
pub fn to_system(scan_code: u16, extended: bool) -> Option<u32> {
    // Windows reports the right Shift key both ways.
    let extended = extended && scan_code != 0x36;
    KEYS.iter()
        .find(|(_, code, e)| (*code, *e) == (scan_code, extended))
        .and_then(|(key, ..)| key.to_scancode())
}

pub fn to_wire(key: KeyCode) -> Option<(u16, bool)> {
    KEYS.iter()
        .find(|(k, ..)| *k == key)
        .map(|(_, code, extended)| (*code, *extended))
}

/// On a Mac, Command does what Ctrl does elsewhere, so these two swap places. Copy
/// is then the same key press on both sides. Two Macs both swap, which cancels out.
#[cfg(target_os = "macos")]
const CONTROL_AND_SUPER: [(KeyCode, u16, bool); 4] = [
    (KeyCode::SuperLeft, 0x1D, false),
    (KeyCode::SuperRight, 0x1D, true),
    (KeyCode::ControlLeft, 0x5B, true),
    (KeyCode::ControlRight, 0x5C, true),
];
#[cfg(not(target_os = "macos"))]
const CONTROL_AND_SUPER: [(KeyCode, u16, bool); 4] = [
    (KeyCode::ControlLeft, 0x1D, false),
    (KeyCode::ControlRight, 0x1D, true),
    (KeyCode::SuperLeft, 0x5B, true),
    (KeyCode::SuperRight, 0x5C, true),
];

const KEYS: &[(KeyCode, u16, bool)] = &[
    CONTROL_AND_SUPER[0],
    CONTROL_AND_SUPER[1],
    CONTROL_AND_SUPER[2],
    CONTROL_AND_SUPER[3],
    (KeyCode::Escape, 0x01, false),
    (KeyCode::Digit1, 0x02, false),
    (KeyCode::Digit2, 0x03, false),
    (KeyCode::Digit3, 0x04, false),
    (KeyCode::Digit4, 0x05, false),
    (KeyCode::Digit5, 0x06, false),
    (KeyCode::Digit6, 0x07, false),
    (KeyCode::Digit7, 0x08, false),
    (KeyCode::Digit8, 0x09, false),
    (KeyCode::Digit9, 0x0A, false),
    (KeyCode::Digit0, 0x0B, false),
    (KeyCode::Minus, 0x0C, false),
    (KeyCode::Equal, 0x0D, false),
    (KeyCode::Backspace, 0x0E, false),
    (KeyCode::Tab, 0x0F, false),
    (KeyCode::KeyQ, 0x10, false),
    (KeyCode::KeyW, 0x11, false),
    (KeyCode::KeyE, 0x12, false),
    (KeyCode::KeyR, 0x13, false),
    (KeyCode::KeyT, 0x14, false),
    (KeyCode::KeyY, 0x15, false),
    (KeyCode::KeyU, 0x16, false),
    (KeyCode::KeyI, 0x17, false),
    (KeyCode::KeyO, 0x18, false),
    (KeyCode::KeyP, 0x19, false),
    (KeyCode::BracketLeft, 0x1A, false),
    (KeyCode::BracketRight, 0x1B, false),
    (KeyCode::Enter, 0x1C, false),
    (KeyCode::KeyA, 0x1E, false),
    (KeyCode::KeyS, 0x1F, false),
    (KeyCode::KeyD, 0x20, false),
    (KeyCode::KeyF, 0x21, false),
    (KeyCode::KeyG, 0x22, false),
    (KeyCode::KeyH, 0x23, false),
    (KeyCode::KeyJ, 0x24, false),
    (KeyCode::KeyK, 0x25, false),
    (KeyCode::KeyL, 0x26, false),
    (KeyCode::Semicolon, 0x27, false),
    (KeyCode::Quote, 0x28, false),
    (KeyCode::Backquote, 0x29, false),
    (KeyCode::ShiftLeft, 0x2A, false),
    (KeyCode::Backslash, 0x2B, false),
    (KeyCode::KeyZ, 0x2C, false),
    (KeyCode::KeyX, 0x2D, false),
    (KeyCode::KeyC, 0x2E, false),
    (KeyCode::KeyV, 0x2F, false),
    (KeyCode::KeyB, 0x30, false),
    (KeyCode::KeyN, 0x31, false),
    (KeyCode::KeyM, 0x32, false),
    (KeyCode::Comma, 0x33, false),
    (KeyCode::Period, 0x34, false),
    (KeyCode::Slash, 0x35, false),
    (KeyCode::ShiftRight, 0x36, false),
    (KeyCode::NumpadMultiply, 0x37, false),
    (KeyCode::AltLeft, 0x38, false),
    (KeyCode::Space, 0x39, false),
    (KeyCode::CapsLock, 0x3A, false),
    (KeyCode::F1, 0x3B, false),
    (KeyCode::F2, 0x3C, false),
    (KeyCode::F3, 0x3D, false),
    (KeyCode::F4, 0x3E, false),
    (KeyCode::F5, 0x3F, false),
    (KeyCode::F6, 0x40, false),
    (KeyCode::F7, 0x41, false),
    (KeyCode::F8, 0x42, false),
    (KeyCode::F9, 0x43, false),
    (KeyCode::F10, 0x44, false),
    (KeyCode::Pause, 0x45, false),
    (KeyCode::ScrollLock, 0x46, false),
    (KeyCode::Numpad7, 0x47, false),
    (KeyCode::Numpad8, 0x48, false),
    (KeyCode::Numpad9, 0x49, false),
    (KeyCode::NumpadSubtract, 0x4A, false),
    (KeyCode::Numpad4, 0x4B, false),
    (KeyCode::Numpad5, 0x4C, false),
    (KeyCode::Numpad6, 0x4D, false),
    (KeyCode::NumpadAdd, 0x4E, false),
    (KeyCode::Numpad1, 0x4F, false),
    (KeyCode::Numpad2, 0x50, false),
    (KeyCode::Numpad3, 0x51, false),
    (KeyCode::Numpad0, 0x52, false),
    (KeyCode::NumpadDecimal, 0x53, false),
    (KeyCode::IntlBackslash, 0x56, false),
    (KeyCode::F11, 0x57, false),
    (KeyCode::F12, 0x58, false),
    (KeyCode::NumpadEqual, 0x59, false),
    (KeyCode::F13, 0x64, false),
    (KeyCode::F14, 0x65, false),
    (KeyCode::F15, 0x66, false),
    (KeyCode::F16, 0x67, false),
    (KeyCode::F17, 0x68, false),
    (KeyCode::F18, 0x69, false),
    (KeyCode::F19, 0x6A, false),
    (KeyCode::F20, 0x6B, false),
    (KeyCode::F21, 0x6C, false),
    (KeyCode::F22, 0x6D, false),
    (KeyCode::F23, 0x6E, false),
    (KeyCode::KanaMode, 0x70, false),
    (KeyCode::IntlRo, 0x73, false),
    (KeyCode::F24, 0x76, false),
    (KeyCode::Convert, 0x79, false),
    (KeyCode::NonConvert, 0x7B, false),
    (KeyCode::IntlYen, 0x7D, false),
    (KeyCode::MediaTrackPrevious, 0x10, true),
    (KeyCode::MediaTrackNext, 0x19, true),
    (KeyCode::NumpadEnter, 0x1C, true),
    (KeyCode::AudioVolumeMute, 0x20, true),
    (KeyCode::MediaPlayPause, 0x22, true),
    (KeyCode::MediaStop, 0x24, true),
    (KeyCode::AudioVolumeDown, 0x2E, true),
    (KeyCode::AudioVolumeUp, 0x30, true),
    (KeyCode::NumpadDivide, 0x35, true),
    (KeyCode::PrintScreen, 0x37, true),
    (KeyCode::AltRight, 0x38, true),
    (KeyCode::NumLock, 0x45, true),
    (KeyCode::Home, 0x47, true),
    (KeyCode::ArrowUp, 0x48, true),
    (KeyCode::PageUp, 0x49, true),
    (KeyCode::ArrowLeft, 0x4B, true),
    (KeyCode::ArrowRight, 0x4D, true),
    (KeyCode::End, 0x4F, true),
    (KeyCode::ArrowDown, 0x50, true),
    (KeyCode::PageDown, 0x51, true),
    (KeyCode::Insert, 0x52, true),
    (KeyCode::Delete, 0x53, true),
    (KeyCode::ContextMenu, 0x5D, true),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_key_has_one_number_and_back() {
        let codes: HashSet<_> = KEYS.iter().map(|(_, code, e)| (code, e)).collect();
        let keys: HashSet<_> = KEYS.iter().map(|(key, ..)| key).collect();
        assert_eq!((codes.len(), keys.len()), (KEYS.len(), KEYS.len()));
        for (key, code, extended) in KEYS {
            assert_eq!(to_wire(*key), Some((*code, *extended)));
        }
        assert_eq!(to_system(0x36, true), to_system(0x36, false));
        assert_eq!(
            to_system(0x21D, false),
            None,
            "Windows' invented Ctrl for AltGr"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn matches_linux() {
        // From linux/input-event-codes.h.
        for (scan_code, extended, linux) in [
            (0x01, false, 1),
            (0x1E, false, 30),
            (0x35, false, 53),
            (0x58, false, 88),
            (0x1D, true, 97),
            (0x38, true, 100),
            (0x48, true, 103),
            (0x53, true, 111),
            (0x5B, true, 125),
            (0x45, true, 69),
            (0x45, false, 119),
            (0x56, false, 86),
        ] {
            assert_eq!(to_system(scan_code, extended), Some(linux), "{scan_code:x}");
        }
        let missing: Vec<_> = KEYS
            .iter()
            .filter(|(_, code, e)| to_system(*code, *e).is_none())
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn matches_macos() {
        // From HIToolbox/Events.h.
        for (scan_code, extended, mac) in [
            (0x1E, false, 0x00),
            (0x2E, false, 0x08),
            (0x1C, false, 0x24),
            (0x1D, false, 0x37),
            (0x5B, true, 0x3B),
            (0x38, false, 0x3A),
            (0x48, true, 0x7E),
            (0x53, true, 0x75),
        ] {
            assert_eq!(to_system(scan_code, extended), Some(mac), "{scan_code:x}");
        }
    }
}
