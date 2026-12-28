//! Where things belong on this PC.

use std::path::{Path, PathBuf};

pub fn settings_folder() -> PathBuf {
    if cfg!(target_os = "macos") {
        return home().join("Library/Application Support/popdesk");
    }
    // Stays on this PC. The folder for settings is the one people copy to others,
    // and the ID mustn't come along.
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute())
        .unwrap_or_else(|| home().join(".local/share"))
        .join("popdesk")
}

/// The user's own, wherever they have moved it to.
pub fn downloads_folder() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        let settings = std::env::var_os("XDG_CONFIG_HOME")
            .map_or_else(|| home().join(".config"), PathBuf::from)
            .join("user-dirs.dirs");
        let named = std::fs::read_to_string(settings).unwrap_or_default();
        if let Some(folder) = named_downloads(&named, &home()) {
            return folder;
        }
    }
    home().join("Downloads")
}

pub fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(std::env::temp_dir)
}

/// Finds the line `XDG_DOWNLOAD_DIR="$HOME/Lataukset"`.
#[cfg(any(target_os = "linux", test))]
fn named_downloads(settings: &str, home: &Path) -> Option<PathBuf> {
    let value = settings
        .lines()
        .find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?
        .trim_matches('"');
    match value.strip_prefix("$HOME") {
        // Without a folder of its own, it's the home folder itself.
        Some(rest) if rest.trim_matches('/').is_empty() => None,
        Some(rest) => Some(home.join(rest.trim_start_matches('/'))),
        None => Some(PathBuf::from(value)).filter(|folder| folder.is_absolute()),
    }
}

/// Like a browser does, so macOS warns before it opens a program. On Linux,
/// received files can't be started in the first place.
#[cfg(target_os = "macos")]
pub fn mark_as_download(file: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(file) = std::ffi::CString::new(file.as_os_str().as_bytes()) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mark = format!("0083;{now:x};popdesk;");
    unsafe {
        libc::setxattr(
            file.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            mark.as_ptr().cast(),
            mark.len(),
            0,
            0,
        );
    }
}

#[cfg(target_os = "linux")]
pub fn mark_as_download(_file: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_downloads_folder() {
        let home = Path::new("/home/someone");
        let find = |line: &str| named_downloads(&format!("# comment\n{line}\n"), home);
        assert_eq!(
            find("XDG_DOWNLOAD_DIR=\"$HOME/Lataukset\""),
            Some("/home/someone/Lataukset".into())
        );
        assert_eq!(
            find("XDG_DOWNLOAD_DIR=\"/data/new\""),
            Some("/data/new".into())
        );
        assert_eq!(find("XDG_DOWNLOAD_DIR=\"$HOME/\""), None);
        assert_eq!(find("XDG_MUSIC_DIR=\"$HOME/Music\""), None);
        assert!(settings_folder().ends_with("popdesk"));
        assert!(downloads_folder().is_absolute());
    }
}
