//! Opens popdesk when the user signs in, if they want that.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use super::folders;

/// Starts without jumping in front of everything.
pub const QUIETLY: &str = "--quiet";

pub fn is_on() -> bool {
    entry().exists()
}

pub fn set(on: bool) -> Result<()> {
    let entry = entry();
    if on {
        write(&entry, &program()?)
    } else {
        remove(&entry)
    }
}

/// The program is often moved or replaced by a newer one, so keep pointing at it.
pub fn refresh() {
    if is_on() {
        let _ = set(true);
    }
}

fn program() -> Result<PathBuf> {
    // An AppImage runs from a folder that's gone afterwards.
    match std::env::var_os("APPIMAGE") {
        Some(image) => Ok(image.into()),
        None => std::env::current_exe().context("couldn't find this program's file"),
    }
}

#[cfg(target_os = "linux")]
fn entry() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map_or_else(|| folders::home().join(".config"), PathBuf::from)
        .join("autostart/popdesk.desktop")
}

#[cfg(target_os = "macos")]
fn entry() -> PathBuf {
    folders::home().join("Library/LaunchAgents/com.popdesk.app.plist")
}

fn write(entry: &Path, program: &Path) -> Result<()> {
    if let Some(folder) = entry.parent() {
        std::fs::create_dir_all(folder).context("couldn't save the setting")?;
    }
    std::fs::write(entry, content(program)).context("couldn't save the setting")
}

fn remove(entry: &Path) -> Result<()> {
    match std::fs::remove_file(entry) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).context("couldn't save the setting")
        }
        _ => Ok(()),
    }
}

#[cfg(target_os = "linux")]
fn content(program: &Path) -> String {
    // Inside the quotes, these characters mean something of their own.
    let mut quoted = String::new();
    for c in program.display().to_string().chars() {
        match c {
            '"' | '`' | '$' => quoted.extend(['\\', '\\', c]),
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            c => quoted.push(c),
        }
    }
    format!(
        "[Desktop Entry]\nType=Application\nName=popdesk\nIcon=popdesk\n\
         Exec=\"{quoted}\" {QUIETLY}\nX-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(target_os = "macos")]
fn content(program: &Path) -> String {
    let program = program.display().to_string();
    let program = program.replace('&', "&amp;").replace('<', "&lt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.popdesk.app</string>
  <key>ProgramArguments</key>
  <array>
    <string>{program}</string>
    <string>{QUIETLY}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_be_switched_on_and_off() {
        // In another place, so it never touches the real setting.
        let folder = std::env::temp_dir().join(format!("popdesk-start-{}", std::process::id()));
        let entry = folder.join("deeper/popdesk.entry");
        write(&entry, Path::new("/opt/my apps/popdesk")).unwrap();
        let text = std::fs::read_to_string(&entry).unwrap();
        assert!(text.contains("/opt/my apps/popdesk") && text.contains(QUIETLY));
        remove(&entry).unwrap();
        assert!(!entry.exists());
        remove(&entry).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }
}
