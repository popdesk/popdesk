//! Cuts video frames into packets, and adds spares that can replace any lost one.
//!
//! Asking for a lost packet again takes a full round trip, during which the
//! picture stands still. With spares, the other PC repairs the frame by itself.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const HEADER: usize = 14;
/// With all other headers this stays under 1,200 bytes, which fits everywhere.
const MAX_PIECE: usize = 1100;
const MAX_FRAME: usize = 16 << 20;
/// How many frames ahead a packet may be. More would only fill the memory.
const MAX_AHEAD: u32 = 256;

/// `loss` is the share of packets the network currently loses, from 0 to 1.
pub fn split(frame: u32, data: &[u8], loss: f32) -> Vec<Vec<u8>> {
    let layout = Layout::new(data.len());
    let spares = spares(layout.pieces, loss);
    let packet = |index: usize, piece: &[u8]| {
        let mut packet = Vec::with_capacity(HEADER + layout.length);
        packet.extend(frame.to_be_bytes());
        packet.extend((data.len() as u32).to_be_bytes());
        packet.extend((layout.pieces as u16).to_be_bytes());
        packet.extend((spares as u16).to_be_bytes());
        packet.extend((index as u16).to_be_bytes());
        packet.extend(piece);
        // The last pieces can be shorter, or even empty.
        packet.resize(HEADER + layout.length, 0);
        packet
    };
    let mut chunks = data.chunks(layout.length);
    let mut packets: Vec<_> = (0..layout.pieces)
        .map(|index| packet(index, chunks.next().unwrap_or_default()))
        .collect();
    let originals = packets.iter().map(|packet| &packet[HEADER..]);
    let extra = reed_solomon_simd::encode(layout.pieces, spares, originals)
        .expect("the sizes are always valid");
    packets.extend(
        (layout.pieces..)
            .zip(&extra)
            .map(|(index, piece)| packet(index, piece)),
    );
    packets
}

/// Roughly how much larger the spares make a stream, as a factor.
pub const OVERHEAD: f64 = 1.18;

/// Losses often come in pairs, so even small frames get two when they can.
fn spares(pieces: usize, loss: f32) -> usize {
    let wanted = (pieces as f32 * (0.1 + 3.0 * loss.clamp(0.0, 0.1))).ceil() as usize;
    wanted.max(if pieces <= 2 { 1 } else { 2 })
}

#[derive(Clone, Copy, PartialEq)]
struct Layout {
    pieces: usize,
    length: usize,
}

impl Layout {
    fn new(size: usize) -> Self {
        let pieces = size.div_ceil(MAX_PIECE).max(1);
        // The repair method needs an even length.
        let length = size.div_ceil(pieces).next_multiple_of(2).max(2);
        Self { pieces, length }
    }
}

struct Partial {
    size: usize,
    layout: Layout,
    spares: usize,
    /// The originals, then the spares.
    pieces: Vec<Option<Vec<u8>>>,
    have: usize,
    whole: Option<Arc<[u8]>>,
}

impl Partial {
    fn finish(&mut self) {
        let count = self.layout.pieces;
        if self.have < count || self.whole.is_some() {
            return;
        }
        let (originals, spares) = self.pieces.split_at_mut(count);
        if originals.iter().any(Option::is_none) {
            let present = |list: &[Option<Vec<u8>>]| -> Vec<(usize, Vec<u8>)> {
                let pieces = list.iter().enumerate();
                pieces.filter_map(|(i, p)| Some((i, p.clone()?))).collect()
            };
            let repaired =
                reed_solomon_simd::decode(count, self.spares, present(originals), present(spares));
            // Can't fail with enough valid pieces, but they come from the network.
            let Ok(repaired) = repaired else {
                return;
            };
            for (index, piece) in repaired {
                originals[index] = Some(piece);
            }
        }
        let mut whole = Vec::with_capacity(count * self.layout.length);
        for piece in originals.iter().flatten() {
            whole.extend_from_slice(piece);
        }
        whole.truncate(self.size);
        self.whole = Some(whole.into());
        self.pieces.clear();
    }
}

/// Puts frames back together and hands them out in order.
#[derive(Default)]
pub struct Assembler {
    next: u32,
    frames: BTreeMap<u32, Partial>,
    /// Since when a later frame has been ready while the next one isn't.
    stuck_since: Option<Instant>,
}

impl Assembler {
    /// Ignores anything that doesn't make sense.
    pub fn add(&mut self, packet: &[u8]) {
        let Some((header, piece)) = packet.split_at_checked(HEADER) else {
            return;
        };
        let long = |at: usize| u32::from_be_bytes(header[at..at + 4].try_into().unwrap());
        let short = |at: usize| usize::from(u16::from_be_bytes([header[at], header[at + 1]]));
        let (frame, size) = (long(0), long(4) as usize);
        let (pieces, spares, index) = (short(8), short(10), short(12));
        let layout = Layout::new(size);
        if frame < self.next
            || frame - self.next >= MAX_AHEAD
            || size > MAX_FRAME
            || layout.pieces != pieces
            || layout.length != piece.len()
            || spares == 0
            || spares > pieces + 2
            || index >= pieces + spares
        {
            return;
        }
        let partial = self.frames.entry(frame).or_insert_with(|| Partial {
            size,
            layout,
            spares,
            pieces: vec![None; pieces + spares],
            have: 0,
            whole: None,
        });
        if partial.whole.is_some() || partial.size != size || partial.spares != spares {
            return;
        }
        let place = &mut partial.pieces[index];
        if place.is_none() {
            *place = Some(piece.to_vec());
            partial.have += 1;
            partial.finish();
        }
    }

    /// Whether this packet is the start of a frame.
    pub fn is_first(packet: &[u8]) -> bool {
        packet.len() > HEADER && packet[12..HEADER] == [0, 0]
    }

    /// The next frame, and whether it directly follows the previous one. Waits up
    /// to `patience` for a missing frame, then goes on without it.
    pub fn next(&mut self, now: Instant, patience: Duration) -> Option<(Arc<[u8]>, bool)> {
        let ready = |partial: &Partial| partial.whole.is_some();
        let mut intact = true;
        if !self.frames.get(&self.next).is_some_and(ready) {
            let Some((&later, _)) = self.frames.iter().find(|(_, partial)| ready(partial)) else {
                self.stuck_since = None;
                return None;
            };
            let since = *self.stuck_since.get_or_insert(now);
            if now < since + patience {
                return None;
            }
            self.next = later;
            self.frames.retain(|frame, _| *frame >= later);
            intact = false;
        }
        self.stuck_since = None;
        let whole = self.frames.remove(&self.next)?.whole?;
        self.next += 1;
        Some((whole, intact))
    }

    /// When to call `next` again, even if nothing arrives.
    pub fn deadline(&self, patience: Duration) -> Option<Instant> {
        self.stuck_since.map(|since| since + patience)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATIENCE: Duration = Duration::from_millis(300);

    fn picture(size: usize) -> Vec<u8> {
        (0..size).map(|n| (n * 31 % 251) as u8).collect()
    }

    fn all(assembler: &mut Assembler, now: Instant) -> Vec<(usize, bool)> {
        std::iter::from_fn(|| assembler.next(now, PATIENCE))
            .map(|(data, intact)| (data.len(), intact))
            .collect()
    }

    #[test]
    fn any_lost_pieces_can_be_replaced() {
        for size in [1, 2, 1099, 1100, 1101, 5000, 60_001, 400_000] {
            let data = picture(size);
            let packets = split(0, &data, 0.0);
            let spare = spares(Layout::new(size).pieces, 0.0);
            for first_lost in [0, packets.len() / 2, packets.len() - spare] {
                let mut assembler = Assembler::default();
                for (index, packet) in packets.iter().enumerate().rev() {
                    if !(first_lost..first_lost + spare).contains(&index) {
                        assembler.add(packet);
                    }
                }
                let (whole, intact) = assembler.next(Instant::now(), PATIENCE).unwrap();
                assert!(
                    whole[..] == data[..] && intact,
                    "{size} bytes, lost {first_lost}"
                );
            }
        }
    }

    #[test]
    fn waits_for_a_missing_frame_but_not_forever() {
        let now = Instant::now();
        let mut assembler = Assembler::default();
        let add = |assembler: &mut Assembler, frame: u32| {
            for packet in split(frame, &picture(frame as usize + 100), 0.0) {
                assembler.add(&packet);
            }
        };
        add(&mut assembler, 0);
        add(&mut assembler, 2);
        assert_eq!(all(&mut assembler, now), [(100, true)]);
        assert_eq!(assembler.deadline(PATIENCE), Some(now + PATIENCE));
        add(&mut assembler, 1);
        assert_eq!(all(&mut assembler, now), [(101, true), (102, true)]);
        assert_eq!(assembler.deadline(PATIENCE), None);

        add(&mut assembler, 4);
        add(&mut assembler, 5);
        assert_eq!(all(&mut assembler, now), []);
        assert_eq!(
            all(&mut assembler, now + PATIENCE),
            [(104, false), (105, true)]
        );
        add(&mut assembler, 3);
        assert_eq!(all(&mut assembler, now), [], "too late to be useful");
    }

    #[test]
    fn survives_garbage() {
        let mut assembler = Assembler::default();
        let good = split(0, &picture(3000), 0.0);
        for at in 0..HEADER {
            for value in [0, 1, 127, 255] {
                let mut packet = good[0].clone();
                packet[at] = value;
                assembler.add(&packet);
            }
        }
        for len in 0..good[0].len() {
            assembler.add(&good[0][..len]);
        }
        let _ = assembler.next(Instant::now(), Duration::ZERO);
    }
}
