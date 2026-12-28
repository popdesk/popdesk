//! The window that shows the other PC and sends it your mouse and keyboard.
//!
//! It's a plain Windows window with its own threads, so nothing the rest of the
//! app does can delay a frame or a key press.

mod render;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::area::{fit, to_remote};
use crate::protocol::{Button, PointerMove, Position, ToHost, ToViewer};
use render::ToRender;

const SET_CURSOR: u32 = WM_APP + 1;
const SET_TITLE: u32 = WM_APP + 2;
const CLOSE: u32 = WM_APP + 3;

pub enum ViewerEvent {
    Input(ToHost),
    Pointer(PointerMove),
    KeyframeNeeded,
    /// The user dropped files on the picture.
    Dropped(Vec<PathBuf>),
    /// The window is gone, with the reason if it wasn't the user's choice.
    Closed(Option<String>),
}

type OnEvent = Arc<dyn Fn(ViewerEvent) + Send + Sync>;

/// A handle to the window. It closes when this is dropped.
pub struct Viewer {
    window: isize,
    to_render: Sender<ToRender>,
}

impl Viewer {
    pub fn open(
        title: &str,
        on_event: impl Fn(ViewerEvent) + Send + Sync + 'static,
    ) -> Result<Self> {
        let on_event: OnEvent = Arc::new(on_event);
        let (to_render, inbox) = channel();
        let picture_size = Arc::new(AtomicU64::new(0));

        let (created, wait) = channel();
        let title = HSTRING::from(title);
        let (events, sender, size) = (on_event.clone(), to_render.clone(), picture_size.clone());
        std::thread::Builder::new()
            .name("viewer window".into())
            .spawn(move || {
                let state = State::new(events, sender, size);
                match create_window(&title, &state) {
                    Ok(window) => {
                        let _ = created.send(Ok(window.0 as isize));
                        pump_messages();
                    }
                    Err(error) => {
                        let _ = created.send(Err(error));
                    }
                }
            })?;
        let window = wait.recv().context("the window didn't open")??;

        std::thread::Builder::new()
            .name("viewer video".into())
            .spawn(move || {
                let ask = || on_event(ViewerEvent::KeyframeNeeded);
                let result = render::run(HWND(window as _), &inbox, &picture_size, &ask);
                if let Err(error) = result {
                    on_event(ViewerEvent::Closed(Some(format!("{error:#}"))));
                    post(window, CLOSE, 0);
                }
            })?;
        Ok(Self { window, to_render })
    }

    pub fn video(&self, data: Arc<[u8]>, intact: bool) {
        let _ = self.to_render.send(ToRender::Video { data, intact });
    }

    pub fn cursor(&self, cursor: ToViewer) {
        post_boxed(self.window, SET_CURSOR, cursor);
    }

    pub fn set_title(&self, title: String) {
        post_boxed(self.window, SET_TITLE, title);
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = self.to_render.send(ToRender::Close);
        post(self.window, CLOSE, 0);
    }
}

fn post(window: isize, message: u32, data: isize) -> bool {
    unsafe { PostMessageW(Some(HWND(window as _)), message, WPARAM(0), LPARAM(data)).is_ok() }
}

/// Hands `value` to the window's thread, which frees it.
fn post_boxed<T>(window: isize, message: u32, value: T) {
    let pointer = Box::into_raw(Box::new(value));
    if !post(window, message, pointer as isize) {
        // The window is gone, so nobody else will free it.
        drop(unsafe { Box::from_raw(pointer) });
    }
}

/// Lives on the window's thread.
struct State {
    on_event: OnEvent,
    to_render: Sender<ToRender>,
    picture_size: Arc<AtomicU64>,
    window: Cell<HWND>,
    cursor: Cell<HCURSOR>,
    /// Whether `cursor` is ours to delete.
    owns_cursor: Cell<bool>,
    sequence: Cell<u32>,
    /// The window's place before full screen.
    before_full_screen: Cell<Option<WINDOWPLACEMENT>>,
}

thread_local! {
    /// Windows gives keyboard hooks no way to carry our own data.
    static HOOKED: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

impl State {
    fn new(
        on_event: OnEvent,
        to_render: Sender<ToRender>,
        picture_size: Arc<AtomicU64>,
    ) -> Rc<Self> {
        Rc::new(Self {
            on_event,
            to_render,
            picture_size,
            window: Cell::default(),
            cursor: Cell::new(unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() }),
            owns_cursor: Cell::new(false),
            sequence: Cell::new(0),
            before_full_screen: Cell::new(None),
        })
    }

    fn send(&self, input: ToHost) {
        (self.on_event)(ViewerEvent::Input(input));
    }

    fn position(&self, lparam: LPARAM) -> Position {
        let (x, y) = (lparam.0 as i16, (lparam.0 >> 16) as i16);
        let mut client = RECT::default();
        let _ = unsafe { GetClientRect(self.window.get(), &mut client) };
        let packed = self.picture_size.load(Ordering::Relaxed);
        let window = (client.right as u32, client.bottom as u32);
        let picture = match ((packed >> 32) as u32, packed as u32) {
            (0, _) => window,
            size => size,
        };
        to_remote(fit(picture, window), i32::from(x), i32::from(y))
    }

    fn button(&self, button: Button, down: bool, lparam: LPARAM) {
        unsafe {
            // Keeps a drag going when the mouse leaves the window.
            if down {
                SetCapture(self.window.get());
            } else {
                let _ = ReleaseCapture();
            }
        }
        let at = self.position(lparam);
        self.send(ToHost::Button { button, down, at });
    }

    fn set_cursor(&self, message: ToViewer) {
        let (cursor, owned) = match message {
            ToViewer::CursorHidden => (HCURSOR::default(), false),
            ToViewer::Cursor {
                width,
                height,
                hotspot_x,
                hotspot_y,
                bgra,
            } => match create_cursor((width, height), (hotspot_x, hotspot_y), &bgra) {
                Some(cursor) => (cursor, true),
                None => return,
            },
            ToViewer::Pong { .. }
            | ToViewer::Clipboard { .. }
            | ToViewer::Allowed { .. }
            | ToViewer::Files(_) => return,
        };
        let old = self.cursor.replace(cursor);
        unsafe {
            // Show it now if the mouse is over the picture.
            let mut mouse = POINT::default();
            if GetCursorPos(&mut mouse).is_ok() && WindowFromPoint(mouse) == self.window.get() {
                SetCursor(Some(cursor));
            }
            if self.owns_cursor.replace(owned) {
                let _ = DestroyCursor(old);
            }
        }
    }

    fn toggle_full_screen(&self) {
        let window = self.window.get();
        unsafe {
            if let Some(placement) = self.before_full_screen.take() {
                SetWindowLongPtrW(
                    window,
                    GWL_STYLE,
                    (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize,
                );
                let _ = SetWindowPlacement(window, &placement);
                let same = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED;
                let _ = SetWindowPos(window, None, 0, 0, 0, 0, same);
                return;
            }
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let nearest = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
            if GetWindowPlacement(window, &mut placement).is_err()
                || !GetMonitorInfoW(nearest, &mut monitor).as_bool()
            {
                return;
            }
            self.before_full_screen.set(Some(placement));
            SetWindowLongPtrW(window, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
            let area = monitor.rcMonitor;
            let _ = SetWindowPos(
                window,
                Some(HWND_TOP),
                area.left,
                area.top,
                area.right - area.left,
                area.bottom - area.top,
                SWP_FRAMECHANGED,
            );
        }
    }

    /// Returns whether the key was for the remote PC.
    fn key(&self, message: u32, key: &KBDLLHOOKSTRUCT) -> bool {
        // Keys made by programs, including our own host on this PC, would loop forever.
        if key.flags.contains(LLKHF_INJECTED)
            || unsafe { GetForegroundWindow() } != self.window.get()
        {
            return false;
        }
        let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
        let held = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0;
        if key.vkCode == u32::from(VK_RETURN.0) && held(VK_CONTROL) && held(VK_MENU) {
            if down {
                self.toggle_full_screen();
            }
            return true;
        }
        self.send(ToHost::Key {
            scan_code: key.scanCode as u16,
            extended: key.flags.contains(LLKHF_EXTENDED),
            down,
        });
        true
    }

    /// Returns `None` for messages Windows should handle itself.
    fn handle(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let high = (wparam.0 >> 16) as u16;
        match message {
            WM_MOUSEMOVE => {
                let sequence = self.sequence.get().wrapping_add(1);
                self.sequence.set(sequence);
                let to = self.position(lparam);
                (self.on_event)(ViewerEvent::Pointer(PointerMove { sequence, to }));
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP => {
                self.button(Button::Left, message == WM_LBUTTONDOWN, lparam);
            }
            WM_RBUTTONDOWN | WM_RBUTTONUP => {
                self.button(Button::Right, message == WM_RBUTTONDOWN, lparam);
            }
            WM_MBUTTONDOWN | WM_MBUTTONUP => {
                self.button(Button::Middle, message == WM_MBUTTONDOWN, lparam);
            }
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let button = if high == XBUTTON1 {
                    Button::Back
                } else {
                    Button::Forward
                };
                self.button(button, message == WM_XBUTTONDOWN, lparam);
                return Some(LRESULT(1));
            }
            WM_MOUSEWHEEL => self.send(ToHost::Wheel {
                horizontal: 0,
                vertical: high as i16,
            }),
            WM_MOUSEHWHEEL => self.send(ToHost::Wheel {
                horizontal: high as i16,
                vertical: 0,
            }),
            WM_KILLFOCUS => self.send(ToHost::ReleaseAll),
            WM_DROPFILES => {
                let paths = dropped_files(HDROP(wparam.0 as _));
                (self.on_event)(ViewerEvent::Dropped(paths));
            }
            WM_SETCURSOR if lparam.0 as u32 & 0xFFFF == HTCLIENT => {
                unsafe { SetCursor(Some(self.cursor.get())) };
                return Some(LRESULT(1));
            }
            WM_SIZE => {
                let _ = self.to_render.send(ToRender::Redraw);
            }
            WM_PAINT => {
                unsafe {
                    let _ = ValidateRect(Some(self.window.get()), None);
                }
                let _ = self.to_render.send(ToRender::Redraw);
            }
            SET_CURSOR => self.set_cursor(*unsafe { Box::from_raw(lparam.0 as *mut ToViewer) }),
            SET_TITLE => {
                let title = unsafe { Box::from_raw(lparam.0 as *mut String) };
                let _ = unsafe { SetWindowTextW(self.window.get(), &HSTRING::from(*title)) };
            }
            CLOSE => {
                let _ = unsafe { DestroyWindow(self.window.get()) };
            }
            WM_DESTROY => {
                self.send(ToHost::ReleaseAll);
                let _ = self.to_render.send(ToRender::Close);
                (self.on_event)(ViewerEvent::Closed(None));
                HOOKED.with_borrow_mut(Option::take);
                unsafe { PostQuitMessage(0) };
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

fn dropped_files(drop: HDROP) -> Vec<PathBuf> {
    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, None);
        let paths = (0..count)
            .map(|at| {
                // The length doesn't count the zero at the end.
                let mut path = vec![0; DragQueryFileW(drop, at, None) as usize + 1];
                let length = DragQueryFileW(drop, at, Some(&mut path)) as usize;
                HSTRING::from_wide(&path[..length]).to_os_string().into()
            })
            .collect();
        DragFinish(drop);
        paths
    }
}

fn create_window(title: &HSTRING, state: &Rc<State>) -> Result<HWND> {
    const CLASS: PCWSTR = w!("PopdeskViewer");
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = HINSTANCE::from(GetModuleHandleW(None)?);
        // Fails after the first time, when the class already exists. That's fine.
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: CLASS,
            ..Default::default()
        });

        let mut work = RECT::default();
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut work).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
        let (width, height) = (work.right - work.left, work.bottom - work.top);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            title,
            WS_OVERLAPPEDWINDOW,
            work.left + width / 10,
            work.top + height / 10,
            width * 8 / 10,
            height * 8 / 10,
            None,
            None,
            Some(instance),
            None,
        )?;
        state.window.set(window);
        // The window owns this reference until WM_NCDESTROY.
        SetWindowLongPtrW(window, GWLP_USERDATA, Rc::into_raw(state.clone()) as isize);
        HOOKED.set(Some(state.clone()));
        DragAcceptFiles(window, true);
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetForegroundWindow(window);
        Ok(window)
    }
}

fn pump_messages() {
    unsafe {
        // Lets Alt+Tab and the Windows key reach the other PC. It only acts while
        // this window is in front, and only exists while the window does.
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), None, 0);
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
        if let Ok(hook) = hook {
            let _ = UnhookWindowsHookEx(hook);
        }
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let key = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        // Cloned, so handling a key can't collide with the window closing.
        let state = HOOKED.with_borrow(Clone::clone);
        if state.is_some_and(|state| state.key(wparam.0 as u32, key)) {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *const State;
        if state.is_null() {
            return DefWindowProcW(window, message, wparam, lparam);
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            drop(Rc::from_raw(state));
            return DefWindowProcW(window, message, wparam, lparam);
        }
        (*state)
            .handle(message, wparam, lparam)
            .unwrap_or_else(|| DefWindowProcW(window, message, wparam, lparam))
    }
}

/// Makes a real Windows cursor, so it follows the mouse with no delay at all.
fn create_cursor((width, height): (u16, u16), hotspot: (u16, u16), bgra: &[u8]) -> Option<HCURSOR> {
    let (w, h) = (i32::from(width), i32::from(height));
    // The other PC isn't trusted, so its numbers have to add up.
    if w == 0 || h == 0 || w > 512 || h > 512 || bgra.len() != (w * h * 4) as usize {
        return None;
    }
    unsafe {
        let color = CreateBitmap(w, h, 1, 32, Some(bgra.as_ptr().cast()));
        let mask = CreateBitmap(w, h, 1, 1, None);
        let cursor = CreateIconIndirect(&ICONINFO {
            fIcon: false.into(),
            xHotspot: u32::from(hotspot.0),
            yHotspot: u32::from(hotspot.1),
            hbmMask: mask,
            hbmColor: color,
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        Some(HCURSOR(cursor.ok()?.0))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const GRID: (i32, i32) = (96, 60);

    /// Shrinks part of the screen to a small grid of colours.
    unsafe fn sample(x: i32, y: i32, width: i32, height: i32) -> Vec<u8> {
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, GRID.0, GRID.1);
            let old = SelectObject(memory, bitmap.into());
            SetStretchBltMode(memory, HALFTONE);
            assert!(
                StretchBlt(
                    memory,
                    0,
                    0,
                    GRID.0,
                    GRID.1,
                    Some(screen),
                    x,
                    y,
                    width,
                    height,
                    SRCCOPY
                )
                .as_bool()
            );
            SelectObject(memory, old);
            let mut info = BITMAPINFO::default();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = GRID.0;
            info.bmiHeader.biHeight = -GRID.1;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            let mut pixels = vec![0; (GRID.0 * GRID.1 * 4) as usize];
            let into = Some(pixels.as_mut_ptr().cast());
            GetDIBits(
                memory,
                bitmap,
                0,
                GRID.1 as u32,
                into,
                &mut info,
                DIB_RGB_COLORS,
            );
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
            pixels
        }
    }

    /// Compares an open viewer that shows this very PC with the screen itself.
    pub fn difference_from_the_real_screen() -> f64 {
        difference_from(None)
    }

    /// Compares an open viewer with a single colour, given as blue, green and red.
    pub fn difference_from_colour(colour: [u8; 3]) -> f64 {
        difference_from(Some(colour))
    }

    fn difference_from(colour: Option<[u8; 3]>) -> f64 {
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let window = FindWindowW(w!("PopdeskViewer"), None).unwrap();
            let same = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, same).unwrap();
            std::thread::sleep(std::time::Duration::from_secs(1));
            let mut client = RECT::default();
            GetClientRect(window, &mut client).unwrap();
            let mut corner = POINT::default();
            assert!(ClientToScreen(window, &mut corner).as_bool());
            let (width, height) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let screen = (width as u32, height as u32);
            let area = fit(screen, (client.right as u32, client.bottom as u32));
            let shown = sample(
                corner.x + area.x,
                corner.y + area.y,
                area.width,
                area.height,
            );
            let mut real = sample(0, 0, width, height);
            if let Some([blue, green, red]) = colour {
                let alpha = shown.iter().skip(3).step_by(4);
                for (pixel, alpha) in real.as_chunks_mut().0.iter_mut().zip(alpha) {
                    *pixel = [blue, green, red, *alpha];
                }
            }
            let total: u64 = shown
                .iter()
                .zip(&real)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            total as f64 / (GRID.0 * GRID.1 * 3) as f64
        }
    }

    #[test]
    fn makes_cursors_but_only_from_sensible_data() {
        let cursor = create_cursor((32, 32), (4, 4), &[255; 32 * 32 * 4]).unwrap();
        unsafe { DestroyCursor(cursor).unwrap() };
        assert!(create_cursor((32, 32), (4, 4), &[255; 100]).is_none());
        assert!(create_cursor((0, 0), (0, 0), &[]).is_none());
        assert!(create_cursor((60000, 60000), (0, 0), &[]).is_none());
    }
}
