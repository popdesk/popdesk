//! Between screen colours and the ones H.264 uses: brightness for every pixel, and
//! colour for every four (I420). BT.709 with limited range, the same as on Windows.

use std::ops::Range;

use openh264::formats::YUVSource;

/// More don't help, because the memory can't deliver any faster.
const MAX_THREADS: usize = 4;

#[derive(Default)]
pub struct I420 {
    size: (usize, usize),
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl I420 {
    /// The width and height have to be even.
    fn resize(&mut self, (width, height): (usize, usize)) {
        self.size = (width, height);
        self.y.resize(width * height, 16);
        self.u.resize(width / 2 * (height / 2), 128);
        self.v.resize(width / 2 * (height / 2), 128);
    }

    pub fn fill(&mut self, (width, height): (u32, u32), colour: [u8; 3]) {
        self.resize((width as usize, height as usize));
        let (y, u, v) = to_yuv(colour.map(i32::from), 0);
        self.y.fill(y);
        self.u.fill(u);
        self.v.fill(v);
    }
}

impl YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        self.size
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.size.0, self.size.0 / 2, self.size.0 / 2)
    }

    fn y(&self) -> &[u8] {
        &self.y
    }

    fn u(&self) -> &[u8] {
        &self.u
    }

    fn v(&self) -> &[u8] {
        &self.v
    }
}

/// `sum` holds blue, green and red, added up over 2^`doublings` pixels.
fn to_yuv([b, g, r]: [i32; 3], doublings: i32) -> (u8, u8, u8) {
    let shift = 8 + doublings;
    let round = 1 << (shift - 1);
    let y = 16 + ((47 * r + 157 * g + 16 * b + round) >> shift);
    let u = 128 + ((-26 * r - 86 * g + 112 * b + round) >> shift);
    let v = 128 + ((112 * r - 102 * g - 10 * b + round) >> shift);
    (y as u8, u as u8, v as u8)
}

fn threads(height: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    // Starting threads for a tiny picture takes longer than the work.
    cores.min(MAX_THREADS).min(height / 64).max(1)
}

/// Converts some of the rows. `pitch` is the bytes per input row.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn bgra_to_i420(
    bgra: &[u8],
    pitch: usize,
    size: (usize, usize),
    rows: Range<usize>,
    out: &mut I420,
) {
    out.resize(size);
    let width = size.0;
    // Whole pairs of rows for every thread.
    let pairs = (rows.len() / 2).div_ceil(threads(rows.len())).max(1);
    let first = rows.start / 2 * (width / 2)..rows.end / 2 * (width / 2);
    std::thread::scope(|scope| {
        let bands = out.y[rows.start * width..rows.end * width]
            .chunks_mut(pairs * 2 * width)
            .zip(out.u[first.clone()].chunks_mut(pairs * (width / 2)))
            .zip(out.v[first].chunks_mut(pairs * (width / 2)))
            .zip(bgra[rows.start * pitch..].chunks(pairs * 2 * pitch));
        for (((y, u), v), bgra) in bands {
            scope.spawn(move || {
                let rows = y
                    .chunks_exact_mut(2 * width)
                    .zip(u.chunks_exact_mut(width / 2))
                    .zip(v.chunks_exact_mut(width / 2))
                    .zip(bgra.chunks(2 * pitch));
                for (((y, u), v), bgra) in rows {
                    let (top, bottom) = (&bgra[..width * 4], &bgra[pitch..][..width * 4]);
                    let (y_top, y_bottom) = y.split_at_mut(width);
                    luma(top, y_top);
                    luma(bottom, y_bottom);
                    let fours = top.as_chunks::<8>().0.iter().zip(bottom.as_chunks::<8>().0);
                    for ((u, v), (a, c)) in u.iter_mut().zip(v).zip(fours) {
                        let sum = |i: usize| {
                            i32::from(a[i])
                                + i32::from(a[i + 4])
                                + i32::from(c[i])
                                + i32::from(c[i + 4])
                        };
                        (_, *u, *v) = to_yuv([sum(0), sum(1), sum(2)], 2);
                    }
                }
            });
        }
    });
}

fn luma(bgra: &[u8], out: &mut [u8]) {
    for (out, &[b, g, r, _]) in out.iter_mut().zip(bgra.as_chunks::<4>().0) {
        let sum = 47 * u32::from(r) + 157 * u32::from(g) + 16 * u32::from(b);
        *out = (16 + ((sum + 128) >> 8)) as u8;
    }
}

/// For systems that capture the right colours already. Only sorts them.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn nv12_to_i420(
    (luma, luma_pitch): (&[u8], usize),
    (chroma, chroma_pitch): (&[u8], usize),
    size: (usize, usize),
    everything: bool,
    out: &mut I420,
) -> f64 {
    out.resize(size);
    let width = size.0;
    let mut changed = 0;
    for (out, row) in out.y.chunks_exact_mut(width).zip(luma.chunks(luma_pitch)) {
        if everything || *out != row[..width] {
            out.copy_from_slice(&row[..width]);
            changed += 1;
        }
    }
    let rows = out
        .u
        .chunks_exact_mut(width / 2)
        .zip(out.v.chunks_exact_mut(width / 2))
        .zip(chroma.chunks(chroma_pitch));
    for ((u, v), row) in rows {
        let pairs = row[..width].as_chunks::<2>().0;
        for ((u, v), &[from_u, from_v]) in u.iter_mut().zip(v).zip(pairs) {
            (*u, *v) = (from_u, from_v);
        }
    }
    f64::from(changed) / size.1 as f64
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn black_and_white_use_the_video_range() {
        // Two white columns after two black ones, with some padding.
        let row: Vec<u8> = [vec![0; 8], vec![255; 8], vec![7; 4]].concat();
        let mut out = I420::default();
        bgra_to_i420(&row.repeat(2), 20, (4, 2), 0..2, &mut out);
        assert_eq!(out.y, [16, 16, 235, 235, 16, 16, 235, 235]);
        assert_eq!((out.u, out.v), (vec![128; 2], vec![128; 2]));
    }

    #[test]
    fn a_plain_picture_matches_a_captured_one() {
        for colour in [[255, 0, 0], [0, 255, 0], [0, 0, 255], [28, 23, 20]] {
            let [b, g, r] = colour;
            let (width, height, pitch) = (16, 260, 16 * 4 + 12);
            let mut screen = vec![7; pitch * height];
            for row in screen.chunks_mut(pitch) {
                row[..width * 4].copy_from_slice(&[b, g, r, 255].repeat(width));
            }
            let (mut captured, mut plain) = (I420::default(), I420::default());
            bgra_to_i420(&screen, pitch, (width, height), 0..height, &mut captured);
            plain.fill((width as u32, height as u32), colour);
            assert!(captured.y == plain.y && captured.u == plain.u && captured.v == plain.v);
        }
    }

    #[test]
    fn converts_only_the_rows_that_changed() {
        let (width, height) = (8, 300);
        let (black, white) = (vec![0; width * height * 4], vec![255; width * height * 4]);
        let mut out = I420::default();
        bgra_to_i420(&black, width * 4, (width, height), 0..height, &mut out);
        bgra_to_i420(&white, width * 4, (width, height), 20..280, &mut out);
        for (number, row) in out.y.chunks(width).enumerate() {
            let expected = if (20..280).contains(&number) { 235 } else { 16 };
            assert!(row.iter().all(|y| *y == expected), "row {number}");
        }
    }

    #[test]
    fn sorts_colours_that_are_side_by_side() {
        let luma = [1, 2, 0, 3, 4, 0];
        let mut out = I420::default();
        let mut copy = |luma: &[u8], everything| {
            nv12_to_i420((luma, 3), (&[5, 6, 0], 3), (2, 2), everything, &mut out)
        };
        assert_eq!(copy(&[9; 6], true), 1.);
        assert_eq!(
            copy(&[9, 9, 0, 3, 4, 0], false),
            0.5,
            "one row is different"
        );
        assert_eq!(copy(&luma, true), 1.);
        assert_eq!(copy(&luma, false), 0.);
        assert_eq!(out.y, [1, 2, 3, 4]);
        assert_eq!((out.u, out.v), (vec![5], vec![6]));
    }
}
