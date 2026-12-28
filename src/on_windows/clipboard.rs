//! Notices when text is copied, and puts text from the other PC on the clipboard.

use std::cell::{Cell, RefCell};
use std::sync::mpsc::channel;

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const SET_TEXT: u32 = WM_APP + 1;
/// Longer texts stay where they are.
pub const MAX_TEXT: usize = 4 << 20;

type OnCopy = Box<dyn Fn(String)>;

/// Watches the clipboard until it's dropped.
pub struct Clipboard {
    window: isize,
}

impl Clipboard {
    /// Only reports what is copied from now on, never what was already there.
    pub fn watch(on_copy: impl Fn(String) + Send + 'static) -> Result<Self> {
        let (created, wait) = channel();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let watcher = Box::new(Watcher {
                    on_copy: Box::new(on_copy),
                    ours: Cell::new(0),
                    last: RefCell::default(),
                });
                match create_window(&watcher) {
                    Ok(window) => {
                        let _ = created.send(Ok(window.0 as isize));
                        let mut message = MSG::default();
                        while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
                            unsafe { DispatchMessageW(&message) };
                        }
                    }
                    Err(error) => {
                        let _ = created.send(Err(error));
                    }
                }
            })?;
        let window = wait.recv().context("the clipboard isn't available")??;
        Ok(Self { window })
    }

    pub fn set(&self, text: String) {
        let text = Box::into_raw(Box::new(text));
        let window = Some(HWND(self.window as _));
        let sent = unsafe { PostMessageW(window, SET_TEXT, WPARAM(0), LPARAM(text as isize)) };
        if sent.is_err() {
            drop(unsafe { Box::from_raw(text) });
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        let window = Some(HWND(self.window as _));
        let _ = unsafe { PostMessageW(window, WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

struct Watcher {
    on_copy: OnCopy,
    /// The clipboard's change number after we last wrote to it. Reporting our
    /// own change would send the text back and forth forever.
    ours: Cell<u32>,
    /// What both PCs have on their clipboard, as far as we know.
    last: RefCell<String>,
}

fn create_window(watcher: &Watcher) -> Result<HWND> {
    const CLASS: PCWSTR = w!("PopdeskClipboard");
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        // Fails when the class already exists, which is fine.
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        });
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )?;
        SetWindowLongPtrW(window, GWLP_USERDATA, std::ptr::from_ref(watcher) as isize);
        AddClipboardFormatListener(window)?;
        Ok(window)
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        // Lives on this thread's stack until the message loop ends.
        let watcher = (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Watcher).as_ref();
        match (message, watcher) {
            (WM_CLIPBOARDUPDATE, Some(watcher)) => {
                if GetClipboardSequenceNumber() != watcher.ours.get()
                    && let Some(text) = read(window)
                    && *watcher.last.borrow() != text
                {
                    watcher.last.replace(text.clone());
                    (watcher.on_copy)(text);
                }
            }
            (SET_TEXT, Some(watcher)) => {
                let text = Box::from_raw(lparam.0 as *mut String);
                if write(window, &text).is_ok() {
                    watcher.ours.set(GetClipboardSequenceNumber());
                    watcher.last.replace(*text);
                }
            }
            (WM_DESTROY, _) => PostQuitMessage(0),
            _ => return DefWindowProcW(window, message, wparam, lparam),
        }
        LRESULT(0)
    }
}

/// Closes the clipboard again, whatever happens.
struct Opened;

impl Opened {
    /// Other programs may be using it at this very moment, so try a few times.
    fn open(window: HWND) -> Option<Self> {
        (0..10).find_map(|_| {
            if unsafe { OpenClipboard(Some(window)) }.is_ok() {
                return Some(Self);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            None
        })
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn read(window: HWND) -> Option<String> {
    let _opened = Opened::open(window)?;
    unsafe {
        // Password managers mark what they copy, so that nothing passes it on.
        let private = [
            w!("ExcludeClipboardContentFromMonitorProcessing"),
            w!("Clipboard Viewer Ignore"),
        ];
        if private
            .iter()
            .any(|name| IsClipboardFormatAvailable(RegisterClipboardFormatW(*name)).is_ok())
        {
            return None;
        }
        let memory = HGLOBAL(GetClipboardData(u32::from(CF_UNICODETEXT.0)).ok()?.0);
        let length = GlobalSize(memory) / 2;
        let data = GlobalLock(memory) as *const u16;
        if data.is_null() {
            return None;
        }
        let units = std::slice::from_raw_parts(data, length);
        let end = units.iter().position(|unit| *unit == 0).unwrap_or(length);
        let text = String::from_utf16_lossy(&units[..end]);
        let _ = GlobalUnlock(memory);
        (!text.is_empty() && text.len() <= MAX_TEXT).then_some(text)
    }
}

fn write(window: HWND, text: &str) -> Result<()> {
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let _opened = Opened::open(window).context("the clipboard is busy")?;
    unsafe {
        EmptyClipboard()?;
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
        let data = GlobalLock(memory) as *mut u16;
        if !data.is_null() {
            data.copy_from_nonoverlapping(units.as_ptr(), units.len());
            let _ = GlobalUnlock(memory);
        }
        // On success the memory belongs to Windows.
        if let Err(error) = SetClipboardData(CF_UNICODETEXT.0.into(), Some(HANDLE(memory.0))) {
            let _ = GlobalFree(Some(memory));
            return Err(error.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;
    use std::time::Duration;
    use windows::Win32::System::StationsAndDesktops::*;
    use windows::Win32::System::Threading::*;
    use windows::core::{HSTRING, PWSTR};

    const INSIDE: &str = "POPDESK_TEST_DESKTOP";

    /// Runs `works` on an invisible desktop that has a clipboard of its own, so
    /// it can't touch what the user has copied.
    #[test]
    fn works_on_a_private_desktop() {
        unsafe {
            let ours = GetProcessWindowStation().unwrap();
            let station = CreateWindowStationW(None, 0, 0x37F, None).unwrap();
            let mut name = [0_u16; 128];
            let bytes = size_of_val(&name) as u32;
            let into = Some(name.as_mut_ptr().cast());
            GetUserObjectInformationW(HANDLE(station.0), UOI_NAME, into, bytes, None).unwrap();
            SetProcessWindowStation(station).unwrap();
            let desktop = CreateDesktopW(
                w!("Test"),
                None,
                None,
                DESKTOP_CONTROL_FLAGS(0),
                0x1FF,
                None,
            );
            SetProcessWindowStation(ours).unwrap();
            let _desktop = desktop.unwrap();

            let end = name.iter().position(|c| *c == 0).unwrap();
            let place = format!("{}\\Test", String::from_utf16_lossy(&name[..end]));
            let place = HSTRING::from(place);
            let program = std::env::current_exe().unwrap();
            let line = format!(
                "\"{}\" --ignored --exact on_windows::clipboard::tests::works",
                program.display()
            );
            let mut line: Vec<u16> = line.encode_utf16().chain([0]).collect();
            let startup = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(place.as_ptr().cast_mut()),
                ..Default::default()
            };
            let mut process = PROCESS_INFORMATION::default();
            std::env::set_var(INSIDE, "1");
            CreateProcessW(
                None,
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                false,
                PROCESS_CREATION_FLAGS(0),
                None,
                None,
                &startup,
                &mut process,
            )
            .unwrap();
            WaitForSingleObject(process.hProcess, 20_000);
            let mut code = 1;
            GetExitCodeProcess(process.hProcess, &mut code).unwrap();
            assert_eq!(code, 0, "`works` failed on the private desktop");
        }
    }

    fn copied(from: &Receiver<String>) -> Option<String> {
        from.recv_timeout(Duration::from_millis(400)).ok()
    }

    #[test]
    #[ignore = "started by works_on_a_private_desktop"]
    fn works() {
        if std::env::var(INSIDE).is_err() {
            return;
        }
        // Like two PCs, except that they share one clipboard.
        let start = || {
            let (sender, texts) = channel();
            let clipboard = Clipboard::watch(move |text| sender.send(text).unwrap()).unwrap();
            (clipboard, texts)
        };
        let ((a, from_a), (b, from_b)) = (start(), start());

        a.set("hello \u{1F44B} \u{0986}\u{09AE}\u{09BF}\r\nline 2".into());
        let seen = copied(&from_b).unwrap();
        assert_eq!(seen, "hello \u{1F44B} \u{0986}\u{09AE}\u{09BF}\r\nline 2");
        assert_eq!(copied(&from_a), None, "never reports what it wrote itself");
        b.set(seen);
        assert_eq!(copied(&from_a), None, "the same text doesn't bounce back");

        let long = "x".repeat(1_000_000);
        a.set(long.clone());
        assert_eq!(copied(&from_b), Some(long));

        // What a password manager does.
        unsafe {
            let _opened = Opened::open(HWND(a.window as _));
            EmptyClipboard().unwrap();
            for format in [
                u32::from(CF_UNICODETEXT.0),
                RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")),
            ] {
                let memory = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 16).unwrap();
                *(GlobalLock(memory) as *mut u16) = u16::from(b'S');
                let _ = GlobalUnlock(memory);
                SetClipboardData(format, Some(HANDLE(memory.0))).unwrap();
            }
        }
        assert_eq!(copied(&from_b), None, "private text stays private");
    }
}
