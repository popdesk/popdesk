//! Where things belong on this PC.

use std::path::{Path, PathBuf};

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

pub fn settings_folder() -> PathBuf {
    // LOCALAPPDATA stays on this PC. The roaming folder could copy the ID to others.
    std::env::var_os("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("popdesk")
}

/// The user's own, wherever they have moved it to.
pub fn downloads_folder() -> PathBuf {
    unsafe {
        if let Ok(path) = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) {
            let folder = path.to_hstring().to_os_string();
            CoTaskMemFree(Some(path.0.cast()));
            return folder.into();
        }
    }
    let home = std::env::var_os("USERPROFILE").unwrap_or_default();
    Path::new(&home).join("Downloads")
}

/// Like a browser does, so Windows warns before it opens a program.
pub fn mark_as_download(file: &Path) {
    let mark = format!("{}:Zone.Identifier", file.display());
    let _ = std::fs::write(mark, "[ZoneTransfer]\r\nZoneId=3\r\n");
}
