//! Decodes H.264 on the processor.

use anyhow::{Context as _, Result};
use openh264::formats::YUVSource;

pub struct Decoder {
    inner: openh264::decoder::Decoder,
}

/// One part of a picture. `pitch` is the bytes per row.
pub struct Plane<'a> {
    pub pixels: &'a [u8],
    pub pitch: u32,
    pub size: (u32, u32),
}

impl Decoder {
    pub fn new() -> Result<Self> {
        let inner = openh264::decoder::Decoder::new().context("couldn't start the decoder")?;
        Ok(Self { inner })
    }

    /// Calls `show` with the brightness and the two colour parts of the picture.
    /// Returns false if the decoder lost its way and needs a keyframe.
    pub fn decode(&mut self, data: &[u8], show: impl FnOnce([Plane; 3])) -> bool {
        match self.inner.decode(data) {
            Ok(Some(picture)) => {
                let (width, height) = picture.dimensions();
                let (width, height) = (width as u32, height as u32);
                let pitches = picture.strides();
                let half = (width.div_ceil(2), height.div_ceil(2));
                let plane = |pixels, pitch: usize, size| Plane {
                    pixels,
                    pitch: pitch as u32,
                    size,
                };
                show([
                    plane(picture.y(), pitches.0, (width, height)),
                    plane(picture.u(), pitches.1, half),
                    plane(picture.v(), pitches.2, half),
                ]);
                true
            }
            // Only the stream's header, for example.
            Ok(None) => true,
            Err(_) => false,
        }
    }
}
