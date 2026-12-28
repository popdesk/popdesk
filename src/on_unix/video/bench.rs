//! Measures how long video takes on this computer: `popdesk --bench-video`.

use std::time::{Duration, Instant};

use anyhow::Result;

use super::capture::Picture;
use super::decoder::Decoder;
use super::encoder::Encoder;
use super::gpu::Gpu;

const FRAMES: u32 = 60;

pub fn run() -> Result<()> {
    for size in [(1280, 720), (1920, 1080), (2560, 1440)] {
        let mut encoder = Encoder::new(&Gpu, size, 60, 8_000_000)?;
        let mut decoder = Decoder::new()?;
        let (mut encoding, mut decoding, mut bytes) = (Duration::ZERO, Duration::ZERO, 0);
        for number in 0..FRAMES {
            // The whole picture changes every time, which is the worst case.
            let shade = (number * 3) as u8;
            let colour = [shade, 255 - shade, shade / 2];
            let started = Instant::now();
            let data = encoder.encode(&Picture::Plain { size, colour }, number == 0)?;
            encoding += started.elapsed();
            bytes += data.len();
            let started = Instant::now();
            decoder.decode(&data, |_| {});
            decoding += started.elapsed();
        }
        println!(
            "{} x {}: encoding {:.1} ms, decoding {:.1} ms, {} bytes per frame",
            size.0,
            size.1,
            encoding.as_secs_f64() * 1000. / f64::from(FRAMES),
            decoding.as_secs_f64() * 1000. / f64::from(FRAMES),
            bytes / FRAMES as usize,
        );
    }
    Ok(())
}
