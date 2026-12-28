//! Notices when text is copied, and puts text from the other PC on the clipboard.

use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use anyhow::{Context as _, Result};

use super::system::clipboard::Changes;

/// Longer texts stay where they are.
pub const MAX_TEXT: usize = 4 << 20;
const LOOK_EVERY: Duration = Duration::from_millis(150);

/// Watches the clipboard until it's dropped.
pub struct Clipboard {
    to_set: Sender<String>,
}

impl Clipboard {
    /// Only reports what is copied from now on, never what was already there.
    pub fn watch(on_copy: impl Fn(String) + Send + 'static) -> Result<Self> {
        let (to_set, inbox) = channel::<String>();
        let (started, wait) = channel();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let opened = arboard::Clipboard::new()
                    .context("the clipboard isn't available")
                    .and_then(|board| Ok((board, Changes::watch()?)));
                let (mut board, mut changes) = match opened {
                    Ok(opened) => {
                        let _ = started.send(Ok(()));
                        opened
                    }
                    Err(error) => {
                        let _ = started.send(Err(error));
                        return;
                    }
                };
                // What both PCs have on their clipboard, as far as we know. Reporting
                // it again would send the text back and forth forever.
                let mut last = String::new();
                loop {
                    match inbox.recv_timeout(LOOK_EVERY) {
                        Ok(text) => {
                            if board.set_text(text.as_str()).is_ok() {
                                last = text;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            // Password managers mark what they copy, so that nothing
                            // passes it on.
                            if changes.any()
                                && !changes.is_private()
                                && let Ok(text) = board.get_text()
                                && !text.is_empty()
                                && text.len() <= MAX_TEXT
                                && text != last
                            {
                                last.clone_from(&text);
                                on_copy(text);
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })?;
        wait.recv().context("the clipboard isn't available")??;
        Ok(Self { to_set })
    }

    pub fn set(&self, text: String) {
        let _ = self.to_set.send(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn copied(from: &Receiver<String>) -> Option<String> {
        from.recv_timeout(Duration::from_millis(1500)).ok()
    }

    /// Replaces what the user has copied: `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs a screen"]
    fn notices_what_others_copy() {
        let (sender, texts) = channel();
        let clipboard = Clipboard::watch(move |text| sender.send(text).unwrap()).unwrap();
        // Stands for another program.
        let mut other = arboard::Clipboard::new().unwrap();
        let text = "hello \u{1F44B} \u{0986}\u{09AE}\u{09BF}\nline 2";
        other.set_text(text).unwrap();
        assert_eq!(copied(&texts).as_deref(), Some(text));
        clipboard.set("from the other PC".into());
        assert_eq!(copied(&texts), None, "never reports what it wrote itself");
        assert_eq!(other.get_text().unwrap(), "from the other PC");
        let long = "x".repeat(1_000_000);
        other.set_text(long.as_str()).unwrap();
        assert_eq!(copied(&texts), Some(long));
        #[cfg(target_os = "linux")]
        {
            use arboard::SetExtLinux as _;
            let secret = other.set().exclude_from_history();
            secret.text("password").unwrap();
        }
        #[cfg(target_os = "macos")]
        {
            use arboard::SetExtApple as _;
            let secret = other.set().exclude_from_history();
            secret.text("password").unwrap();
        }
        assert_eq!(copied(&texts), None, "private text stays private");
    }
}
