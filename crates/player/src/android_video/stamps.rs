//! Presentation times for MediaCodec input buffers.
//!
//! A Codec2 component finds the work for a decoded picture by its timestamp.
//! Two works on one timestamp can cost one of them its picture.

use std::collections::VecDeque;
use std::time::Duration;

/// Times below this belong to codec config data, which MediaCodec queues at 0.
/// MediaTek's component numbers those works 1, 2, ... in the same space.
const FIRST_PICTURE_US: u64 = 16;

/// Pictures to compare with: more than any decoder holds at once.
const RECENT: usize = 256;

/// Gives every picture its own time in whole microseconds.
#[derive(Debug, Default)]
pub(crate) struct InputStamps {
    recent: VecDeque<u64>,
}

impl InputStamps {
    /// The time to queue a picture shown at `pts` with. It is never earlier
    /// than `pts`: the owner drops output before `present_from`, which keeps
    /// its nanoseconds, so rounding down would lose the first picture.
    pub(crate) fn next(&mut self, pts: Duration) -> u64 {
        let mut us = (pts.as_nanos().div_ceil(1_000) as u64).max(FIRST_PICTURE_US);
        while self.recent.contains(&us) {
            us += 1;
        }
        if self.recent.len() == RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(us);
        us
    }

    /// Forgets all pictures after a flush: the decoder holds none of them.
    pub(crate) fn clear(&mut self) {
        self.recent.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Decode order of one group with B-pictures: I0 P4 B2 b1 b3, P8 B6 b5 b7, ...
    fn decode_order(frames: u64) -> Vec<u64> {
        let mut order = vec![0];
        for start in (0..frames).step_by(4) {
            order.extend([4, 2, 1, 3].map(|n| start + n));
        }
        order
    }

    /// Runs an hour of pictures and checks that each gets its own time, in
    /// display order, no earlier than asked and less than `slack_us` later.
    fn check(name: &str, frames: u64, slack_us: u64, pts: impl Fn(u64) -> Duration) {
        let mut stamps = InputStamps::default();
        let mut queued = Vec::new();
        for n in decode_order(frames) {
            queued.push((n, stamps.next(pts(n))));
        }
        let distinct: HashSet<u64> = queued.iter().map(|&(_, us)| us).collect();
        assert_eq!(distinct.len(), queued.len(), "{name}: two pictures share a time");
        queued.sort_unstable();
        for pair in queued.windows(2) {
            assert!(pair[0].1 < pair[1].1, "{name}: display order changed at picture {}", pair[1].0);
        }
        for &(n, us) in &queued {
            let out = Duration::from_micros(us);
            assert!(out >= pts(n), "{name}: picture {n} is early");
            if n > 0 {
                assert!(
                    out - pts(n) < Duration::from_micros(slack_us),
                    "{name}: picture {n} moved by {:?}",
                    out - pts(n)
                );
            }
        }
    }

    #[test]
    fn real_frame_rates_get_one_time_per_picture() {
        for (name, num, den) in [
            ("23.976", 24_000u64, 1_001u64),
            ("24", 24, 1),
            ("25", 25, 1),
            ("29.97", 30_000, 1_001),
            ("50", 50, 1),
            ("59.94", 60_000, 1_001),
        ] {
            let frames = 3_600 * num / den / 4 * 4;
            let seconds = |n: u64| n as f64 * den as f64 / num as f64;
            check(&format!("{name} exact"), frames, 1, |n| Duration::from_secs_f64(seconds(n)));
            // Matroska keeps whole milliseconds, MPEG-TS ticks of a 90 kHz clock.
            check(&format!("{name} mkv"), frames, 1, |n| {
                Duration::from_secs_f64((seconds(n) * 1e3).round() * 1e-3)
            });
            check(&format!("{name} ts"), frames, 1, |n| {
                Duration::from_secs_f64((seconds(n) * 9e4).round() / 9e4)
            });
        }
    }

    #[test]
    fn a_repeated_container_time_still_gives_two_works() {
        let mut stamps = InputStamps::default();
        let at = Duration::from_millis(904_070);
        assert_eq!(stamps.next(at), 904_070_000);
        assert_eq!(stamps.next(at + Duration::from_millis(42)), 904_112_000);
        assert_eq!(stamps.next(at), 904_070_001);
        assert_eq!(stamps.next(at), 904_070_002);
    }

    #[test]
    fn the_first_picture_does_not_share_a_time_with_config_data() {
        let mut stamps = InputStamps::default();
        assert_eq!(stamps.next(Duration::ZERO), FIRST_PICTURE_US);
        // Two pictures clamped to the start of the film.
        assert_eq!(stamps.next(Duration::ZERO), FIRST_PICTURE_US + 1);
    }

    #[test]
    fn a_flush_gives_the_exact_time_again() {
        let mut stamps = InputStamps::default();
        let at = Duration::from_millis(5_000);
        assert_eq!(stamps.next(at), 5_000_000);
        stamps.clear();
        assert_eq!(stamps.next(at), 5_000_000);
    }
}
