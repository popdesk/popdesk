//! Plain questions and messages, for when popdesk has no window of its own.

use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::HSTRING;

use crate::ui;

/// For problems that happen when there's no window to show them in.
pub fn show_error(message: &str) {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(message),
            &HSTRING::from(ui::TITLE),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// "No" is the safe answer, so that's what Enter picks.
pub fn ask(question: &str) -> bool {
    let buttons = MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2;
    let title = HSTRING::from(ui::TITLE);
    unsafe { MessageBoxW(None, &HSTRING::from(question), &title, buttons) == IDYES }
}
