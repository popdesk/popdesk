//! The parts of the pipeline that run on the processor, for PCs whose graphics
//! card has no usable video hardware: old PCs, virtual machines, broken drivers.

use std::mem::ManuallyDrop;

use anyhow::{Context as _, Result};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use super::encoder::{apply_settings, encoded_type, read_bytes, video_type};

/// More threads than this gain little, and the PC is also busy being used.
const MAX_THREADS: usize = 4;

/// Windows' own H.264 encoder, which works on any PC.
pub struct SoftwareEncoder {
    transform: IMFTransform,
    pub codec: ICodecAPI,
    fps: u32,
    frames: i64,
}

impl SoftwareEncoder {
    pub fn new(size: (u32, u32), fps: u32, bits_per_second: u32) -> Result<Self> {
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)
                    .context("Windows' H.264 encoder is missing")?;
            let codec: ICodecAPI = transform.cast()?;
            apply_settings(&codec, fps, bits_per_second);
            // 0 is fastest. A late frame is worse than a slightly softer one.
            let _ = codec.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &VARIANT::from(0u32));

            let profile = eAVEncH264VProfile_Main;
            let output = encoded_type(size, fps, bits_per_second, profile)?;
            transform
                .SetOutputType(0, &output, 0)
                .context("Windows' encoder refused this screen size")?;
            transform
                .SetInputType(0, &video_type(&MFVideoFormat_NV12, size, fps)?, 0)
                .context("Windows' encoder refused NV12 frames")?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                codec,
                fps,
                frames: 0,
            })
        }
    }

    pub fn encode(&mut self, nv12: &[u8], keyframe: bool) -> Result<Vec<u8>> {
        unsafe {
            if keyframe {
                self.codec
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            let sample = sample_from(nv12)?;
            let duration = 10_000_000 / i64::from(self.fps);
            sample.SetSampleTime(self.frames * duration)?;
            sample.SetSampleDuration(duration)?;
            self.frames += 1;
            self.transform.ProcessInput(0, &sample, 0)?;

            let mut data = Vec::new();
            while let Some(sample) = take_output(&self.transform)? {
                data.extend(read_bytes(&sample)?);
            }
            Ok(data)
        }
    }
}

/// Copies bytes into a buffer Media Foundation can read.
pub fn sample_from(data: &[u8]) -> Result<IMFSample> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
        let mut target = std::ptr::null_mut();
        buffer.Lock(&mut target, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(data.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

/// Takes one finished frame from a codec, or `None` if it needs more input.
/// Fails with `MF_E_TRANSFORM_STREAM_CHANGE` when the output format must be chosen again.
pub fn take_output(transform: &IMFTransform) -> windows::core::Result<Option<IMFSample>> {
    unsafe {
        let info = transform.GetOutputStreamInfo(0)?;
        let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
        let sample = if info.dwFlags & provides == 0 {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
            Some(sample)
        } else {
            None
        };
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        };
        let mut status = 0;
        let result = transform.ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
        let sample = ManuallyDrop::into_inner(output.pSample);
        ManuallyDrop::drop(&mut output.pEvents);
        match result {
            Ok(()) => Ok(sample),
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2).min(MAX_THREADS))
}

/// Rows per thread. Always even, because NV12 shares colour between row pairs.
fn band(height: usize) -> usize {
    height.div_ceil(threads()).next_multiple_of(2)
}

/// Screen colours to NV12, BT.709 limited range. `pitch` is the bytes per input row.
pub fn bgra_to_nv12(
    bgra: &[u8],
    pitch: usize,
    (width, height): (usize, usize),
    nv12: &mut Vec<u8>,
) {
    nv12.resize(width * height * 3 / 2, 0);
    let (luma, chroma) = nv12.split_at_mut(width * height);
    let rows = band(height);
    std::thread::scope(|scope| {
        let bands = luma
            .chunks_mut(rows * width)
            .zip(chroma.chunks_mut(rows / 2 * width))
            .zip(bgra.chunks(rows * pitch));
        for ((luma, chroma), bgra) in bands {
            scope.spawn(move || {
                for (y, row) in luma.chunks_exact_mut(width).enumerate() {
                    let pixels = bgra[y * pitch..][..width * 4].as_chunks::<4>().0;
                    for (out, &[b, g, r, _]) in row.iter_mut().zip(pixels) {
                        let sum = 47 * u32::from(r) + 157 * u32::from(g) + 16 * u32::from(b);
                        *out = (16 + ((sum + 128) >> 8)) as u8;
                    }
                }
                for (y, row) in chroma.chunks_exact_mut(width).enumerate() {
                    let top = bgra[y * 2 * pitch..][..width * 4].as_chunks::<8>().0;
                    let bottom = bgra[(y * 2 + 1) * pitch..][..width * 4].as_chunks::<8>().0;
                    for ((out, a), c) in row.as_chunks_mut::<2>().0.iter_mut().zip(top).zip(bottom)
                    {
                        let sum = |i: usize| {
                            i32::from(a[i])
                                + i32::from(a[i + 4])
                                + i32::from(c[i])
                                + i32::from(c[i + 4])
                        };
                        let (b, g, r) = (sum(0), sum(1), sum(2));
                        // Sums of 4 pixels, so shift by 8 + 2.
                        out[0] = (128 + ((-26 * r - 86 * g + 112 * b + 512) >> 10)) as u8;
                        out[1] = (128 + ((112 * r - 102 * g - 10 * b + 512) >> 10)) as u8;
                    }
                }
            });
        }
    });
}

/// NV12 back to screen colours. `stride` and `lines` describe the padded input.
pub fn nv12_to_bgra(
    nv12: &[u8],
    (stride, lines): (usize, usize),
    (width, height): (usize, usize),
    bgra: &mut Vec<u8>,
) {
    bgra.resize(width * height * 4, 255);
    let (luma, chroma) = nv12.split_at(stride * lines);
    let rows = band(height);
    std::thread::scope(|scope| {
        for (index, bgra) in bgra.chunks_mut(rows * width * 4).enumerate() {
            scope.spawn(move || {
                for (y, row) in bgra.chunks_exact_mut(width * 4).enumerate() {
                    let y = index * rows + y;
                    let luma = &luma[y * stride..][..width];
                    let chroma = &chroma[y / 2 * stride..][..width];
                    let pairs = luma
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .zip(chroma.as_chunks::<2>().0);
                    for (out, (luma, &[u, v])) in row.as_chunks_mut::<8>().0.iter_mut().zip(pairs) {
                        let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
                        for (i, &y) in luma.iter().enumerate() {
                            let y = 298 * (i32::from(y) - 16) + 128;
                            let clamp = |value: i32| (value >> 8).clamp(0, 255) as u8;
                            out[i * 4] = clamp(y + 541 * u);
                            out[i * 4 + 1] = clamp(y - 55 * u - 136 * v);
                            out[i * 4 + 2] = clamp(y + 459 * v);
                            out[i * 4 + 3] = 255;
                        }
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_survive_a_round_trip() {
        // Padded rows, and a height that doesn't divide evenly between threads.
        let (width, height, pitch) = (16, 38, 16 * 4 + 12);
        let colors = [
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            [0, 0, 255, 255],
            [0, 255, 0, 255],
            [255, 0, 0, 255],
            [128, 128, 128, 255],
            [200, 120, 40, 255],
        ];
        let color = |x: usize, y: usize| colors[(x / 2 + y / 2 * 3) % colors.len()];
        let mut screen = vec![7; pitch * height];
        for y in 0..height {
            for x in 0..width {
                screen[y * pitch + x * 4..][..4].copy_from_slice(&color(x, y));
            }
        }

        let (mut nv12, mut back) = (Vec::new(), Vec::new());
        bgra_to_nv12(&screen, pitch, (width, height), &mut nv12);
        assert_eq!(nv12.len(), width * height * 3 / 2);
        nv12_to_bgra(&nv12, (width, height), (width, height), &mut back);
        for y in 0..height {
            for x in 0..width {
                let got = &back[(y * width + x) * 4..][..4];
                for (got, want) in got.iter().zip(color(x, y)) {
                    assert!(
                        got.abs_diff(want) <= 4,
                        "pixel {x},{y}: {got} instead of {want}"
                    );
                }
            }
        }
    }

    #[test]
    fn black_and_white_use_the_video_range() {
        let mut nv12 = Vec::new();
        let screen: Vec<u8> = [[0u8; 8], [255; 8]].concat();
        bgra_to_nv12(&screen, 8, (2, 2), &mut nv12);
        assert_eq!(nv12[..4], [16, 16, 235, 235]);
        assert_eq!(nv12[4..], [128, 128]);
    }

    #[test]
    fn leaves_out_the_padding_decoders_add() {
        let (width, height, stride, lines) = (4, 2, 16, 16);
        let mut nv12 = vec![235; stride * lines];
        nv12.extend(vec![128; stride * lines / 2]);
        for y in 0..height {
            nv12[y * stride..][..width].fill(16);
        }
        let mut bgra = Vec::new();
        nv12_to_bgra(&nv12, (stride, lines), (width, height), &mut bgra);
        assert_eq!(bgra, [0, 0, 0, 255].repeat(width * height));
    }
}
