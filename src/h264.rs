//! What can be told about H.264 video without decoding it.

use std::time::{Duration, Instant};

const ASK_AGAIN_AFTER: Duration = Duration::from_millis(500);

/// The types of the H.264 units in `data`: 5 is a keyframe slice, 7 the stream header.
pub fn unit_types(data: &[u8]) -> impl Iterator<Item = u8> {
    data.windows(4)
        .filter(|w| w[..3] == [0, 0, 1])
        .map(|w| w[3] & 0x1F)
}

/// Whether a viewer can start with this frame. Only looks at its beginning.
pub fn is_keyframe(data: &[u8]) -> bool {
    unit_types(data).find(|unit| matches!(unit, 1 | 5)) == Some(5)
}

/// Some encoders only send the stream header once, but a viewer that joins or
/// recovers later needs it with every keyframe.
#[cfg(any(windows, test))]
pub fn starts_with_keyframe_without_header(data: &[u8]) -> bool {
    unit_types(data).find(|unit| matches!(unit, 1 | 5 | 7)) == Some(5)
}

/// Keeps frames away from the decoder while one before them is missing, because
/// everything after a gap would look broken.
#[derive(Default)]
pub struct Gaps {
    waiting_since: Option<Instant>,
}

impl Gaps {
    /// Whether to decode this frame. Calls `ask` when a keyframe is needed.
    pub fn may_decode(&mut self, data: &[u8], intact: bool, ask: &dyn Fn()) -> bool {
        if is_keyframe(data) {
            self.waiting_since = None;
        } else if !intact && self.waiting_since.is_none() {
            self.failed(ask);
        }
        match self.waiting_since {
            Some(since) if since.elapsed() > ASK_AGAIN_AFTER => {
                self.failed(ask);
                false
            }
            Some(_) => false,
            None => true,
        }
    }

    /// The decoder lost its way, so only a keyframe helps.
    pub fn failed(&mut self, ask: &dyn Fn()) {
        self.waiting_since = Some(Instant::now());
        ask();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_a_keyframe_after_a_gap() {
        let asked = std::cell::Cell::new(0);
        let ask = || asked.set(asked.get() + 1);
        let (keyframe, other) = ([0, 0, 1, 0x65], [0, 0, 1, 0x61]);
        let mut gaps = Gaps::default();
        assert!(gaps.may_decode(&keyframe, true, &ask));
        assert!(gaps.may_decode(&other, true, &ask));
        assert_eq!(asked.get(), 0);
        assert!(!gaps.may_decode(&other, false, &ask));
        assert!(!gaps.may_decode(&other, true, &ask));
        assert_eq!(asked.get(), 1, "asks once");
        gaps.waiting_since = Instant::now().checked_sub(2 * ASK_AGAIN_AFTER);
        assert!(!gaps.may_decode(&other, true, &ask));
        assert_eq!(asked.get(), 2, "and again if nothing comes");
        assert!(gaps.may_decode(&keyframe, false, &ask));
        assert!(gaps.may_decode(&other, true, &ask));
        gaps.failed(&ask);
        assert!(!gaps.may_decode(&other, true, &ask));
        assert_eq!(asked.get(), 3);
    }

    #[test]
    fn spots_keyframes_that_lack_a_header() {
        let with_header = [0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 9];
        assert_eq!(unit_types(&with_header).collect::<Vec<_>>(), [7, 8, 5]);
        assert!(!starts_with_keyframe_without_header(&with_header));
        assert!(is_keyframe(&with_header));
        assert!(!is_keyframe(&[0, 0, 0, 1, 0x61, 9]));
        assert!(!is_keyframe(&[]));
        assert!(starts_with_keyframe_without_header(&[
            0, 0, 1, 0x09, 0, 0, 1, 0x65
        ]));
        assert!(!starts_with_keyframe_without_header(&[0, 0, 0, 1, 0x61, 9]));
        assert!(!starts_with_keyframe_without_header(&[]));
    }
}
