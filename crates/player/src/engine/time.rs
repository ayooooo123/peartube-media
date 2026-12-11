//! Checked media timestamp conversions and presentation-origin state.

use oxideav_core::TimeBase;
use std::time::Duration;

/// Maximum media timestamp representable safely in both `Duration` additions
/// and signed 64-bit nanosecond clock math (~146 years).
pub(crate) const MAX_MEDIA_DURATION: Duration = Duration::from_nanos((i64::MAX as u64) / 2);

/// Converts non-negative finite seconds into a [`Duration`].
/// Returns `None` for NaN, negative values, infinities, or values exceeding `Duration::MAX`.
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) fn secs_to_duration(secs: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(secs).ok()
}

/// Clamps finite negative seconds to zero before checked conversion into [`Duration`].
/// Returns `None` for NaN, infinities, or values exceeding `Duration::MAX`.
pub(crate) fn nonneg_secs_to_duration(secs: f64) -> Option<Duration> {
    if !secs.is_finite() {
        return None;
    }
    Duration::try_from_secs_f64(secs.max(0.0)).ok()
}

/// Converts a container time base and tick count into a non-negative [`Duration`].
/// Returns `None` when the time base is invalid or the product is non-finite / overflows `Duration`.
pub(crate) fn ticks_to_duration(tb: TimeBase, ticks: i64) -> Option<Duration> {
    if !tb.is_valid() || !tb.seconds_of(1).is_finite() {
        return None;
    }
    nonneg_secs_to_duration(tb.seconds_of(ticks))
}

/// Video presentation start threshold for a seek generation.
///
/// Keeps the "hide pictures until gradual recovery finishes" state distinct from
/// real media timestamps so a `Duration::MAX` sentinel never reaches the master
/// clock or recovery seeks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentFrom {
    At(Duration),
    HiddenUntilRecovery,
}

impl PresentFrom {
    /// Threshold handed to the platform video sink (`Duration::MAX` hides pictures
    /// until gradual recovery completes).
    pub(crate) fn for_sink(self) -> Duration {
        match self {
            Self::At(at) => at,
            Self::HiddenUntilRecovery => Duration::MAX,
        }
    }

    /// Position to hold across an output-unavailable / revision-change recovery seek.
    pub(crate) fn recovery_position(self, master_now: Duration) -> Duration {
        match self {
            Self::At(at) => at.max(master_now),
            Self::HiddenUntilRecovery => master_now,
        }
    }

    /// Best known media position for fallback recovery seeks when draining at EOF.
    pub(crate) fn or_master(self, master_now: Duration) -> Duration {
        match self {
            Self::At(at) => at,
            Self::HiddenUntilRecovery => master_now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_duration_helpers_reject_non_finite_and_overflow() {
        assert_eq!(secs_to_duration(f64::NAN), None);
        assert_eq!(secs_to_duration(f64::INFINITY), None);
        assert_eq!(secs_to_duration(f64::NEG_INFINITY), None);
        assert_eq!(secs_to_duration(-1.0), None);
        assert_eq!(secs_to_duration(1e20), None);
        assert_eq!(secs_to_duration(1.5), Some(Duration::from_millis(1500)));

        assert_eq!(nonneg_secs_to_duration(f64::NAN), None);
        assert_eq!(nonneg_secs_to_duration(f64::INFINITY), None);
        assert_eq!(nonneg_secs_to_duration(f64::NEG_INFINITY), None);
        assert_eq!(nonneg_secs_to_duration(1e20), None);
        assert_eq!(nonneg_secs_to_duration(-5.0), Some(Duration::ZERO));
        assert_eq!(nonneg_secs_to_duration(2.25), Some(Duration::from_millis(2250)));

        let ivf_extreme = TimeBase::new(3, 1);
        assert_eq!(ticks_to_duration(ivf_extreme, i64::MAX), None);
        assert_eq!(ticks_to_duration(ivf_extreme, 4), Some(Duration::from_secs(12)));
        assert_eq!(ticks_to_duration(TimeBase::new(1, 0), 10), None);
    }

    #[test]
    fn present_from_hidden_recovery_never_leaks_duration_max_to_recovery_seek() {
        let hidden = PresentFrom::HiddenUntilRecovery;
        assert_eq!(hidden.for_sink(), Duration::MAX);
        assert_eq!(hidden.recovery_position(Duration::from_secs(7)), Duration::from_secs(7));
        assert_eq!(hidden.or_master(Duration::from_secs(7)), Duration::from_secs(7));

        let at = PresentFrom::At(Duration::from_secs(12));
        assert_eq!(at.for_sink(), Duration::from_secs(12));
        assert_eq!(at.recovery_position(Duration::from_secs(7)), Duration::from_secs(12));
        assert_eq!(at.recovery_position(Duration::from_secs(15)), Duration::from_secs(15));
    }
}
