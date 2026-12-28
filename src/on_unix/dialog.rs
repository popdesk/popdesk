//! Plain questions and messages, for when popdesk has no window of its own.

use std::process::Command;

use crate::ui::TITLE;

pub fn show_error(message: &str) {
    eprintln!("{TITLE}: {message}");
    let mut programs = Vec::new();
    if cfg!(target_os = "macos") {
        let mut script = Command::new("osascript");
        // The message travels as an argument, so nothing in it can act as a script.
        script.args(["-e", "on run texts"]);
        script.args([
            "-e",
            "display alert (item 1 of texts) message (item 2 of texts) as critical",
        ]);
        script.args(["-e", "end run", TITLE, message]);
        programs.push(script);
    } else {
        let text = format!("--text={message}");
        let title = format!("--title={TITLE}");
        let mut zenity = Command::new("zenity");
        zenity.args(["--error", "--no-markup", &title, &text]);
        let mut kdialog = Command::new("kdialog");
        kdialog.args([&title, "--error", message]);
        let mut xmessage = Command::new("xmessage");
        xmessage.args(["-center", message]);
        programs.extend([zenity, kdialog, xmessage]);
    }
    // Not every desktop has every one of them, so use the first that's there.
    for mut program in programs {
        if program.status().is_ok() {
            return;
        }
    }
}
