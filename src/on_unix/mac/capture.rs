//! Gets the screen from ScreenCaptureKit, which macOS has since version 12.3.

use std::cell::Cell;
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread as _, DefinedClass as _, define_class, msg_send};
use objc2_core_foundation::{CFRetained, CGRect, CGSize};
use objc2_core_graphics::{
    CGMainDisplayID, CGPreflightScreenCaptureAccess, kCGColorSpaceSRGB,
    kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamErrorCode, SCStreamOutput, SCStreamOutputType,
};

use super::cursor::Cursor;
use super::main_monitor;
use crate::on_unix::video::capture::{Interrupted, Picture, Update};
use crate::on_unix::video::encoder::MAX_SIZE;
use crate::on_unix::video::gpu::Gpu;
use crate::on_unix::video::{I420, nv12_to_i420};

const NO_PERMISSION: &str = "macOS doesn't let popdesk see this screen yet. In System Settings, \
     open Privacy & Security, then Screen Recording, switch popdesk on and open it again";
const ANSWER_WITHIN: Duration = Duration::from_secs(10);
const LOOK_AT_MONITOR_EVERY: Duration = Duration::from_millis(500);
const FRAMES_PER_SECOND: i32 = 60;
/// One is shown, one is new and one is being drawn. The others are for hiccups.
const FRAMES_IN_MEMORY: isize = 5;

pub struct Capture {
    pub gpu: Gpu,
    /// In points, as the resolution of a Mac's screen is given. Its pixels are half
    /// as big, which would make every frame four times the work.
    pub size: (u32, u32),
    /// The latest picture of the screen, without the mouse cursor.
    pub picture: Picture,
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    arrivals: Arc<Arrivals>,
    cursor: Cursor,
    monitor: CGRect,
    looked: Instant,
}

/// What the system reports, on threads of its own.
#[derive(Default)]
struct Arrivals {
    state: Mutex<State>,
    news: Condvar,
}

#[derive(Default)]
struct State {
    frame: Option<Frame>,
    stopped: Option<SCStreamErrorCode>,
}

struct Frame(CFRetained<CVPixelBuffer>);

// Any thread may use these buffers, and nobody writes to one that was handed out.
unsafe impl Send for Frame {}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "PopdeskScreenOutput"]
    #[ivars = Arc<Arrivals>]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        unsafe fn arrived(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            _kind: SCStreamOutputType,
        ) {
            // There's only a picture if something has changed.
            if let Some(picture) = unsafe { sample.image_buffer() } {
                self.report(|state| state.frame = Some(Frame(picture)));
            }
        }
    }

    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        unsafe fn stopped(&self, _stream: &SCStream, error: &NSError) {
            let code = SCStreamErrorCode(error.code());
            self.report(|state| state.stopped = Some(code));
        }
    }
);

impl Output {
    fn new(arrivals: Arc<Arrivals>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(arrivals);
        unsafe { msg_send![super(this), init] }
    }

    fn report(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.ivars().state.lock().unwrap());
        self.ivars().news.notify_one();
    }
}

/// The screen's pixels, as brightness and colours.
pub struct Pixels {
    frame: Frame,
    size: (usize, usize),
    is_copied: Cell<bool>,
}

impl Pixels {
    pub fn copy_to(&self, target: &mut I420, everything: bool) -> f64 {
        if self.is_copied.replace(true) && !everything {
            return 0.;
        }
        let buffer = &*self.frame.0;
        let read_only = CVPixelBufferLockFlags::ReadOnly;
        if unsafe { CVPixelBufferLockBaseAddress(buffer, read_only) } != 0 {
            return 0.;
        }
        let plane = |number| {
            let pitch = CVPixelBufferGetBytesPerRowOfPlane(buffer, number);
            let length = pitch * CVPixelBufferGetHeightOfPlane(buffer, number);
            let start = CVPixelBufferGetBaseAddressOfPlane(buffer, number);
            let bytes = match start.is_null() {
                true => &[][..],
                false => unsafe { std::slice::from_raw_parts(start.cast::<u8>(), length) },
            };
            (bytes, pitch)
        };
        let changed = nv12_to_i420(plane(0), plane(1), self.size, everything, target);
        unsafe { CVPixelBufferUnlockBaseAddress(buffer, read_only) };
        changed
    }
}

impl Capture {
    pub fn new() -> Result<Self> {
        if !CGPreflightScreenCaptureAccess() {
            super::ask_for_permissions();
            bail!(NO_PERMISSION);
        }
        let monitor = main_monitor();
        let size = picture_size(monitor.size);
        let content = shareable_content()?;
        let id = CGMainDisplayID();
        let displays = unsafe { content.displays() };
        let display = displays.iter().find(|d| unsafe { d.displayID() } == id);
        let display = display.context("there's no monitor")?;

        let arrivals = Arc::new(Arrivals::default());
        let output = Output::new(arrivals.clone());
        let stream = unsafe {
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::new(),
            );
            let settings = SCStreamConfiguration::new();
            settings.setWidth(size.0 as usize);
            settings.setHeight(size.1 as usize);
            settings.setMinimumFrameInterval(CMTime::new(1, FRAMES_PER_SECOND));
            settings.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            settings.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
            settings.setColorSpaceName(kCGColorSpaceSRGB);
            settings.setQueueDepth(FRAMES_IN_MEMORY);
            // The viewer draws it, so that it moves without any delay.
            settings.setShowsCursor(false);
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &settings,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        let queue = DispatchQueue::new("popdesk.screen", None);
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        }
        .map_err(|error| describe(&error))?;
        wait_for(|done| unsafe { stream.startCaptureWithCompletionHandler(Some(done)) })?;
        Ok(Self {
            gpu: Gpu,
            size,
            // The real one follows in a moment.
            picture: Picture::Plain {
                size,
                colour: [0; 3],
            },
            stream,
            _output: output,
            arrivals,
            cursor: Cursor::default(),
            monitor,
            looked: Instant::now(),
        })
    }

    /// Waits up to `timeout_ms` for something on the screen to change.
    pub fn next(&mut self, timeout_ms: u32) -> Result<Update> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.into());
        loop {
            if self.looked.elapsed() > LOOK_AT_MONITOR_EVERY {
                self.looked = Instant::now();
                if main_monitor() != self.monitor {
                    return Err(Interrupted.into());
                }
            }
            let mut update = Update {
                picture: false,
                cursor: self.cursor.look(),
            };
            let mut state = self.arrivals.state.lock().unwrap();
            let left = deadline.saturating_duration_since(Instant::now());
            if state.frame.is_none() && state.stopped.is_none() && update.cursor.is_none() {
                let wait = left.min(self.cursor.next_look());
                state = self.arrivals.news.wait_timeout(state, wait).unwrap().0;
            }
            match state.stopped {
                Some(SCStreamErrorCode::UserStopped) => {
                    bail!("screen sharing was switched off in the menu bar")
                }
                Some(_) => return Err(Interrupted.into()),
                None => {}
            }
            if let Some(frame) = state.frame.take() {
                self.picture = Picture::Screen(Pixels {
                    frame,
                    size: (self.size.0 as usize, self.size.1 as usize),
                    is_copied: Cell::new(false),
                });
                update.picture = true;
            }
            drop(state);
            if update.picture || update.cursor.is_some() || Instant::now() >= deadline {
                return Ok(update);
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Until it's done, the system may still use what's dropped after this.
        let _ =
            wait_for(|done| unsafe { self.stream.stopCaptureWithCompletionHandler(Some(done)) });
    }
}

/// Even numbers that the video encoder can take.
fn picture_size(monitor: CGSize) -> (u32, u32) {
    let (width, height) = (monitor.width.max(2.), monitor.height.max(2.));
    let (most, least) = (f64::from(MAX_SIZE.0), f64::from(MAX_SIZE.1));
    let scale = (most / width.max(height)).min(least / width.min(height));
    let even = |length: f64| (length * scale.min(1.)).round() as u32 & !1;
    (even(width), even(height))
}

fn shareable_content() -> Result<Retained<SCShareableContent>> {
    let (sender, answer) = channel();
    let done = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let content = unsafe { Retained::retain(content) };
            let _ = sender.send(content.ok_or_else(|| describe_or_unknown(error)));
        },
    );
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&done) };
    answer
        .recv_timeout(ANSWER_WITHIN)
        .context("macOS didn't answer")?
}

/// Runs something that calls a block when it's done, with an error or without.
fn wait_for(start: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<()> {
    let (sender, answer) = channel();
    let done = RcBlock::new(move |error: *mut NSError| {
        let result = match error.is_null() {
            true => Ok(()),
            false => Err(describe_or_unknown(error)),
        };
        let _ = sender.send(result);
    });
    start(&done);
    answer
        .recv_timeout(ANSWER_WITHIN)
        .context("macOS didn't answer")?
}

fn describe_or_unknown(error: *mut NSError) -> anyhow::Error {
    match unsafe { error.as_ref() } {
        Some(error) => describe(error),
        None => anyhow!("screen capture doesn't work"),
    }
}

fn describe(error: &NSError) -> anyhow::Error {
    match SCStreamErrorCode(error.code()) {
        SCStreamErrorCode::UserDeclined => anyhow!(NO_PERMISSION),
        code => anyhow!(
            "screen capture doesn't work: {} ({})",
            error.localizedDescription(),
            code.0
        ),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use openh264::formats::YUVSource as _;

    #[test]
    fn pictures_fit_the_encoder() {
        assert_eq!(picture_size(CGSize::new(1512., 982.)), (1512, 982));
        assert_eq!(picture_size(CGSize::new(1511., 983.)), (1510, 982));
        assert_eq!(picture_size(CGSize::new(5120., 2880.)), (3840, 2160));
        assert_eq!(picture_size(CGSize::new(2880., 5120.)), (2160, 3840));
        assert_eq!(picture_size(CGSize::new(0., 0.)), (2, 2));
    }

    fn capture_with_a_picture() -> Capture {
        let mut capture = Capture::new().unwrap();
        while !capture.next(3000).unwrap().picture {}
        capture
    }

    /// The main screen's pixels: blue, green, red and an unused one.
    pub fn screen_pixels() -> (Vec<u8>, (usize, usize)) {
        let capture = capture_with_a_picture();
        let mut picture = I420::default();
        capture.picture.copy_to(&mut picture, true);
        let (width, height) = picture.dimensions();
        let mut bgra = Vec::with_capacity(width * height * 4);
        for row in 0..height {
            for column in 0..width {
                let colour = row / 2 * (width / 2) + column / 2;
                let y = 1.1644 * (f64::from(picture.y()[row * width + column]) - 16.);
                let u = f64::from(picture.u()[colour]) - 128.;
                let v = f64::from(picture.v()[colour]) - 128.;
                let (b, r) = (y + 2.1124 * u, y + 1.7927 * v);
                let g = y - 0.2132 * u - 0.5329 * v;
                bgra.extend([b as u8, g as u8, r as u8, 0]);
            }
        }
        (bgra, (width, height))
    }

    #[test]
    #[ignore = "needs a screen"]
    fn notices_changes_and_the_cursor() {
        let mut capture = Capture::new().unwrap();
        let (mut picture, mut cursor) = (false, false);
        let started = Instant::now();
        while !(picture && cursor) && started.elapsed() < Duration::from_secs(5) {
            let update = capture.next(100).unwrap();
            picture |= update.picture;
            cursor |= update.cursor.is_some();
        }
        assert!(picture && cursor, "picture: {picture}, cursor: {cursor}");
        println!("{:?} after {:?}", capture.size, started.elapsed());
        let mut target = I420::default();
        assert_eq!(capture.picture.copy_to(&mut target, true), 1.);
        assert_eq!(capture.picture.copy_to(&mut target, false), 0.);
        assert!(
            target.y().iter().any(|y| *y != target.y()[0]),
            "all one colour"
        );
    }
}
