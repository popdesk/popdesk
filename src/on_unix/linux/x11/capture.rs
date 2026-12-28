//! Copies the screen through memory that is shared with the X server.

use std::cell::Cell;
use std::os::fd::AsFd as _;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use x11rb::NONE;
use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::Event;
use x11rb::protocol::damage::{ConnectionExt as _, Damage, ReportLevel};
use x11rb::protocol::randr::{ConnectionExt as _, NotifyMask};
use x11rb::protocol::shm::{ConnectionExt as _, Seg};
use x11rb::protocol::xfixes::{ConnectionExt as _, CursorNotifyMask, GetCursorImageReply};
use x11rb::protocol::xproto::{ImageFormat, Rectangle};

use super::super::{Monitor, Screen};
use crate::on_unix::video::capture::{Interrupted, Update, cursor_message};
use crate::on_unix::video::{I420, bgra_to_i420};
use crate::protocol::ToViewer;

pub struct Source {
    screen: Screen,
    monitor: Monitor,
    memory: Seg,
    damage: Damage,
    /// The rows that have changed since the last copy, from the first up to the last.
    changed: Option<(u16, u16)>,
    /// Something changed on some monitor, so the X server waits to hear about it.
    is_reported: bool,
    cursor_changed: bool,
}

/// The screen's pixels, in memory that the X server writes to when it's asked.
pub struct Pixels {
    start: NonNull<u8>,
    size: (usize, usize),
    pitch: usize,
    /// The rows that are new since the last `copy_to`.
    fresh: Cell<Option<(u16, u16)>>,
}

impl Pixels {
    pub fn copy_to(&self, target: &mut I420, everything: bool) -> f64 {
        let (width, height) = (self.size.0 & !1, self.size.1 & !1);
        let rows = match self.fresh.take() {
            _ if everything => 0..height,
            // Colours are shared between two rows.
            Some((top, bottom)) => {
                usize::from(top & !1)..usize::from(bottom).next_multiple_of(2).min(height)
            }
            None => return 0.,
        };
        // Every copy has ended before `Source::next` returns, so nobody writes here.
        let bytes = unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.length()) };
        let part = rows.len() as f64 / height as f64;
        bgra_to_i420(bytes, self.pitch, (width, height), rows, target);
        part
    }

    fn add_fresh(&self, rows: (u16, u16)) {
        self.fresh.set(Some(union(self.fresh.get(), rows)));
    }

    #[cfg(test)]
    pub fn to_vec(&self) -> (Vec<u8>, (usize, usize)) {
        let bytes = unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.length()) };
        (bytes.to_vec(), self.size)
    }

    fn length(&self) -> usize {
        self.pitch * self.size.1
    }
}

impl Drop for Pixels {
    fn drop(&mut self) {
        let _ = unsafe { munmap(self.start.as_ptr().cast(), self.length()) };
    }
}

impl Source {
    pub fn new() -> Result<(Self, Pixels, (usize, usize))> {
        let screen = Screen::connect()?;
        let server = &screen.server;
        let depth = server
            .setup()
            .roots
            .iter()
            .find(|s| s.root == screen.root)
            .map_or(0, |s| s.root_depth);
        ensure!(depth >= 24, "the screen has too few colours: {depth} bits");
        // The X server refuses the other requests before it has heard these.
        server.damage_query_version(1, 1)?.reply()?;
        server.xfixes_query_version(5, 0)?.reply()?;
        let shared = server.shm_query_version()?.reply()?;
        ensure!(
            (shared.major_version, shared.minor_version) >= (1, 2),
            "the X server is too old"
        );

        let monitor = screen.main_monitor()?;
        let size = (usize::from(monitor.width), usize::from(monitor.height));
        let pitch = size.0 * 4;
        let length = pitch * size.1;
        let memory = server.generate_id()?;
        let file = server
            .shm_create_segment(memory, length as u32, false)?
            .reply()
            .context("the X server shares no memory with popdesk")?
            .shm_fd;
        let start = unsafe {
            let access = ProtFlags::READ | ProtFlags::WRITE;
            mmap(
                std::ptr::null_mut(),
                length,
                access,
                MapFlags::SHARED,
                &file,
                0,
            )
        }
        .context("couldn't use the X server's memory")?;
        let start = NonNull::new(start.cast()).context("no memory")?;

        let damage = server.generate_id()?;
        server.damage_create(damage, screen.root, ReportLevel::BOUNDING_BOX)?;
        server.xfixes_select_cursor_input(screen.root, CursorNotifyMask::DISPLAY_CURSOR)?;
        server.randr_select_input(screen.root, NotifyMask::SCREEN_CHANGE)?;
        server.flush()?;
        let pixels = Pixels {
            start,
            size,
            pitch,
            fresh: Cell::default(),
        };
        let source = Self {
            screen,
            monitor,
            memory,
            damage,
            changed: Some((0, monitor.height)),
            is_reported: false,
            cursor_changed: true,
        };
        Ok((source, pixels, size))
    }

    /// Waits up to `timeout_ms` for something on the screen to change.
    pub fn next(&mut self, pixels: &Pixels, timeout_ms: u32) -> Result<Update> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        loop {
            while let Some(event) = self.screen.server.poll_for_event()? {
                self.note(&event)?;
            }
            if self.changed.is_some() || self.cursor_changed {
                return self.read(pixels);
            }
            if self.is_reported {
                self.confirm()?;
                self.screen.server.flush()?;
                // More may have arrived together with that.
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !self.wait(left)? {
                return Ok(Update::default());
            }
        }
    }

    /// Returns false if nothing came in time.
    fn wait(&self, at_most: Duration) -> Result<bool> {
        let socket = self.screen.server.stream().as_fd();
        let mut sockets = [PollFd::from_borrowed_fd(socket, PollFlags::IN)];
        let timeout = Timespec::try_from(at_most).ok();
        match poll(&mut sockets, timeout.as_ref()) {
            Ok(ready) => Ok(ready > 0),
            Err(rustix::io::Errno::INTR) => Ok(true),
            Err(error) => Err(error).context("lost the connection to the screen"),
        }
    }

    fn note(&mut self, event: &Event) -> Result<()> {
        match event {
            Event::DamageNotify(damage) => {
                self.is_reported = true;
                if let Some((top, bottom)) = rows(self.monitor, damage.area) {
                    self.changed = Some(union(self.changed, (top, bottom)));
                }
            }
            Event::XfixesCursorNotify(_) => self.cursor_changed = true,
            Event::RandrScreenChangeNotify(_) if self.screen.main_monitor()? != self.monitor => {
                return Err(Interrupted.into());
            }
            _ => {}
        }
        Ok(())
    }

    /// Says that the changes were noticed. Later ones are then reported again.
    fn confirm(&mut self) -> Result<()> {
        self.is_reported = false;
        self.screen
            .server
            .damage_subtract(self.damage, NONE, NONE)?;
        Ok(())
    }

    fn read(&mut self, pixels: &Pixels) -> Result<Update> {
        // Before the copy, so nothing that changes in between is lost.
        self.confirm()?;
        let server = &self.screen.server;
        let cursor = match std::mem::take(&mut self.cursor_changed) {
            true => Some(server.xfixes_get_cursor_image()?),
            false => None,
        };
        let changed = self.changed.take();
        let picture = match changed {
            // Whole rows land exactly where they belong.
            Some((top, bottom)) => Some(server.shm_get_image(
                self.screen.root,
                self.monitor.x,
                self.monitor.y + top as i16,
                self.monitor.width,
                bottom - top,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                self.memory,
                u32::from(top) * u32::from(self.monitor.width) * 4,
            )?),
            None => None,
        };
        let mut update = Update::default();
        if let Some(cursor) = cursor {
            // Without a mouse there's no cursor either.
            update.cursor = cursor.reply().ok().map(read_cursor);
        }
        if let Some(picture) = picture {
            match picture.reply() {
                Ok(_) => {
                    update.picture = true;
                    if let Some(rows) = changed {
                        pixels.add_fresh(rows);
                    }
                }
                // The screen got smaller a moment ago.
                Err(ReplyError::X11Error(_)) => return Err(Interrupted.into()),
                Err(error) => return Err(error).context("screen capture failed"),
            }
        }
        Ok(update)
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let _ = self.screen.server.shm_detach(self.memory);
        let _ = self.screen.server.flush();
    }
}

fn union(rows: Option<(u16, u16)>, more: (u16, u16)) -> (u16, u16) {
    rows.map_or(more, |rows| (rows.0.min(more.0), rows.1.max(more.1)))
}

/// The rows of `monitor` that an area covers.
fn rows(monitor: Monitor, area: Rectangle) -> Option<(u16, u16)> {
    let part = |start: i16, length: u16, from: i16, size: u16| {
        let from = i32::from(from) - i32::from(start);
        let to = (from + i32::from(size)).min(length.into());
        let from = from.max(0);
        (from < to).then_some((from as u16, to as u16))
    };
    part(monitor.x, monitor.width, area.x, area.width)?;
    part(monitor.y, monitor.height, area.y, area.height)
}

fn read_cursor(cursor: GetCursorImageReply) -> ToViewer {
    let pixels = cursor.cursor_image.into_iter().flat_map(u32::to_le_bytes);
    cursor_message(
        (cursor.width, cursor.height),
        (cursor.xhot, cursor.yhot),
        pixels.collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::ConnectionExt as _;

    #[test]
    fn copies_only_the_rows_that_changed() {
        let monitor = Monitor {
            x: 100,
            y: 50,
            width: 800,
            height: 600,
        };
        let area = |x, y, width, height| Rectangle {
            x,
            y,
            width,
            height,
        };
        assert_eq!(rows(monitor, area(100, 50, 800, 600)), Some((0, 600)));
        assert_eq!(rows(monitor, area(0, 0, 200, 60)), Some((0, 10)));
        assert_eq!(rows(monitor, area(850, 640, 500, 500)), Some((590, 600)));
        assert_eq!(rows(monitor, area(0, 0, 50, 900)), None, "another monitor");
        assert_eq!(rows(monitor, area(100, 0, 50, 50)), None);
    }

    #[test]
    #[ignore = "needs a screen"]
    fn notices_changes_and_the_cursor() {
        let (mut capture, pixels, _) = Source::new().unwrap();
        let first = capture.next(&pixels, 1000).unwrap();
        assert!(first.picture && first.cursor.is_some());
        while capture.next(&pixels, 50).unwrap().picture {}
        // A window in a colour that nothing else has.
        let (server, number) = x11rb::connect(None).unwrap();
        let screen = &server.setup().roots[number];
        let window = server.generate_id().unwrap();
        let colour = 0x00_12_34_56;
        let look = x11rb::protocol::xproto::CreateWindowAux::new()
            .background_pixel(colour)
            .override_redirect(1);
        server
            .create_window(
                0,
                window,
                screen.root,
                20,
                30,
                40,
                50,
                0,
                x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
                0,
                &look,
            )
            .unwrap();
        server.map_window(window).unwrap();
        server.flush().unwrap();
        let started = Instant::now();
        let update = capture.next(&pixels, 1000).unwrap();
        println!("noticed after {:?}", started.elapsed());
        assert!(update.picture);
        std::thread::sleep(Duration::from_millis(50));
        let _ = capture.next(&pixels, 50).unwrap();
        let at = 40 * pixels.pitch + 30 * 4;
        let pixel = unsafe { std::slice::from_raw_parts(pixels.start.as_ptr().add(at), 3) };
        assert_eq!(pixel, [0x56, 0x34, 0x12]);
        server.destroy_window(window).unwrap();
        server.flush().unwrap();
    }
}
