//! When a decoded hardware picture goes to the display.

use crate::backend::{ProducerId, SinkError, VideoError};

/// What a picture that the codec could not release means for the video. Another decoder can take over, but none
/// shows Profile 5 in its right colours.
pub(crate) fn failed_release(profile5: bool, why: String) -> VideoError {
    if profile5 {
        VideoError::Unsupported
    } else {
        VideoError::Sink(SinkError::Fallback(why))
    }
}

/// Puts an error of the decoder where the engine reads it. A refusal stays: a fallback in its place could end the
/// film without a word.
pub(crate) fn record_error(slot: &mut Option<(ProducerId, VideoError)>, producer: ProducerId, err: VideoError) {
    if matches!(slot, Some((of, VideoError::Unsupported)) if *of == producer) {
        return;
    }
    *slot = Some((producer, err));
}

/// A picture this far behind the clock is not shown.
const LATE_NS: i64 = 65_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Release {
    /// Too late to show: give the buffer back and count a dropped frame.
    Late,
    /// Hand it to the display now.
    Show,
    /// Hold it: it is due later.
    Wait,
}

/// Decides for a picture due at `target`, at the time `now`, with the display
/// taking pictures up to `lead` early. All in nanoseconds.
pub(crate) fn release(target: i64, now: i64, lead: i64) -> Release {
    if target < now - LATE_NS {
        Release::Late
    } else if target <= now + lead {
        Release::Show
    } else {
        Release::Wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fallback near the end of a film counts as its end. No other decoder shows Profile 5 right, so there the
    /// picture would be missing without a word.
    #[test]
    fn a_failed_release_refuses_profile5_and_leaves_other_films_their_fallback() {
        let other = failed_release(false, "release buffer".into());
        assert!(matches!(other, VideoError::Sink(SinkError::Fallback(why)) if why == "release buffer"));
        assert!(matches!(failed_release(true, "release buffer".into()), VideoError::Unsupported));
    }

    /// The buffer of a refused picture is released after the refusal, and that can fail too.
    #[test]
    fn a_later_error_does_not_hide_a_refusal() {
        let fallback = || VideoError::Sink(SinkError::Fallback("release".into()));
        let (film, next) = (ProducerId(1), ProducerId(2));
        let mut slot = None;
        record_error(&mut slot, film, fallback());
        record_error(&mut slot, film, VideoError::Unsupported);
        assert!(matches!(slot, Some((p, VideoError::Unsupported)) if p == film));
        record_error(&mut slot, film, fallback());
        assert!(matches!(slot, Some((p, VideoError::Unsupported)) if p == film), "{slot:?}");
        record_error(&mut slot, next, fallback());
        assert!(matches!(slot, Some((p, VideoError::Sink(_))) if p == next), "{slot:?}");
        // A new request clears the slot.
        slot = None;
        record_error(&mut slot, film, fallback());
        assert!(matches!(slot, Some((p, VideoError::Sink(_))) if p == film), "{slot:?}");
    }

    #[test]
    fn only_a_picture_past_the_limit_is_late() {
        let (now, lead) = (10_000_000_000, 50_000_000);
        assert_eq!(release(now - LATE_NS - 1, now, lead), Release::Late);
        assert_eq!(release(now - LATE_NS, now, lead), Release::Show);
        assert_eq!(release(now + lead, now, lead), Release::Show);
        assert_eq!(release(now + lead + 1, now, lead), Release::Wait);
    }

    /// The owner's loop over a film at 23.976 fps whose decoder stops for 300 ms:
    /// every picture is shown or counted late, once.
    #[test]
    fn a_stall_counts_each_late_picture_once() {
        let due = |n: i64| 1_000_000_000 + n * 1_001_000_000_000 / 24_000;
        let ready = |n: i64| if n < 48 { due(n) - 80_000_000 } else { (due(48) + 300_000_000).max(due(n) - 80_000_000) };
        let (mut now, mut shown, mut late) = (due(0) - 80_000_000, 0, 0);
        for n in 0..240 {
            now = now.max(ready(n));
            loop {
                match release(due(n), now, 11_000_000) {
                    Release::Late => late += 1,
                    Release::Show => shown += 1,
                    Release::Wait => {
                        now += 3_000_000;
                        continue;
                    }
                }
                break;
            }
        }
        // Pictures 48 to 53 are more than 65 ms late when the decoder returns.
        assert_eq!((shown, late), (234, 6));
    }
}
