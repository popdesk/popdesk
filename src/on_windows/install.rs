//! Keeps exactly one popdesk on a PC.
//!
//! Opening a downloaded file puts it in its fixed place, which needs no admin
//! rights, or replaces the older version there. A version that's still running is
//! closed first. The ID and the settings are kept somewhere else, so they stay.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE, HWND, LPARAM,
    TRUE, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_DWORD, REG_SZ, RegDeleteTreeW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, Interface as _, PWSTR, w};

use crate::ui::TITLE;
use crate::{dialog, folders, settings::Settings, startup};

/// What Windows calls to remove popdesk.
pub const REMOVE: &str = "--remove";
const PROGRAM: &str = "popdesk.exe";
const WEBSITE: &str = "https://popdesk.hamimifty.workers.dev";
/// Saying goodbye to the other PC takes up to a second.
const CLOSE_WITHIN: Duration = Duration::from_secs(6);

/// Only published builds have a number, and only those install themselves.
pub fn build() -> Option<u32> {
    option_env!("POPDESK_BUILD")?.parse().ok()
}

/// Where everything goes. Tests use another place.
struct Place {
    folder: PathBuf,
    shortcut: PathBuf,
    /// Lists it under "Installed apps".
    entry: String,
}

#[derive(Debug, PartialEq)]
enum Step {
    /// This is the one that should run.
    GoOn,
    /// The same version or a newer one is already open.
    ShowRunning,
    /// The same version or a newer one is already in place.
    StartInstalled,
    /// Nothing newer is around.
    Install,
}

/// `running` and `installed` are build numbers, and 0 stands for a very old one.
fn next_step(mine: u32, in_place: bool, running: Option<u32>, installed: Option<u32>) -> Step {
    if running.is_some_and(|running| running >= mine) {
        Step::ShowRunning
    } else if in_place {
        Step::GoOn
    } else if installed.is_some_and(|installed| installed >= mine) {
        Step::StartInstalled
    } else {
        Step::Install
    }
}

/// Keeps other copies from starting for as long as it lives.
pub struct OnlyOne(HANDLE);

impl Drop for OnlyOne {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Returns `None` if popdesk is already open.
pub fn claim() -> Option<OnlyOne> {
    // A copy that's being worked on may run next to the installed one.
    let name = match build() {
        Some(_) => w!("Local\\popdesk-main-window"),
        None => w!("Local\\popdesk-development"),
    };
    let claimed = unsafe { CreateMutexW(None, false, name) };
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    (!exists).then(|| OnlyOne(claimed.unwrap_or_default()))
}

/// Brings the popdesk that's already open to the front.
pub fn show_running() {
    if let Some(running) = running().first() {
        running.show();
    }
}

/// Returns false if this program has nothing left to do, because the right one runs.
pub fn settle(build: u32, quietly: bool) -> Result<bool> {
    let place = Place::real();
    let program = place.program();
    let me = std::env::current_exe().context("couldn't find this program's file")?;
    let in_place = is_same_file(&me, &program);
    let running = running();
    let step = next_step(
        build,
        in_place,
        running.iter().map(|r| r.build).max(),
        build_of(&program),
    );
    if step == Step::ShowRunning {
        if let Some(newest) = running.iter().max_by_key(|r| r.build) {
            newest.show();
        }
        return Ok(false);
    }
    // Everything that still runs is older than what will.
    for old in &running {
        ensure!(
            old.close(),
            "An older popdesk is still open. Close it, then open this file again."
        );
    }
    match step {
        Step::GoOn => return Ok(true),
        Step::Install => {
            // Without a fixed place it still works from here, as it always did.
            if place.install(&me).is_err() {
                return Ok(true);
            }
        }
        _ => {}
    }
    let mut command = Command::new(&program);
    if quietly {
        command.arg(startup::QUIETLY);
    }
    Ok(command.spawn().is_err())
}

/// Removes everything except the ID and the settings.
pub fn remove() -> Result<()> {
    let question = "Remove popdesk from this PC?\n\nIts ID and settings stay, in case you come back. The permanent password is deleted.";
    if !dialog::ask(question) {
        return Ok(());
    }
    for old in running() {
        ensure!(
            old.close(),
            "popdesk is still open. Close it, then try again."
        );
    }
    let folder = folders::settings_folder();
    let mut settings = Settings::load(&folder);
    if settings.password.take().is_some() {
        settings.save(&folder)?;
    }
    startup::set(false)?;
    Place::real().remove()
}

impl Place {
    fn real() -> Self {
        let folder = |name| std::env::var_os(name).map_or_else(std::env::temp_dir, PathBuf::from);
        Self {
            folder: folder("LOCALAPPDATA").join("Programs").join("popdesk"),
            shortcut: folder("APPDATA")
                .join("Microsoft\\Windows\\Start Menu\\Programs")
                .join("popdesk.lnk"),
            entry: "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\popdesk".into(),
        }
    }

    fn program(&self) -> PathBuf {
        self.folder.join(PROGRAM)
    }

    fn install(&self, from: &Path) -> Result<()> {
        let program = self.program();
        let is_first = !program.exists();
        std::fs::create_dir_all(&self.folder).context("couldn't create popdesk's folder")?;
        // Written next to it first, so a crash can't leave half a program.
        let new = self.folder.join("popdesk.new.exe");
        let content = std::fs::read(from).context("couldn't read this program's file")?;
        std::fs::write(&new, &content).context("couldn't write to popdesk's folder")?;
        patiently(|| std::fs::rename(&new, &program))
            .context("couldn't replace the old version")?;
        // Someone who deleted the shortcut doesn't want it back with every update.
        if is_first {
            self.create_shortcut()?;
        }
        self.list(content.len() as u64 / 1024)
    }

    fn create_shortcut(&self) -> Result<()> {
        unsafe {
            // Fails if it was done before, which is fine.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(self.program().as_path()))?;
            link.SetWorkingDirectory(&HSTRING::from(self.folder.as_path()))?;
            link.SetDescription(w!("Control another PC from this one"))?;
            if let Some(folder) = self.shortcut.parent() {
                std::fs::create_dir_all(folder)?;
            }
            let file: IPersistFile = link.cast()?;
            file.Save(&HSTRING::from(self.shortcut.as_path()), true)?;
        }
        Ok(())
    }

    fn list(&self, kilobytes: u64) -> Result<()> {
        let program = self.program();
        let program = program.display();
        let version = crate::version();
        for (name, value) in [
            ("DisplayName", TITLE.to_owned()),
            ("DisplayVersion", version),
            ("DisplayIcon", program.to_string()),
            ("Publisher", TITLE.to_owned()),
            ("InstallLocation", self.folder.display().to_string()),
            ("UninstallString", format!("\"{program}\" {REMOVE}")),
            ("URLInfoAbout", WEBSITE.to_owned()),
        ] {
            let value = HSTRING::from(value);
            // Windows wants the zero at the end counted too.
            self.set(
                name,
                REG_SZ.0,
                value.as_ptr().cast(),
                (value.len() as u32 + 1) * 2,
            )?;
        }
        for (name, value) in [
            ("NoModify", 1),
            ("NoRepair", 1),
            ("EstimatedSize", kilobytes as u32),
        ] {
            self.set(name, REG_DWORD.0, (&raw const value).cast(), 4)?;
        }
        Ok(())
    }

    fn set(&self, name: &str, kind: u32, data: *const std::ffi::c_void, size: u32) -> Result<()> {
        let (entry, name) = (HSTRING::from(&self.entry), HSTRING::from(name));
        unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &entry, &name, kind, Some(data), size) }
            .ok()
            .context("couldn't add popdesk to the installed apps")
    }

    fn remove(&self) -> Result<()> {
        let _ = std::fs::remove_file(&self.shortcut);
        let gone = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(&self.entry)) };
        if gone != ERROR_FILE_NOT_FOUND {
            gone.ok().context("couldn't leave the installed apps")?;
        }
        // A program can't delete itself while it runs, but it can move away. Windows
        // clears this folder from time to time.
        let away = format!("popdesk-removed-{}.exe", std::process::id());
        let program = self.program();
        if program.exists() {
            std::fs::rename(&program, std::env::temp_dir().join(away))
                .context("couldn't remove the program")?;
        }
        let _ = std::fs::remove_file(self.folder.join("popdesk.new.exe"));
        let _ = std::fs::remove_dir(&self.folder);
        Ok(())
    }
}

/// Virus scanners hold on to a program for a moment after it closes.
fn patiently<T>(action: impl Fn() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..15 {
        if let Ok(done) = action() {
            return Ok(done);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    action()
}

fn is_same_file(one: &Path, other: &Path) -> bool {
    match (one.canonicalize(), other.canonicalize()) {
        (Ok(one), Ok(other)) => one == other,
        _ => false,
    }
}

/// The last part of a file's version, such as 104 in 0.1.4.104. The first builds had
/// no version, so those count as 0. Returns `None` if there's no such file.
fn build_of(program: &Path) -> Option<u32> {
    if !program.exists() {
        return None;
    }
    let name = HSTRING::from(program);
    unsafe {
        let size = GetFileVersionInfoSizeW(&name, None);
        let mut data = vec![0u8; size as usize];
        let (mut found, mut length) = (std::ptr::null_mut(), 0);
        if size == 0
            || GetFileVersionInfoW(&name, None, size, data.as_mut_ptr().cast()).is_err()
            || !VerQueryValueW(data.as_ptr().cast(), w!("\\"), &mut found, &mut length).as_bool()
            || (length as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return Some(0);
        }
        let version = found.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        Some(version.dwFileVersionLS & 0xFFFF)
    }
}

/// Another popdesk that's open.
struct Running {
    window: HWND,
    process: HANDLE,
    build: u32,
}

impl Running {
    fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.window, SW_RESTORE);
            let _ = SetForegroundWindow(self.window);
        }
    }

    /// Asks it to close, like the X in its corner. Returns false if it doesn't.
    fn close(&self) -> bool {
        unsafe {
            let _ = PostMessageW(Some(self.window), WM_CLOSE, WPARAM(0), LPARAM(0));
            WaitForSingleObject(self.process, CLOSE_WITHIN.as_millis() as u32) == WAIT_OBJECT_0
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.process) };
    }
}

fn running() -> Vec<Running> {
    let mut found = Vec::new();
    let _ = unsafe { EnumWindows(Some(look), LPARAM(&raw mut found as isize)) };
    found
}

unsafe extern "system" fn look(window: HWND, found: LPARAM) -> BOOL {
    unsafe {
        let mut title = [0; 16];
        let length = GetWindowTextW(window, &mut title) as usize;
        let mut id = 0;
        GetWindowThreadProcessId(window, Some(&mut id));
        let title = String::from_utf16_lossy(&title[..length]);
        // Up to build 103, it began with a capital letter.
        if !title.eq_ignore_ascii_case(TITLE) || id == GetCurrentProcessId() {
            return TRUE;
        }
        let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        let Ok(process) = OpenProcess(rights, false, id) else {
            return TRUE;
        };
        let mut running = Running {
            window,
            process,
            build: 0,
        };
        // A folder called popdesk has the same title, so look at the program too.
        if let Some(program) = program_of(process)
            && is_popdesk(&program)
        {
            running.build = build_of(&program).unwrap_or(0);
            (*(found.0 as *mut Vec<Running>)).push(running);
        }
        TRUE
    }
}

fn program_of(process: HANDLE) -> Option<PathBuf> {
    let mut path = vec![0; 1024];
    let mut length = path.len() as u32;
    let text = PWSTR(path.as_mut_ptr());
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, text, &mut length) }.ok()?;
    Some(
        HSTRING::from_wide(&path[..length as usize])
            .to_os_string()
            .into(),
    )
}

fn is_popdesk(program: &Path) -> bool {
    let name = program.file_name().unwrap_or_default().to_string_lossy();
    name.to_lowercase().starts_with("popdesk")
}

/// Puts the main window into the taskbar. It has to be open already, because gpui
/// only gives a window its size when it shows it.
pub fn minimize_own_window() {
    unsafe {
        let mut window = HWND::default();
        while let Ok(next) = FindWindowExW(None, Some(window), None, &HSTRING::from(TITLE)) {
            let mut process = 0;
            GetWindowThreadProcessId(next, Some(&mut process));
            if process == GetCurrentProcessId() {
                let _ = ShowWindow(next, SW_SHOWMINNOACTIVE);
                return;
            }
            window = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_one_wins() {
        for (in_place, running, installed, step) in [
            (false, None, None, Step::Install),
            (false, None, Some(103), Step::Install),
            (false, Some(0), None, Step::Install),
            (false, Some(103), Some(103), Step::Install),
            (false, None, Some(104), Step::StartInstalled),
            (false, None, Some(105), Step::StartInstalled),
            (false, Some(103), Some(105), Step::StartInstalled),
            (false, Some(104), Some(104), Step::ShowRunning),
            (false, Some(105), None, Step::ShowRunning),
            (true, None, Some(104), Step::GoOn),
            (true, Some(102), Some(104), Step::GoOn),
            (true, Some(104), Some(104), Step::ShowRunning),
        ] {
            let found = next_step(104, in_place, running, installed);
            assert_eq!(found, step, "{in_place} {running:?} {installed:?}");
        }
    }

    #[test]
    fn installs_updates_and_removes() {
        let id = std::process::id();
        let folder = std::env::temp_dir().join(format!("popdesk-install-{id}"));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let place = Place {
            folder: folder.join("Programs"),
            shortcut: folder.join("Menu").join("popdesk.lnk"),
            // Under another name, so it never touches a real installation.
            entry: format!("Software\\PopdeskTest{id}"),
        };
        let download = folder.join("download.exe");
        std::fs::write(&download, "one").unwrap();
        place.install(&download).unwrap();
        assert_eq!(std::fs::read(place.program()).unwrap(), b"one");
        assert!(place.shortcut.exists());
        assert!(download.exists(), "the user's own file stays");

        std::fs::remove_file(&place.shortcut).unwrap();
        std::fs::write(&download, "two").unwrap();
        place.install(&download).unwrap();
        assert_eq!(std::fs::read(place.program()).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&place.folder).unwrap().count(), 1);
        assert!(!place.shortcut.exists(), "stays deleted");

        place.remove().unwrap();
        assert!(!place.folder.exists());
        place.remove().unwrap();
        let away = std::env::temp_dir().join(format!("popdesk-removed-{id}.exe"));
        std::fs::remove_file(away).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn reads_versions() {
        assert_eq!(build_of(Path::new("C:\\nowhere\\popdesk.exe")), None);
        assert_eq!(build_of(Path::new(file!())), Some(0), "no version");
        let windows = std::env::var("SystemRoot").unwrap();
        let build = build_of(&Path::new(&windows).join("explorer.exe")).unwrap();
        assert!(build > 0);
        assert!(is_popdesk(Path::new("D:\\Popdesk-0.1.0-build-103.exe")));
        assert!(is_popdesk(Path::new("D:\\popdesk-0.1.4-build-104.exe")));
        assert!(!is_popdesk(Path::new("C:\\Windows\\explorer.exe")));
    }
}
