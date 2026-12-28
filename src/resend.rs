//! Small messages that must all arrive, in order, and quickly: keys and clicks.
//!
//! Each packet repeats everything the other PC hasn't confirmed yet. If one is
//! lost, the next one a few milliseconds later makes up for it. The usual way,
//! waiting to hear that something is missing, costs at least a round trip.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const FIRST_RESEND: Duration = Duration::from_millis(10);
const SLOWEST_RESEND: Duration = Duration::from_millis(200);
/// Keeps every batch inside one packet.
const MAX_BYTES: usize = 900;

#[derive(Serialize, Deserialize)]
pub struct Batch {
    /// The number of the first message.
    first: u32,
    messages: Vec<Vec<u8>>,
}

#[derive(Default)]
pub struct Outbox {
    first: u32,
    waiting: VecDeque<Vec<u8>>,
    resend: Option<(Instant, Duration)>,
}

impl Outbox {
    pub fn push(&mut self, message: Vec<u8>, now: Instant) {
        self.waiting.push_back(message);
        self.resend = Some((now, FIRST_RESEND));
    }

    /// Call after `push`, and again at `deadline`.
    pub fn batch(&mut self, now: Instant) -> Option<Batch> {
        let (at, wait) = self.resend?;
        if at > now {
            return None;
        }
        self.resend = Some((now + wait, (wait * 2).min(SLOWEST_RESEND)));
        let mut bytes = 0;
        let messages = self.waiting.iter().take_while(|message| {
            let is_first = bytes == 0;
            bytes += message.len() + 2;
            is_first || bytes <= MAX_BYTES
        });
        Some(Batch {
            first: self.first,
            messages: messages.cloned().collect(),
        })
    }

    /// The other PC has every message before number `next`.
    pub fn confirmed(&mut self, next: u32, now: Instant) {
        let count = next.saturating_sub(self.first) as usize;
        if count == 0 || count > self.waiting.len() {
            return;
        }
        self.waiting.drain(..count);
        self.first = next;
        if self.waiting.is_empty() {
            self.resend = None;
        } else if self.waiting.iter().map(Vec::len).sum::<usize>() > MAX_BYTES {
            // Some of these haven't been sent at all yet.
            self.resend = Some((now, FIRST_RESEND));
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.resend.map(|(at, _)| at)
    }
}

#[derive(Default)]
pub struct Inbox {
    next: u32,
}

impl Inbox {
    /// Returns the messages that are new, and the number to confirm.
    pub fn receive(&mut self, batch: Batch) -> (Vec<Vec<u8>>, u32) {
        let Some(known) = self.next.checked_sub(batch.first) else {
            // Starts after a gap, which a working sender never does.
            return (Vec::new(), self.next);
        };
        let new: Vec<_> = batch.messages.into_iter().skip(known as usize).collect();
        self.next += new.len() as u32;
        (new, self.next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_arrives_once_and_in_order_despite_heavy_loss() {
        let mut now = Instant::now();
        let (mut outbox, mut inbox) = (Outbox::default(), Inbox::default());
        let (mut random, mut got) = (7_u64, Vec::new());
        let mut lost = || {
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (random >> 33).is_multiple_of(2)
        };
        for step in 0..5000_u32 {
            now += Duration::from_millis(1);
            if step < 1000 {
                outbox.push(step.to_le_bytes().to_vec(), now);
            }
            if let Some(batch) = outbox.batch(now)
                && !lost()
            {
                let (new, next) = inbox.receive(batch);
                got.extend(new);
                if !lost() {
                    outbox.confirmed(next, now);
                }
            }
        }
        let sent: Vec<_> = (0..1000_u32).map(|n| n.to_le_bytes().to_vec()).collect();
        assert_eq!(got, sent);
        assert_eq!(outbox.deadline(), None, "nothing left to send");
    }

    #[test]
    fn ignores_impossible_numbers() {
        let now = Instant::now();
        let mut outbox = Outbox::default();
        outbox.push(vec![1], now);
        outbox.confirmed(500, now);
        assert_eq!(outbox.batch(now).unwrap().messages, [[1]]);
        let from_the_future = Batch {
            first: 9,
            messages: vec![vec![1]],
        };
        assert_eq!(Inbox::default().receive(from_the_future), (Vec::new(), 0));
    }
}
