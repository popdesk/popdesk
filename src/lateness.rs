//! Notices when video piles up in a router on the way, and slows down before
//! the delay is felt.
//!
//! The viewer watches how much later than usual each frame arrives. Clocks on
//! two PCs never agree, but the fastest frame so far shows what "usual" is.

use std::time::{Duration, Instant};

const REPORT_EVERY: Duration = Duration::from_millis(50);
/// Clocks drift apart, so what counts as usual may slowly grow. In microseconds.
const DRIFT_PER_FRAME: i64 = 5;

/// On the viewer.
#[derive(Default)]
pub struct Watch {
    first: Option<(Instant, u32)>,
    usual: i64,
    worst: i64,
    reported: Option<Instant>,
}

impl Watch {
    /// Call for the first packet of each frame. `sent` is its 90 kHz time stamp.
    /// Sometimes returns how late frames are, for the host.
    pub fn frame(&mut self, now: Instant, sent: u32) -> Option<Duration> {
        let (first_at, first_sent) = *self.first.get_or_insert((now, sent));
        let arrived = now.saturating_duration_since(first_at).as_micros() as i64;
        let sent = i64::from(sent.wrapping_sub(first_sent) as i32) * 100 / 9;
        let took = arrived - sent;
        self.usual = (self.usual + DRIFT_PER_FRAME).min(took);
        self.worst = self.worst.max(took - self.usual);
        if self.reported.is_some_and(|at| now < at + REPORT_EVERY) {
            return None;
        }
        self.reported = Some(now);
        Some(Duration::from_micros(std::mem::take(&mut self.worst) as u64))
    }
}

pub const TOO_LATE: Duration = Duration::from_millis(35);
const ON_TIME: Duration = Duration::from_millis(15);
const SLOWEST: f64 = 0.2;

/// On the host: which part of the estimated speed to really use.
pub struct Brake {
    share: f64,
    braked: Option<Instant>,
}

impl Default for Brake {
    fn default() -> Self {
        Self {
            share: 1.0,
            braked: None,
        }
    }
}

impl Brake {
    /// Files fill the line on purpose. The estimate notices that by itself soon after,
    /// so with `has_files` the brake only has to help for a moment.
    pub fn report(&mut self, late: Duration, round_trip: Duration, has_files: bool, now: Instant) {
        if late > TOO_LATE {
            // Wait to see what the last change did before making another.
            let wait = round_trip + REPORT_EVERY;
            if self.braked.is_none_or(|at| now > at + wait) {
                self.braked = Some(now);
                self.share = (self.share * 0.75).max(SLOWEST);
            }
        } else if late < ON_TIME {
            // About 4% faster every second, or 20%.
            let step = if has_files { 0.01 } else { 0.002 };
            self.share = (self.share + step).min(1.0);
        }
    }

    pub fn share(&self) -> f64 {
        self.share
    }

    /// Whether the line was full a moment ago, so testing its limits would hurt.
    pub fn is_careful(&self, now: Instant) -> bool {
        self.braked
            .is_some_and(|at| now < at + Duration::from_secs(20))
    }
}

/// A full line makes everything late, and more and more so. Wi-Fi often pauses for
/// a tenth of a second, or adds about 40 ms for a while. Sending less won't help then.
const FULL_AFTER: Duration = Duration::from_millis(200);
const TOO_LATE_IN_ROOM: Duration = Duration::from_millis(60);

/// How many bits a second to send through a room. The usual estimate goes by when
/// single packets arrive, which says little there: they come in bundles, and lost
/// ones are sent again on the way. So this only goes by how late things are.
pub struct Speed {
    bits: f64,
    /// What was too much the last time.
    too_much: f64,
    /// Since when everything has been too late, and by how much at least.
    late_since: Option<(Instant, Duration)>,
    braked: Option<Instant>,
}

impl Speed {
    const LEAST: f64 = 300_000.0;

    pub fn new(bits: u64) -> Self {
        Self {
            bits: bits as f64,
            too_much: f64::INFINITY,
            late_since: None,
            braked: None,
        }
    }

    pub fn bits(&self) -> f64 {
        self.bits
    }

    /// `sent` is how many bits a second really left lately.
    pub fn report(&mut self, late: Duration, sent: f64, round_trip: Duration, now: Instant) {
        if late > TOO_LATE_IN_ROOM {
            let (since, least) = self.late_since.get_or_insert((now, late));
            *least = late.min(*least);
            // Wait to see what the last change did before making another.
            let wait = round_trip + REPORT_EVERY;
            if now >= *since + FULL_AFTER && self.braked.is_none_or(|at| now > at + wait) {
                let share = if *least > TOO_LATE_IN_ROOM * 2 {
                    0.5
                } else {
                    0.75
                };
                self.late_since = None;
                self.braked = Some(now);
                self.too_much = self.bits;
                self.bits = (self.bits * share).max(Self::LEAST);
            }
            return;
        }
        self.late_since = None;
        // Sending little proves nothing about sending more.
        if sent > self.bits / 2.0 {
            // About 20% faster every second, and 10% from where it may be too much.
            let is_safe = self.bits < self.too_much * 0.85;
            self.bits *= if is_safe { 1.01 } else { 1.005 };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn measures_lateness_without_knowing_the_distance() {
        let start = Instant::now();
        let mut watch = Watch::default();
        // Starts just before the 32-bit time stamp wraps around.
        let stamp = |ms: u32| (u32::MAX - 900).wrapping_add(ms * 90);
        let mut reports = Vec::new();
        for n in 0..60 {
            let late = if n >= 30 { 80 } else { n % 3 };
            let arrives = start + (n * 16 + 100 + late) * MS;
            reports.extend(watch.frame(arrives, stamp(n * 16)));
        }
        assert!(reports[1] <= 3 * MS, "{reports:?}");
        let last = *reports.last().unwrap();
        assert!(last > 77 * MS && last <= 80 * MS, "{reports:?}");
    }

    #[test]
    fn short_pauses_dont_slow_a_room_down() {
        let (start, round_trip) = (Instant::now(), 50 * MS);
        let mut speed = Speed::new(4_000_000);
        let at = |n: u32| start + n * 50 * MS;
        for n in 0..100 {
            let late = [120, 75, 20, 5][n as usize % 4];
            speed.report(late * MS, 3e6, round_trip, at(n));
        }
        assert!(speed.bits() > 5e6);
        // Hardly anything was sent, so nobody knows whether more would fit.
        let before = speed.bits();
        speed.report(5 * MS, 1e5, round_trip, at(100));
        assert_eq!(speed.bits(), before);
        for n in 101..140 {
            speed.report(100 * MS, 3e6, round_trip, at(n));
        }
        assert!(speed.bits() < before / 3.0);
        for n in 140..1000 {
            speed.report(100 * MS, 3e6, round_trip, at(n));
        }
        assert_eq!(speed.bits(), Speed::LEAST);
    }

    #[test]
    fn brakes_once_per_round_trip_and_recovers() {
        let (start, round_trip) = (Instant::now(), 200 * MS);
        let mut brake = Brake::default();
        for n in 0..4 {
            brake.report(100 * MS, round_trip, false, start + n * 50 * MS);
        }
        assert_eq!(brake.share(), 0.75);
        brake.report(100 * MS, round_trip, false, start + 300 * MS);
        assert!(brake.share() < 0.6 && brake.is_careful(start + 300 * MS));
        for n in 0..400 {
            brake.report(5 * MS, round_trip, false, start + (400 + n * 50) * MS);
        }
        assert_eq!(brake.share(), 1.0);
        assert!(!brake.is_careful(start + 21_000 * MS));
    }
}
