//! Hides the screen while a bank, a wallet or a password manager is on it.
//!
//! Scammers talk people into opening their bank while they watch. Nobody can
//! switch this off during a session, because a scammer would ask for exactly that.
//! It goes by the titles of windows, so a page without a telling title slips by.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, TRUE};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetSystemMetrics, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, SM_CXSCREEN, SM_CYSCREEN, WindowFromPoint,
};
use windows::core::BOOL;

use crate::protocol::{Position, ToHost};
use crate::titles::is_private;

/// Whether any window on the screen shows something private, even behind others.
pub fn something_private_is_open() -> bool {
    let mut found = false;
    unsafe {
        // Stopping early counts as an error, so the result says nothing.
        let _ = EnumWindows(Some(check), LPARAM(&raw mut found as isize));
    }
    found
}

/// Whether popdesk can find out which windows are open.
pub fn sees_windows() -> bool {
    true
}

/// `is_for_popdesk` always knows, so there's nothing to remember.
pub fn remote_input(_: &ToHost) {}

/// Whether a click or key press in popdesk may come from the other PC, although
/// `is_for_popdesk` didn't notice.
pub fn may_be_remote() -> bool {
    false
}

/// Whether this click or key press would land in popdesk itself. The other PC
/// mustn't answer questions that are meant for the person here.
pub fn is_for_popdesk(message: &ToHost) -> bool {
    let window = match message {
        ToHost::Button { down: true, at, .. } => window_at(*at),
        ToHost::Key { down: true, .. } => unsafe { GetForegroundWindow() },
        _ => return false,
    };
    let mut process = 0;
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        process == GetCurrentProcessId()
    }
}

fn window_at(at: Position) -> HWND {
    let scale = |part: u16, length: i32| i32::from(part) * (length - 1) / 65535;
    unsafe {
        // Otherwise Windows answers in made-up pixels on a zoomed screen.
        let before = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let window = WindowFromPoint(POINT {
            x: scale(at.x, GetSystemMetrics(SM_CXSCREEN)),
            y: scale(at.y, GetSystemMetrics(SM_CYSCREEN)),
        });
        SetThreadDpiAwarenessContext(before);
        window
    }
}

unsafe extern "system" fn check(window: HWND, found: LPARAM) -> BOOL {
    unsafe {
        if !is_on_screen(window) {
            return TRUE;
        }
        let mut title = [0; 512];
        let length = GetWindowTextW(window, &mut title) as usize;
        let private = is_private(&String::from_utf16_lossy(&title[..length]));
        if private {
            *(found.0 as *mut bool) = true;
        }
        BOOL::from(!private)
    }
}

unsafe fn is_on_screen(window: HWND) -> bool {
    unsafe {
        let mut process = 0;
        GetWindowThreadProcessId(window, Some(&mut process));
        // Our own windows show names that the other PC picks.
        if process == GetCurrentProcessId()
            || !IsWindowVisible(window).as_bool()
            || IsIconic(window).as_bool()
        {
            return false;
        }
        // Apps that Windows keeps ready in the background count as visible.
        let mut cloaked = 0u32;
        let size = size_of::<u32>() as u32;
        let asked = DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size);
        asked.is_err() || cloaked == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_at_the_real_windows() {
        // What's open differs, so this only checks that asking Windows works.
        let started = std::time::Instant::now();
        println!("private: {}", something_private_is_open());
        assert!(started.elapsed().as_millis() < 500);
    }
}
