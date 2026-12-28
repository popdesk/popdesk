//! The window that shows the other PC and sends it your mouse and keyboard.
//!
//! It's a second copy of this program. macOS only lets a program's first thread
//! open windows, and that one draws the main window. This way, nothing the rest of
//! the app does can delay a frame or a key press either.

mod render;
mod window;
mod wire;

use std::io::BufReader;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};

use crate::protocol::{PointerMove, ToHost, ToViewer};
pub use window::run as run_window;
use wire::{FromWindow, ToWindow};

/// Tells the program to be the window instead of the whole app.
pub const WINDOW: &str = "--picture-window";
const CLOSE_WITHIN: Duration = Duration::from_secs(3);

/// The process numbers of open windows.
static WINDOWS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn is_window(process: u32) -> bool {
    WINDOWS.lock().unwrap().contains(&process)
}

pub enum ViewerEvent {
    Input(ToHost),
    Pointer(PointerMove),
    KeyframeNeeded,
    /// The user dropped files on the picture.
    Dropped(Vec<PathBuf>),
    /// The window is gone, with the reason if it wasn't the user's choice.
    Closed(Option<String>),
}

/// A handle to the window. It closes when this is dropped.
pub struct Viewer {
    to_window: Sender<ToWindow>,
    closing: Arc<AtomicBool>,
}

impl Viewer {
    pub fn open(
        title: &str,
        on_event: impl Fn(ViewerEvent) + Send + Sync + 'static,
    ) -> Result<Self> {
        let mut process = Command::new(program()?)
            .args([WINDOW, title])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("the window didn't open")?;
        let mut stdin = process.stdin.take().context("no way into the window")?;
        let stdout = process.stdout.take().context("no way out of the window")?;
        WINDOWS.lock().unwrap().push(process.id());

        let (to_window, inbox) = channel::<ToWindow>();
        std::thread::Builder::new()
            .name("to viewer window".into())
            .spawn(move || {
                while let Ok(message) = inbox.recv() {
                    if message.write(&mut stdin).is_err() {
                        break;
                    }
                }
                // The window closes when nothing more can come.
                drop(stdin);
                finish(process);
            })?;

        let closing = Arc::new(AtomicBool::new(false));
        let expected = closing.clone();
        std::thread::Builder::new()
            .name("from viewer window".into())
            .spawn(move || {
                let mut stdout = BufReader::new(stdout);
                while let Ok(event) = FromWindow::read(&mut stdout) {
                    on_event(match event {
                        FromWindow::Input(input) => ViewerEvent::Input(input),
                        FromWindow::Pointer(to) => ViewerEvent::Pointer(to),
                        FromWindow::KeyframeNeeded => ViewerEvent::KeyframeNeeded,
                        FromWindow::Dropped(paths) => ViewerEvent::Dropped(
                            paths
                                .into_iter()
                                .map(|path| std::ffi::OsString::from_vec(path).into())
                                .collect(),
                        ),
                        FromWindow::Closed(reason) => {
                            on_event(ViewerEvent::Closed(reason));
                            return;
                        }
                    });
                }
                let crashed = !expected.load(Ordering::Relaxed);
                let reason = crashed.then(|| "the window stopped working".to_owned());
                on_event(ViewerEvent::Closed(reason));
            })?;
        Ok(Self { to_window, closing })
    }

    pub fn video(&self, data: Arc<[u8]>, intact: bool) {
        let _ = self.to_window.send(ToWindow::Video { data, intact });
    }

    pub fn cursor(&self, cursor: ToViewer) {
        let _ = self.to_window.send(ToWindow::Cursor(cursor));
    }

    pub fn set_title(&self, title: String) {
        let _ = self.to_window.send(ToWindow::Title(title));
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // The threads notice by themselves that nothing more comes.
        self.closing.store(true, Ordering::Relaxed);
    }
}

fn finish(mut process: Child) {
    let asked = Instant::now();
    while let Ok(None) = process.try_wait() {
        if asked.elapsed() > CLOSE_WITHIN {
            let _ = process.kill();
            let _ = process.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    WINDOWS.lock().unwrap().retain(|id| *id != process.id());
}

fn program() -> Result<PathBuf> {
    let me = std::env::current_exe().context("couldn't find this program's file")?;
    // Tests are another program, some folders below the real one.
    #[cfg(test)]
    let me = me
        .ancestors()
        .map(|folder| folder.join("popdesk"))
        .find(|program| program.is_file())
        .context("run `cargo build` first")?;
    Ok(me)
}

#[cfg(test)]
pub mod tests {
    use crate::area::fit;
    use crate::on_unix::system::capture::tests::screen_pixels;
    use crate::on_unix::system::windows::tests::picture_window;

    const GRID: (usize, usize) = (96, 60);

    /// Shrinks part of the screen to a small grid of colours.
    fn sample(
        (pixels, size): &(Vec<u8>, (usize, usize)),
        (x, y, width, height): (usize, usize, usize, usize),
    ) -> Vec<[u8; 3]> {
        let mut grid = Vec::new();
        for row in 0..GRID.1 {
            for column in 0..GRID.0 {
                let (left, right) = (column * width / GRID.0, (column + 1) * width / GRID.0);
                let (top, bottom) = (row * height / GRID.1, (row + 1) * height / GRID.1);
                let (mut sum, mut count) = ([0; 3], 0);
                for y in y + top..y + bottom.max(top + 1) {
                    for x in x + left..x + right.max(left + 1) {
                        let at = (y.min(size.1 - 1) * size.0 + x.min(size.0 - 1)) * 4;
                        for (sum, part) in sum.iter_mut().zip(&pixels[at..at + 3]) {
                            *sum += u32::from(*part);
                        }
                        count += 1;
                    }
                }
                grid.push(sum.map(|sum| (sum / count) as u8));
            }
        }
        grid
    }

    /// Where the picture is on the screen.
    fn picture_area(screen: (usize, usize)) -> (usize, usize, usize, usize) {
        let (left, top, width, height) = picture_window();
        let area = fit((screen.0 as u32, screen.1 as u32), (width, height));
        (
            (left + area.x) as usize,
            (top + area.y) as usize,
            area.width as usize,
            area.height as usize,
        )
    }

    fn difference(one: &[[u8; 3]], other: &[[u8; 3]]) -> f64 {
        let parts = one.as_flattened().iter().zip(other.as_flattened());
        let sum: u64 = parts.map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        sum as f64 / (one.len() * 3) as f64
    }

    /// How far the open viewer's picture is from the screen it shows, from 0 to 255.
    pub fn difference_from_the_real_screen() -> f64 {
        let screen = screen_pixels();
        let whole = sample(&screen, (0, 0, screen.1.0, screen.1.1));
        let shown = sample(&screen, picture_area(screen.1));
        difference(&whole, &shown)
    }

    /// `colour` is blue, green and red.
    pub fn difference_from_colour(colour: [u8; 3]) -> f64 {
        let screen = screen_pixels();
        let shown = sample(&screen, picture_area(screen.1));
        difference(&vec![colour; shown.len()], &shown)
    }
}
