//! Decides how coarse each frame is, so that it leaves within the time the line
//! allows. The encoder's own way is made for cameras: a still screen would stay
//! blurred, and a keyframe could block a slow line for a second.

use std::time::{Duration, Instant};

/// Steps of the encoder: 24 looks perfect, and 48 is barely readable.
const FINEST: f64 = 24.;
const COARSEST: f64 = 48.;
/// The step that sizes are compared at.
const REFERENCE: f64 = 28.;
/// This many steps more make a frame about half as big.
const HALF_THE_SIZE: f64 = 10.;
/// The encoder only improves a part of the picture if it gets this much finer.
const WORTH_IMPROVING: f64 = 6.;

/// How long a keyframe may take to leave.
const KEYFRAME_TIME: f64 = 0.2;
/// The same for something that appears out of nowhere, like a new window.
const SURPRISE_TIME: f64 = 0.1;
/// And for making a still picture sharp. The longer nothing moves, the less likely
/// it is that something has to wait for this.
const SHARPENING_TIME: f64 = 0.4;
const PATIENCE_PER_FRAME: f64 = 0.1;
const LONGEST_SHARPENING_TIME: f64 = 1.;
/// While things move, it's better to be coarse than to drop below 30 per second.
const LONGEST_FRAME_TIME: f64 = 1. / 30.;
/// Movement that stopped this long ago says nothing about what comes next.
const FORGET_AFTER: Duration = Duration::from_millis(200);

pub struct Quality {
    bytes_per_second: f64,
    /// What the whole picture would take at `REFERENCE`, judged by earlier frames.
    whole: f64,
    /// What a frame of the current movement takes at `REFERENCE`.
    moving: f64,
    /// Bytes that haven't left yet, if the line is as fast as it seems.
    waiting: f64,
    last: Instant,
    last_change: Option<Instant>,
    kind: Kind,
    /// Frames since something last changed.
    still_frames: u32,
    step: f64,
    /// The step of the parts of the picture that look worst.
    worst: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Keyframe,
    /// With the changed part of the picture, from 0 to 1.
    Change(f64),
    Still,
}

impl Quality {
    pub fn new((width, height): (u32, u32), bits_per_second: u32, now: Instant) -> Self {
        Self {
            bytes_per_second: f64::from(bits_per_second) / 8.,
            // Typical for a page of text.
            whole: f64::from(width) * f64::from(height) / 10.,
            moving: 0.,
            waiting: 0.,
            last: now,
            last_change: None,
            kind: Kind::Keyframe,
            still_frames: 0,
            step: REFERENCE,
            worst: FINEST,
        }
    }

    pub fn set_bitrate(&mut self, bits_per_second: u32) {
        self.bytes_per_second = f64::from(bits_per_second) / 8.;
    }

    /// The step for the next frame. `changed` is the part of the picture that is
    /// different now, from 0 to 1.
    pub fn next(&mut self, keyframe: bool, changed: f64, now: Instant) -> i32 {
        let passed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.waiting = (self.waiting - passed * self.bytes_per_second).max(0.);
        let moves = self
            .last_change
            .is_some_and(|at| now.duration_since(at) < FORGET_AFTER);
        let surprise = self.whole * changed;

        let (kind, expected, time) = if keyframe {
            (Kind::Keyframe, self.whole, KEYFRAME_TIME)
        } else if changed <= 0. {
            (Kind::Still, 0., 0.)
        } else if moves {
            // Whatever moves may still jump at any moment.
            let expected = self.moving.max(surprise / 10.);
            (Kind::Change(changed), expected, LONGEST_FRAME_TIME)
        } else {
            (Kind::Change(changed), surprise / 2., SURPRISE_TIME)
        };
        self.kind = kind;
        self.step = match kind {
            Kind::Still => self.sharpened(),
            _ => {
                let room = time * self.bytes_per_second;
                // What waits already takes some of the room, but never all of it.
                let step = step_for(expected, (room - self.waiting).max(room / 4.));
                if moves && !keyframe {
                    // Improving slowly avoids flicker between sharp and blurred.
                    step.max(self.step - 2.)
                } else {
                    step
                }
            }
        };
        if matches!(kind, Kind::Change(_)) {
            self.last_change = Some(now);
        }
        self.still_frames = match kind {
            Kind::Still => self.still_frames + 1,
            _ => 0,
        };
        self.step as i32
    }

    /// The finest step that a still picture can go to now, or the last one again,
    /// for which the encoder has nothing to add.
    fn sharpened(&self) -> f64 {
        let patience = PATIENCE_PER_FRAME * f64::from(self.still_frames);
        let time = (SHARPENING_TIME + patience).min(LONGEST_SHARPENING_TIME);
        let room = time * self.bytes_per_second;
        let is_quiet = self.waiting < room / 8.;
        let step = step_for(self.whole, room).min(self.worst - WORTH_IMPROVING);
        if is_quiet && step >= FINEST && size_at(self.whole, step) < room * 1.5 {
            step.floor()
        } else {
            self.worst
        }
    }

    /// Learns from the size of the frame that was just made.
    pub fn made(&mut self, bytes: usize) {
        let bytes = bytes as f64;
        self.waiting += bytes;
        let size = bytes * ((self.step - REFERENCE) / HALF_THE_SIZE).exp2();
        match self.kind {
            Kind::Keyframe => {
                self.whole = size;
                self.worst = self.step;
            }
            Kind::Change(changed) => {
                // Follows at once when it gets harder, and slowly when it gets easier.
                self.moving = size.max(self.moving * 0.8 + size * 0.2);
                self.whole = self.whole.max(size / changed.max(0.05));
                self.worst = self.worst.max(self.step);
            }
            Kind::Still => self.worst = self.step,
        }
    }
}

/// The step at which something that takes `size` at `REFERENCE` fits into `room`.
fn step_for(size: f64, room: f64) -> f64 {
    let step = REFERENCE + HALF_THE_SIZE * (size / room).max(1e-6).log2();
    step.clamp(FINEST, COARSEST).ceil()
}

fn size_at(size: f64, step: f64) -> f64 {
    size * ((REFERENCE - step) / HALF_THE_SIZE).exp2()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const SCREEN: (u32, u32) = (1920, 1080);

    /// Stands for the encoder: `size` is what a frame takes at `REFERENCE`.
    fn frame(
        quality: &mut Quality,
        key: bool,
        changed: f64,
        size: f64,
        now: Instant,
    ) -> (i32, f64) {
        let step = quality.next(key, changed, now);
        let bytes = size_at(size, step.into());
        quality.made(bytes as usize);
        (step, bytes)
    }

    #[test]
    fn keyframes_fit_the_line() {
        let mut now = Instant::now();
        for bits in [8_000_000, 40_000_000] {
            let mut quality = Quality::new(SCREEN, bits, now);
            // The first one is twice as hard as expected.
            for at_most in [KEYFRAME_TIME * 2., KEYFRAME_TIME] {
                now += 1000 * MS;
                let (step, bytes) = frame(&mut quality, true, 1., 400_000., now);
                let time = bytes * 8. / f64::from(bits);
                assert!(time <= at_most, "{bits}: {time:.2} s at step {step}");
            }
        }
    }

    #[test]
    fn slow_lines_get_the_coarsest_keyframe() {
        let now = Instant::now();
        let mut quality = Quality::new(SCREEN, 500_000, now);
        assert_eq!(quality.next(true, 1., now), COARSEST as i32);
    }

    #[test]
    fn typing_is_sharp_at_once() {
        let mut now = Instant::now();
        let mut quality = Quality::new(SCREEN, 4_000_000, now);
        frame(&mut quality, true, 1., 200_000., now);
        now += 2000 * MS;
        let (step, _) = frame(&mut quality, false, 0.03, 1_000., now);
        assert!(step <= 26, "{step}");
    }

    #[test]
    fn movement_never_piles_up() {
        let mut now = Instant::now();
        let mut quality = Quality::new(SCREEN, 4_000_000, now);
        frame(&mut quality, true, 1., 200_000., now);
        let (mut most, mut sent) = (0f64, 0);
        for number in 0..300 {
            now += 25 * MS;
            let left = 0.025 * quality.bytes_per_second;
            // The host skips frames while the line is this far behind.
            if (quality.waiting - left) / quality.bytes_per_second > 0.06 {
                quality.waiting -= left;
                quality.last = now;
                continue;
            }
            // A film that gets harder, up to more than the line can carry, and easier.
            let size = if number / 60 % 2 == 0 {
                30_000.
            } else {
                60_000.
            };
            frame(&mut quality, false, 0.8, size, now);
            if number > 30 {
                sent += 1;
                most = most.max(quality.waiting / quality.bytes_per_second);
            }
        }
        assert!(most < 0.13, "{most:.3} s behind");
        assert!(sent > 200, "only {sent} of 269 frames");
    }

    #[test]
    fn a_still_picture_gets_sharp_and_then_costs_nothing() {
        let mut now = Instant::now();
        let mut quality = Quality::new(SCREEN, 4_000_000, now);
        let (first, _) = frame(&mut quality, true, 1., 200_000., now);
        assert!(first > 30);
        let mut steps = Vec::new();
        for _ in 0..8 {
            now += 80 * MS;
            let before = quality.worst;
            let step = quality.next(false, 0., now);
            let improves = before - f64::from(step) >= WORTH_IMPROVING;
            let bytes = if improves {
                size_at(200_000., step.into()) * 0.6
            } else {
                0.
            };
            quality.made(bytes as usize);
            steps.push(step);
        }
        let last = *steps.last().unwrap();
        assert!(last <= 30, "{first} then {steps:?}");
        assert_eq!(steps[6], last, "settles");
    }
}
