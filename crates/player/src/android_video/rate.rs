//! Rate keys of the decoder's `MediaFormat`.
//!
//! Without them a Codec2 decoder plans for best effort at a default 30 fps.

use crate::backend::{SinkError, VideoError};

/// One numeric `MediaFormat` entry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FormatNumber {
    Int(i32),
    Float(f32),
}

/// Realtime priority, and the rate the film plays at.
///
/// `operating-rate` sets the decoder's resources and clocks. It equals the
/// film's rate, as the player has no fast playback: less would let the decoder
/// run too slowly, and more (some apps ask for the maximum) makes a slow device
/// refuse the format or run hot. An unknown rate is left out, not guessed.
pub(crate) fn rate_keys(fps: Option<f32>) -> Vec<(&'static str, FormatNumber)> {
    let mut keys = vec![("priority", FormatNumber::Int(0))];
    if let Some(fps) = fps {
        keys.push(("frame-rate", FormatNumber::Float(fps)));
        keys.push(("operating-rate", FormatNumber::Float(fps)));
    }
    keys
}

/// Opens a decoder with the rate keys, and once more without them when it
/// refuses the format. `open` gets whether to set the keys.
pub(crate) fn open_with_rate<T>(
    mut open: impl FnMut(bool) -> Result<T, VideoError>,
) -> Result<T, VideoError> {
    match open(true) {
        Err(VideoError::Sink(SinkError::Fallback(_))) => open(false),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_decoder_plans_for_realtime_at_the_film_rate() {
        for fps in [24_000.0 / 1_001.0, 24.0, 25.0, 30_000.0 / 1_001.0, 50.0, 60_000.0 / 1_001.0] {
            assert_eq!(
                rate_keys(Some(fps)),
                [
                    ("priority", FormatNumber::Int(0)),
                    ("frame-rate", FormatNumber::Float(fps)),
                    ("operating-rate", FormatNumber::Float(fps)),
                ]
            );
        }
    }

    #[test]
    fn an_unknown_rate_is_not_guessed() {
        assert_eq!(rate_keys(None), [("priority", FormatNumber::Int(0))]);
    }

    fn refused() -> VideoError {
        VideoError::Sink(SinkError::Fallback("configure".into()))
    }

    #[test]
    fn a_decoder_that_refuses_the_rate_opens_without_it() {
        let mut tries = Vec::new();
        let opened = open_with_rate(|rate| {
            tries.push(rate);
            if rate { Err(refused()) } else { Ok("decoder") }
        });
        assert_eq!(opened.unwrap(), "decoder");
        assert_eq!(tries, [true, false]);
    }

    #[test]
    fn a_superseded_open_is_not_tried_again() {
        let mut tries = 0;
        let opened: Result<(), _> = open_with_rate(|_| {
            tries += 1;
            Err(VideoError::Superseded)
        });
        assert!(matches!(opened, Err(VideoError::Superseded)));
        assert_eq!(tries, 1);
    }

    #[test]
    fn a_decoder_that_refuses_both_formats_reports_it() {
        let opened: Result<(), _> = open_with_rate(|_| Err(refused()));
        assert!(matches!(opened, Err(VideoError::Sink(SinkError::Fallback(_)))));
    }
}
