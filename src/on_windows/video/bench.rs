//! `popdesk --bench-video`: how long this PC takes to encode and decode a frame.
//!
//! It uses generated pictures, not the screen, and compares what comes out with
//! what went in, so a fast but broken pipeline can't look good.

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::capture::Capture;
use super::decoder::Decoder;
use super::encoder::Encoder;
use super::gpu::{self, Gpu, Reader};
use crate::h264::unit_types;

const SIZES: [(u32, u32); 2] = [(1920, 1080), (2560, 1600)];
const FPS: u32 = 60;
const BITRATE: u32 = 20_000_000;
const FRAMES: usize = 200;
/// The first frames include one-off driver setup.
const WARM_UP: usize = 20;
const PATTERNS: usize = 8;

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Normal,
    /// The encoder breaks halfway, like when a graphics driver restarts.
    HardwareFails,
}

pub fn run() -> Result<()> {
    gpu::init_thread()?;
    match measure_capture() {
        Ok(report) => println!("{report}"),
        Err(error) => println!("screen capture: not usable: {error:#}"),
    }

    let mut gpus: Vec<Gpu> = Vec::new();
    for adapter in gpu::adapters()? {
        let gpu = Gpu::new(&adapter)?;
        // Virtual displays can list the same card twice.
        if !gpus.iter().any(|g| g.name == gpu.name) {
            gpus.push(gpu);
        }
    }
    let without_card = Gpu::software()?;
    if !gpus.iter().any(|g| g.name == without_card.name) {
        gpus.push(without_card);
    }

    for size in SIZES {
        println!("\n{}x{}", size.0, size.1);
        let pictures: Vec<Vec<u8>> = (0..PATTERNS).map(|n| picture(size, n)).collect();
        for gpu in &gpus {
            report(gpu, size, &pictures, Scenario::Normal);
        }
        report(&gpus[0], size, &pictures, Scenario::HardwareFails);
    }
    Ok(())
}

fn report(gpu: &Gpu, size: (u32, u32), pictures: &[Vec<u8>], scenario: Scenario) {
    let note = match scenario {
        Scenario::Normal => "",
        Scenario::HardwareFails => " (encoder breaks halfway)",
    };
    match measure(gpu, size, pictures, scenario) {
        Ok(report) => println!("  {}{note}\n    {report}", gpu.name),
        Err(error) => println!("  {}{note}\n    FAILED: {error:#}", gpu.name),
    }
}

/// Times real screen updates for two seconds. The pictures never leave the graphics card.
fn measure_capture() -> Result<String> {
    let mut capture = Capture::new()?;
    let (mut times, mut cursors) = (Vec::new(), 0);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        let update = capture.next(100)?;
        let received = Instant::now();
        if update.picture {
            capture.gpu.wait_until_done()?;
            times.push(received.elapsed());
        }
        cursors += usize::from(update.cursor.is_some());
    }
    ensure!(!times.is_empty(), "no picture arrived");
    let (width, height) = capture.size;
    Ok(format!(
        "screen capture on {}: {width}x{height}, {} pictures and {cursors} cursor changes in 2 s, copy {}",
        capture.gpu.name,
        times.len(),
        summary(&mut times),
    ))
}

fn measure(
    gpu: &Gpu,
    size: (u32, u32),
    pictures: &[Vec<u8>],
    scenario: Scenario,
) -> Result<String> {
    let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    let textures = pictures
        .iter()
        .map(|pixels| {
            let texture = gpu.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, bind)?;
            let (data, row) = (pixels.as_ptr().cast(), size.0 * 4);
            unsafe {
                gpu.context
                    .UpdateSubresource(&texture, 0, None, data, row, 0)
            };
            Ok(texture)
        })
        .collect::<Result<Vec<_>>>()?;

    let mut encoder = Encoder::new(gpu, size, FPS, BITRATE)?;
    let mut decoder = Decoder::new(gpu)?;
    gpu.wait_until_done()?;

    let (mut encode, mut decode) = (Vec::new(), Vec::new());
    let (mut bytes, mut late, mut last_shown) = (0, 0, 0);
    for n in 0..FRAMES {
        let halfway = n == FRAMES / 2;
        if halfway && scenario == Scenario::HardwareFails {
            encoder.switch_to_software("simulated failure".into())?;
        }
        let started = Instant::now();
        let data = encoder.encode(&textures[n % PATTERNS], halfway)?;
        let encoded = Instant::now();
        if halfway {
            let units: Vec<u8> = unit_types(&data).collect();
            ensure!(
                units.contains(&7) && units.contains(&5),
                "keyframe request ignored: {units:?}"
            );
        }

        if decoder.decode(&data)? {
            last_shown = n;
        } else {
            late += 1;
        }
        ensure!(
            !decoder.take_keyframe_request(),
            "frame {n} couldn't be decoded"
        );
        gpu.wait_until_done()?;
        if n >= WARM_UP {
            encode.push(encoded - started);
            decode.push(encoded.elapsed());
            bytes += data.len();
        }
    }

    let (texture, shown_size) = decoder.picture().context("nothing was decoded")?;
    ensure!(shown_size == size, "decoded size is {shown_size:?}");
    let error = Reader::new(gpu, size)?.read(gpu, texture, |pixels, pitch| {
        average_error(&pictures[last_shown % PATTERNS], pixels, pitch, size)
    })?;
    ensure!(
        error < 12.0,
        "the picture came out wrong (average error {error:.1} of 255)"
    );
    Ok(format!(
        "encode {}, decode {} [{}], {:.0} KB/frame, {late} late, picture error {error:.1}/255\n    {}",
        summary(&mut encode),
        summary(&mut decode),
        if decoder.is_hardware() {
            "hardware"
        } else {
            "software"
        },
        bytes as f64 / (FRAMES - WARM_UP) as f64 / 1000.0,
        encoder.description(),
    ))
}

fn summary(times: &mut [Duration]) -> String {
    times.sort();
    let ms = |at: usize| times[at].as_secs_f64() * 1000.0;
    format!(
        "{:.1} ms (99%: {:.1})",
        ms(times.len() / 2),
        ms(times.len() * 99 / 100)
    )
}

/// Something like a desktop: flat panels, sharp lines like text, and a moving window.
fn picture((width, height): (u32, u32), step: usize) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    let window = 200 + step as u32 * 24;
    for y in 0..height {
        for x in 0..width {
            let in_window = (window..window + 700).contains(&x) && (150..750).contains(&y);
            let text = y % 20 < 12 && (x / 3 + y / 20 * 7) % 5 < 2;
            let (b, g, r) = match (in_window, text) {
                (true, true) => (40, 40, 40),
                (true, false) => (245, 245, 245),
                (false, true) if x % 900 < 500 => (170, 160, 150),
                _ => (90, (x * 120 / width) as u8, (y * 120 / height) as u8),
            };
            pixels.extend([b, g, r, 255]);
        }
    }
    pixels
}

fn average_error(want: &[u8], got: &[u8], pitch: usize, (width, height): (u32, u32)) -> f64 {
    let total: u64 = want
        .chunks_exact(width as usize * 4)
        .zip(got.chunks(pitch))
        .flat_map(|(want, got)| want.iter().zip(got))
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    // Every fourth byte is opacity, which never differs.
    total as f64 / f64::from(width * height * 3)
}

impl Gpu {
    /// Waits for all queued GPU work, so timings include it.
    fn wait_until_done(&self) -> Result<()> {
        unsafe {
            let mut query = None;
            let desc = D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            };
            self.device.CreateQuery(&desc, Some(&mut query))?;
            let query = query.context("no query")?;
            self.context.End(&query);
            self.context.Flush();
            let started = Instant::now();
            let mut done = windows::core::BOOL(0);
            while !done.as_bool() {
                self.context
                    .GetData(&query, Some((&raw mut done).cast()), 4, 0)?;
                ensure!(
                    started.elapsed() < Duration::from_secs(2),
                    "the graphics card is stuck"
                );
                std::hint::spin_loop();
            }
            Ok(())
        }
    }
}
