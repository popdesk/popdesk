//! Watches what the mouse cursor looks like. macOS doesn't report it, so this looks
//! again and again.

use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;
use objc2_app_kit::NSCursor;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
    kCGColorSpaceSRGB,
};

use crate::on_unix::video::capture::cursor_message;
use crate::protocol::ToViewer;

const LOOK_EVERY: Duration = Duration::from_millis(50);
/// Cursors can be enlarged in the settings, but not this much.
const LARGEST: f64 = 256.;

#[derive(Default)]
pub struct Cursor {
    last: Option<Shape>,
    looked: Option<Instant>,
}

#[derive(PartialEq)]
struct Shape {
    size: (u16, u16),
    hotspot: (u16, u16),
    bgra: Vec<u8>,
}

impl Cursor {
    /// Returns the cursor if it looks different than before.
    pub fn look(&mut self) -> Option<ToViewer> {
        if !self.next_look().is_zero() {
            return None;
        }
        self.looked = Some(Instant::now());
        let shape = autoreleasepool(|_| shape())?;
        if self.last.as_ref() == Some(&shape) {
            return None;
        }
        let message = cursor_message(shape.size, shape.hotspot, shape.bgra.clone());
        self.last = Some(shape);
        Some(message)
    }

    /// How long looking again makes no sense.
    pub fn next_look(&self) -> Duration {
        self.looked
            .map_or(Duration::ZERO, |at| LOOK_EVERY.saturating_sub(at.elapsed()))
    }
}

fn shape() -> Option<Shape> {
    // This still works for the cursors of other programs, unlike `currentCursor`.
    #[allow(deprecated)]
    let cursor = NSCursor::currentSystemCursor()?;
    let image = cursor.image();
    let (size, hotspot) = (image.size(), cursor.hotSpot());
    let length = |points: f64| points.round().clamp(1., LARGEST);
    let (width, height) = (length(size.width), length(size.height));
    let picture =
        unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }?;

    let pitch = width as usize * 4;
    let mut bgra = vec![0u8; pitch * height as usize];
    let colours = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let layout = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
    let context = unsafe {
        CGBitmapContextCreate(
            bgra.as_mut_ptr().cast(),
            width as usize,
            height as usize,
            8,
            pitch,
            Some(&colours),
            layout,
        )
    }?;
    let area = CGRect::new(CGPoint::new(0., 0.), CGSize::new(width, height));
    CGContext::draw_image(Some(&context), area, Some(&picture));
    drop(context);
    let inside = |at: f64, length: f64| at.round().clamp(0., length - 1.) as u16;
    Some(Shape {
        size: (width as u16, height as u16),
        hotspot: (inside(hotspot.x, width), inside(hotspot.y, height)),
        bgra,
    })
}
