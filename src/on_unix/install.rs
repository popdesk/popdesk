//! Keeps two copies of popdesk from running at the same time. Linux and macOS put
//! programs in place themselves, so there's nothing to install here.

use std::fs::File;
use std::io::Write as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

use super::folders;

/// Only published builds have a number.
pub fn build() -> Option<u32> {
    option_env!("POPDESK_BUILD")?.parse().ok()
}

/// Keeps other copies from starting for as long as it lives.
pub struct OnlyOne(#[allow(dead_code, reason = "the lock ends with it")] Option<File>);

/// Returns `None` if popdesk is already open.
pub fn claim() -> Option<OnlyOne> {
    let lock = file("lock");
    if let Some(folder) = lock.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    // If the folder can't be written to, starting is still better than not.
    let Ok(file) = File::create(lock) else {
        return Some(OnlyOne(None));
    };
    if let Err(std::fs::TryLockError::WouldBlock) = file.try_lock() {
        return None;
    }
    #[cfg(target_os = "macos")]
    super::system::ask_for_permissions();
    Some(OnlyOne(Some(file)))
}

/// Brings the popdesk that's already open to the front.
pub fn show_running() {
    if let Ok(mut running) = UnixStream::connect(file("socket")) {
        let _ = running.write_all(b"show");
    }
}

/// Calls `show` whenever someone opens popdesk again.
pub fn when_opened_again(show: impl Fn() + Send + 'static) {
    let socket = file("socket");
    // Left over from before. Only the copy that has the lock gets here.
    let _ = std::fs::remove_file(&socket);
    let Ok(listener) = UnixListener::bind(socket) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("opened again".into())
        .spawn(move || {
            while listener.accept().is_ok() {
                show();
            }
        });
}

/// A copy that's being worked on may run next to the installed one.
fn file(ending: &str) -> PathBuf {
    let name = match build() {
        Some(_) => "popdesk",
        None => "development",
    };
    folders::settings_folder().join(format!("{name}.{ending}"))
}
