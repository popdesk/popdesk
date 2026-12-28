//! Opens popdesk when the user signs in to Windows, if they want that.

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, w};

const KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: &str = "popdesk";
/// Starts without jumping in front of everything.
pub const QUIETLY: &str = "--quiet";

pub fn is_on() -> bool {
    is_set(NAME)
}

pub fn set(on: bool) -> Result<()> {
    if on {
        let program = std::env::current_exe().context("couldn't find this program's file")?;
        write(NAME, &format!("\"{}\" {QUIETLY}", program.display()))
    } else {
        remove(NAME)
    }
}

/// The file is often moved or replaced by a newer one, so keep pointing at it.
pub fn refresh() {
    if is_on() {
        let _ = set(true);
    }
}

fn is_set(name: &str) -> bool {
    let name = HSTRING::from(name);
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            KEY,
            &name,
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    }
    .is_ok()
}

fn write(name: &str, command: &str) -> Result<()> {
    let (name, command) = (HSTRING::from(name), HSTRING::from(command));
    // Windows wants the zero at the end counted too.
    let bytes = (command.len() as u32 + 1) * 2;
    let data = Some(command.as_ptr().cast());
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, KEY, &name, REG_SZ.0, data, bytes) }
        .ok()
        .context("Windows didn't save the setting")
}

fn remove(name: &str) -> Result<()> {
    let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, KEY, &HSTRING::from(name)) };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    result.ok().context("Windows didn't save the setting")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_be_switched_on_and_off() {
        // Under another name, so it never touches the real setting.
        let name = format!("PopdeskTest{}", std::process::id());
        assert!(!is_set(&name));
        write(&name, "\"C:\\nowhere\\popdesk-test.exe\" --quiet").unwrap();
        assert!(is_set(&name));
        remove(&name).unwrap();
        assert!(!is_set(&name));
        remove(&name).unwrap();
    }
}
