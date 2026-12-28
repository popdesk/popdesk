//! Carries files quickly, also over a long distance.
//!
//! The usual reliable channel halves its speed whenever a packet gets lost, and
//! needs minutes to recover when the other PC is far away. Here, files are cut into
//! numbered pieces that travel like video, at the speed the network has room for.
//! The other PC says which ones arrived, and only the lost ones are sent again.
//!
//! This does no I/O: the network loop passes in packets and the time.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const HEADER: usize = 5;
/// With all other headers this stays under 1,200 bytes, which fits everywhere.
const MAX_PIECE: usize = 1100;
/// How often to send, and how often to say what arrived.
pub const SEND_EVERY: Duration = Duration::from_millis(10);
const REPORT_EVERY: Duration = Duration::from_millis(30);
/// Packets can overtake each other by about this much without being lost.
const OVERTAKES: Duration = Duration::from_millis(15);
/// How many pieces a missing one may hold up, about 18 MB.
const MAX_AHEAD: u32 = 16_384;
/// Keeps a report inside one packet.
const MAX_RUNS: usize = 100;

/// What has arrived so far.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// Every piece before this number.
    next: u32,
    /// From there on, how many are missing and how many are there, in turns.
    runs: Vec<(u32, u32)>,
}

struct Piece {
    packet: Vec<u8>,
    sent: Instant,
    is_lost: bool,
}

pub struct Sender {
    /// Messages that haven't been cut up yet. `at` is how far the first one is.
    waiting: VecDeque<Vec<u8>>,
    at: usize,
    next: u32,
    /// Sent, but not confirmed.
    pieces: BTreeMap<u32, Piece>,
    on_the_way: usize,
    /// When the latest piece left that is known to have arrived.
    proven: Option<Instant>,
    /// The shortest time it took to hear about a piece.
    quickest: Option<Duration>,
    last_news: Instant,
    last_sent: Instant,
    /// Bytes that may leave now.
    budget: f64,
}

impl Sender {
    pub fn new(now: Instant) -> Self {
        Self {
            waiting: VecDeque::new(),
            at: 0,
            next: 0,
            pieces: BTreeMap::new(),
            on_the_way: 0,
            proven: None,
            quickest: None,
            last_news: now,
            last_sent: now,
            budget: 0.0,
        }
    }

    pub fn push(&mut self, message: Vec<u8>, now: Instant) {
        if self.is_idle() {
            self.last_news = now;
            self.last_sent = now;
            self.budget = 0.0;
        }
        self.waiting.push_back(message);
    }

    /// Drops the messages that haven't been started yet.
    pub fn forget_waiting(&mut self) {
        self.waiting.truncate(usize::from(self.at > 0));
    }

    pub fn is_idle(&self) -> bool {
        self.waiting.is_empty() && self.pieces.is_empty()
    }

    /// When `packets` next has something to do.
    pub fn deadline(&self) -> Option<Instant> {
        (!self.is_idle()).then(|| self.last_sent + SEND_EVERY)
    }

    /// The packets to send now, at `rate` bytes a second.
    pub fn packets(&mut self, rate: f64, round_trip: Duration, now: Instant) -> Vec<Vec<u8>> {
        let time = now.saturating_duration_since(self.last_sent);
        self.last_sent = now;
        // After a pause, don't send everything that could have been sent in it.
        let most = (rate * 0.03).max(2.0 * MAX_PIECE as f64);
        self.budget = (self.budget + rate * time.as_secs_f64()).min(most);

        // When all goes quiet, the last pieces or the report about them got lost.
        if !self.pieces.is_empty()
            && now - self.last_news > round_trip * 2 + Duration::from_millis(200)
        {
            self.last_news = now;
            for piece in self.pieces.values_mut().take(10) {
                if !piece.is_lost {
                    piece.is_lost = true;
                    self.on_the_way -= piece.packet.len();
                }
            }
        }

        let mut packets = Vec::new();
        for piece in self.pieces.values_mut().filter(|piece| piece.is_lost) {
            if self.budget <= 0.0 {
                return packets;
            }
            piece.is_lost = false;
            piece.sent = now;
            self.budget -= piece.packet.len() as f64;
            self.on_the_way += piece.packet.len();
            packets.push(piece.packet.clone());
        }
        // Without news from the other PC, more would only pile up on the way.
        let room = rate * (round_trip.as_secs_f64() * 1.5 + 0.3);
        while self.budget > 0.0 && (self.on_the_way as f64) < room {
            let first = self.pieces.keys().next().copied().unwrap_or(self.next);
            if self.next - first >= MAX_AHEAD {
                break;
            }
            let Some(packet) = self.cut() else {
                break;
            };
            self.budget -= packet.len() as f64;
            self.on_the_way += packet.len();
            packets.push(packet.clone());
            let piece = Piece {
                packet,
                sent: now,
                is_lost: false,
            };
            self.pieces.insert(self.next, piece);
            self.next += 1;
        }
        packets
    }

    /// The next piece: its number, whether it ends a message, and its part of that.
    fn cut(&mut self) -> Option<Vec<u8>> {
        let message = self.waiting.front()?;
        let end = message.len().min(self.at + MAX_PIECE);
        let is_last = end == message.len();
        let mut packet = Vec::with_capacity(HEADER + end - self.at);
        packet.extend(self.next.to_be_bytes());
        packet.push(is_last.into());
        packet.extend(&message[self.at..end]);
        self.at = end;
        if is_last {
            self.waiting.pop_front();
            self.at = 0;
        }
        Some(packet)
    }

    /// Call when the packets go another way than before.
    pub fn route_changed(&mut self) {
        self.quickest = None;
    }

    /// Returns how much later than usual the newest piece was.
    pub fn arrived(&mut self, report: &Report, now: Instant) -> Option<Duration> {
        let mut confirmed = Vec::new();
        confirmed.extend(self.pieces.range(..report.next).map(|(number, _)| *number));
        let mut at = report.next;
        for (missing, there) in &report.runs {
            let start = at.saturating_add(*missing);
            at = start.saturating_add(*there);
            confirmed.extend(self.pieces.range(start..at).map(|(number, _)| *number));
        }
        if confirmed.is_empty() {
            return None;
        }
        self.last_news = now;
        let mut newest = None;
        for number in confirmed {
            let piece = self.pieces.remove(&number).expect("found above");
            newest = newest.max(Some(piece.sent));
            if !piece.is_lost {
                self.on_the_way -= piece.packet.len();
            }
        }
        // Something that left later is there, so these won't come any more.
        self.proven = self.proven.max(newest);
        let proven = self.proven.expect("set above");
        for piece in self.pieces.values_mut() {
            if !piece.is_lost && piece.sent + OVERTAKES < proven {
                piece.is_lost = true;
                self.on_the_way -= piece.packet.len();
            }
        }
        let took = now.saturating_duration_since(newest?);
        let quickest = self.quickest.map_or(took, |quickest| quickest.min(took));
        self.quickest = Some(quickest);
        Some(took - quickest)
    }
}

#[derive(Default)]
pub struct Receiver {
    next: u32,
    /// Pieces after a missing one.
    ahead: BTreeMap<u32, Vec<u8>>,
    /// The message that isn't complete yet.
    message: Vec<u8>,
    report_at: Option<Instant>,
}

impl Receiver {
    /// Returns the messages that are complete now, in order.
    pub fn add(&mut self, packet: &[u8], now: Instant) -> Vec<Vec<u8>> {
        let mut messages = Vec::new();
        let Some((number, piece)) = packet.split_first_chunk() else {
            return messages;
        };
        let number = u32::from_be_bytes(*number);
        // Also for one that's already here: the report about it may be lost.
        self.report_at.get_or_insert(now + REPORT_EVERY);
        if number < self.next || number - self.next >= MAX_AHEAD || piece.is_empty() {
            return messages;
        }
        self.ahead.entry(number).or_insert_with(|| piece.to_vec());
        while let Some(piece) = self.ahead.remove(&self.next) {
            self.next += 1;
            self.message.extend(&piece[1..]);
            if piece[0] != 0 {
                messages.push(std::mem::take(&mut self.message));
            }
        }
        messages
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.report_at
    }

    pub fn report(&mut self, now: Instant) -> Option<Report> {
        self.report_at.take_if(|at| *at <= now)?;
        let mut runs: Vec<(u32, u32)> = Vec::new();
        let mut at = self.next;
        for &number in self.ahead.keys() {
            let is_full = runs.len() == MAX_RUNS;
            match runs.last_mut() {
                Some((_, there)) if number == at => *there += 1,
                _ if is_full => break,
                _ => runs.push((number - at, 1)),
            }
            at = number + 1;
        }
        Some(Report {
            next: self.next,
            runs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends messages over a line that loses and mixes up packets. Returns how long
    /// it took, and how much was sent compared to what arrived.
    fn send_over(loss: u64, megabits: f64, one_way: Duration, bytes: usize) -> (Duration, f64) {
        let start = Instant::now();
        let mut now = start;
        let (mut sender, mut receiver) = (Sender::new(now), Receiver::default());
        let messages: Vec<Vec<u8>> = (0..bytes / 8000)
            .map(|n| (0..8000 + n % 700).map(|i| (n * 31 + i) as u8).collect())
            .collect();
        for message in &messages {
            sender.push(message.clone(), now);
        }
        let mut line: BTreeMap<(Instant, u64), Result<Vec<u8>, Report>> = BTreeMap::new();
        let (mut got, mut sent, mut random) = (Vec::new(), 0, 1_u64);
        while !sender.is_idle() {
            assert!(now - start < Duration::from_secs(120), "got stuck");
            let mut put = |what| {
                random = random
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                if (random >> 33) % 1000 >= loss {
                    let late = Duration::from_micros((random >> 40) % 3000);
                    line.insert((now + one_way + late, random), what);
                }
            };
            for packet in sender.packets(megabits * 1e6 / 8.0, one_way * 2, now) {
                sent += packet.len();
                put(Ok(packet));
            }
            if let Some(report) = receiver.report(now) {
                put(Err(report));
            }
            now += Duration::from_millis(5);
            while let Some(entry) = line.first_entry().filter(|e| e.key().0 <= now) {
                match entry.remove() {
                    Ok(packet) => got.extend(receiver.add(&packet, now)),
                    Err(report) => {
                        sender.arrived(&report, now);
                    }
                }
            }
        }
        assert!(got == messages, "everything arrives unchanged and in order");
        assert_eq!(sender.on_the_way, 0);
        (now - start, sent as f64 / (messages.concat().len() as f64))
    }

    #[test]
    fn stays_fast_when_packets_get_lost() {
        for loss in [0, 1, 10, 50] {
            let (took, sent) = send_over(loss, 20.0, Duration::from_millis(100), 10_000_000);
            println!("{loss} of 1000 lost: {took:?}, sent {sent:.3} times as much");
            // The line itself needs a bit more than 4 s.
            assert!(took < Duration::from_secs(6), "{took:?}");
            assert!(sent < 1.02 + loss as f64 / 1000.0 * 1.5, "{sent}");
        }
    }

    #[test]
    fn survives_a_terrible_line() {
        send_over(400, 2.0, Duration::from_millis(150), 500_000);
    }

    #[test]
    fn small_messages_and_short_lines_work_too() {
        let (took, _) = send_over(0, 100.0, Duration::from_micros(200), 8_000);
        assert!(took < Duration::from_millis(100), "{took:?}");
        let now = Instant::now();
        let (mut sender, mut receiver) = (Sender::new(now), Receiver::default());
        sender.push(Vec::new(), now);
        sender.push(vec![1], now);
        let packets = sender.packets(1e6, Duration::ZERO, now + SEND_EVERY);
        let got: Vec<_> = packets.iter().flat_map(|p| receiver.add(p, now)).collect();
        assert_eq!(got, [vec![], vec![1]]);
    }

    #[test]
    fn finishes_the_message_it_started() {
        let now = Instant::now();
        let mut sender = Sender::new(now);
        for _ in 0..100 {
            sender.push(vec![7; 5000], now);
        }
        assert_eq!(
            sender.packets(2e5, Duration::ZERO, now + SEND_EVERY).len(),
            2
        );
        sender.forget_waiting();
        assert_eq!(sender.waiting.len(), 1);
    }

    #[test]
    fn ignores_nonsense() {
        let now = Instant::now();
        let mut receiver = Receiver::default();
        for packet in [&[][..], &[0, 0], &[0, 0, 0, 0], &[255, 255, 255, 255, 1, 2]] {
            assert!(receiver.add(packet, now).is_empty());
        }
        assert!(receiver.ahead.is_empty());
        let mut sender = Sender::new(now);
        sender.push(vec![1; 3000], now);
        sender.packets(1e7, Duration::ZERO, now + SEND_EVERY);
        let runs = vec![(u32::MAX, u32::MAX), (5, u32::MAX)];
        sender.arrived(&Report { next: 0, runs }, now);
        assert_eq!(sender.pieces.len(), 3);
    }
}
