#[path = "../src/android/position.rs"]
mod position;
use position::observe;
#[cfg(test)]
mod tests {
    use super::observe;

    #[test]
    fn startup_needs_a_hardware_timestamp() {
        assert_eq!(observe(0.0, 48000, 48000, 1_000_000_000, 1_100_000_000, None, 0.0), (0.0, None));
    }

    #[test]
    fn resume_rejects_old_run_timestamps_without_extrapolating() {
        let old = Some((4800.0, 1_100_000_000));
        assert_eq!(observe(4800.0, 48000, 9600, 2_000_000_000, 2_100_000_000, old, 4800.0), (4800.0, None));
        let fresh = Some((4800.0, 2_100_000_000));
        assert_eq!(observe(4800.0, 48000, 9600, 2_000_000_000, 2_110_000_000, fresh, 6000.0), (5280.0, fresh));
    }

    #[test]
    fn late_device_correction_cannot_move_presented_time_backwards() {
        let first = observe(0.0, 48000, 9600, 1_000_000_000, 1_020_000_000, Some((0.0, 1_000_000_000)), 960.0).0;
        assert_eq!(first, 960.0);
        let corrected = Some((480.0, 1_020_000_000));
        assert_eq!(observe(first, 48000, 9600, 1_000_000_000, 1_025_000_000, corrected, 1920.0), (960.0, corrected));
        assert_eq!(observe(first, 48000, 9600, 1_000_000_000, 1_050_000_000, corrected, 1920.0).0, 1920.0);
    }

    #[test]
    fn starvation_and_fresh_stream_reset_bound_the_position() {
        let ts = Some((0.0, 1_000_000_000));
        assert_eq!(observe(0.0, 48000, 480, 1_000_000_000, 1_200_000_000, ts, 480.0).0, 480.0);
        assert_eq!(observe(480.0, 48000, 480, 1_000_000_000, 1_300_000_000, None, 480.0), (480.0, None));
        assert_eq!(observe(0.0, 48000, 480, 2_000_000_000, 2_100_000_000, ts, 0.0), (0.0, None));
    }

    #[test]
    fn drained_resume_uses_consumed_frames_without_inventing_a_time_anchor() {
        assert_eq!(observe(20701.232, 48000, 24000, 2_000_000_000, 3_000_000_000, None, 24000.0), (24000.0, None));
    }

    #[test]
    fn resume_seeds_soft_anchor_for_monotonic_ns_at_continuity() {
        use std::time::Duration;
        let mut tracker = super::position::ClockTracker::new();
        tracker.rate = 48_000;
        tracker.base = Some(Duration::ZERO);
        tracker.written = 96_000; // 2.0 s written

        // Initial startup: never paused, so no resume anchor is fabricated.
        tracker.on_play(1_000_000_000, 0.0);
        assert_eq!(
            tracker.monotonic_ns_at(Duration::from_millis(100), 1_050_000_000, None, 0.0),
            None,
            "initial startup must still wait for a hardware timestamp"
        );

        // Hardware timestamp arrives and advances playback to 1.0 s (48_000 frames).
        let (frames, anc, _) = tracker.observe_at(
            2_000_000_000,
            Some((48_000.0, 2_000_000_000)),
            48_000.0,
        );
        assert_eq!(frames, 48_000.0);
        assert!(anc.is_some());

        // User pauses for 3 seconds, then resumes at t = 5.0 s.
        tracker.on_pause();
        assert_eq!(
            tracker.monotonic_ns_at(Duration::from_millis(1040), 4_000_000_000, None, 48_000.0),
            None
        );
        tracker.on_play(5_000_000_000, 48_000.0);

        // Immediately after resume (no fresh hardware timestamp yet, frames_read
        // still stuck at 48_000): monotonic_ns_at must return a smooth target!
        let stale_ts = Some((48_000.0, 2_000_000_000));
        let target_1040 = tracker
            .monotonic_ns_at(Duration::from_millis(1040), 5_020_000_000, stale_ts, 48_000.0)
            .expect("resume must immediately provide a smooth soft anchor");
        assert_eq!(target_1040, 5_040_000_000);
        assert!((tracker.held_frames - 48_960.0).abs() < 1.0);

        // At t = 5.100 s, frames_read advances on a legacy/HDMI path without getTimestamp:
        // handoff to read_anchor must be monotonic and smooth (no jump backwards).
        let prev_held = tracker.held_frames;
        let (f_read, anc_read, fb) = tracker.observe_at(5_100_000_000, None, 52_500.0);
        assert!(f_read >= prev_held, "frames moved backwards on read_anchor handoff");
        assert!(anc_read.is_some());
        assert_eq!(fb, Some(super::position::FallbackKind::Read));
        assert!(tracker.resume_anchor.is_none());

        // Later a fresh hardware timestamp arrives: takes over cleanly without going backwards.
        let prev_held2 = tracker.held_frames;
        let fresh_ts = Some((54_000.0, 5_150_000_000));
        let (f_hw, anc_hw, fb_hw) = tracker.observe_at(5_160_000_000, fresh_ts, 54_000.0);
        assert!(f_hw >= prev_held2, "frames moved backwards on hardware timestamp takeover");
        assert_eq!(anc_hw, fresh_ts);
        assert_eq!(fb_hw, None);
    }

    #[test]
    fn resume_anchor_expires_if_hardware_stalls() {
        use std::time::Duration;
        let mut tracker = super::position::ClockTracker::new();
        tracker.rate = 48_000;
        tracker.base = Some(Duration::ZERO);
        tracker.written = 96_000;
        tracker.held_frames = 24_000.0;
        tracker.on_pause();
        tracker.on_play(5_000_000_000, 24_000.0);

        // Within RESUME_ANCHOR_MAX_NS (500 ms), soft anchor is active.
        assert!(tracker
            .monotonic_ns_at(Duration::from_millis(600), 5_100_000_000, None, 24_000.0)
            .is_some());

        // Past RESUME_ANCHOR_MAX_NS with no fresh timestamp or frames_read progress,
        // soft anchor expires rather than extrapolating indefinitely.
        assert_eq!(
            tracker.monotonic_ns_at(
                Duration::from_millis(1200),
                5_000_000_000 + super::position::RESUME_ANCHOR_MAX_NS + 1,
                None,
                24_000.0,
            ),
            None
        );
        assert!(tracker.resume_anchor.is_none());
    }

    #[test]
    fn iec61937_short_buffer_extrapolates_while_flowing_and_stops_when_drained() {
        use std::time::Duration;
        // 192 kHz IEC61937 E-AC-3 stream with 12,292-frame (64.02 ms) AudioTrack buffer.
        let mut tracker = super::position::ClockTracker::new();
        tracker.rate = 192_000;
        tracker.base = Some(Duration::ZERO);
        tracker.written = 12_292;
        tracker.on_play(1_000_000_000, 0.0);

        // Playback advances via frames_read fallback to 7,680 frames (40 ms), leaving 24.02 ms buffered.
        let target_100ms = tracker
            .monotonic_ns_at(Duration::from_millis(100), 1_040_000_000, None, 7_680.0)
            .expect("actively flowing 64 ms IEC61937 buffer must extrapolate 60 ms ahead of now");
        assert_eq!(target_100ms, 1_100_000_000);

        // Once audio genuinely drains dry (frames reaches written), stop extrapolating past written.
        assert_eq!(
            tracker.monotonic_ns_at(Duration::from_millis(100), 1_200_000_000, None, 12_292.0),
            None,
            "drained audio buffer must not extrapolate future video targets"
        );
    }

    #[test]
    fn confirmed_presentation_does_not_advance_on_extrapolation_when_stalled() {
        use std::time::Duration;
        let mut tracker = super::position::ClockTracker::new();
        tracker.rate = 48_000;
        tracker.base = Some(Duration::ZERO);
        tracker.written = 48_000; // 1.0 s written
        tracker.on_play(1_000_000_000, 0.0);

        // 1) write_anchor extrapolation advances held_frames when no hardware timestamp arrives,
        //    but confirmed_frames must stay at 0 and confirmed_presented() must remain None.
        tracker.write_anchor = Some((24_000.0, 1_000_000_000));
        let (extrap, _, _) = tracker.observe_at(1_500_000_000, None, 0.0);
        assert_eq!(extrap, 48_000.0, "sync clock extrapolates to written");
        assert_eq!(tracker.confirmed_frames, 0.0, "write_anchor must never advance confirmed_frames");
        assert_eq!(tracker.confirmed_presented(), None);

        // 2) Legacy frames_read without a verified hardware timestamp advances sync clock
        //    (read_anchor), but must NOT advance confirmed_frames or confirmed_presented().
        tracker.write_anchor = None;
        let (read_extrap, _, _) = tracker.observe_at(1_600_000_000, None, 4_800.0);
        assert!(read_extrap >= 4_800.0);
        assert_eq!(
            tracker.confirmed_frames, 0.0,
            "legacy frames_read without hardware timestamp proof must never advance confirmed_frames"
        );
        assert_eq!(tracker.confirmed_presented(), None);

        // 3) Hardware timestamp reports 9,600 frames (200 ms) at t=2.0 s, then stalls until t=2.5 s:
        //    sync clock extrapolates to 700 ms, while confirmed_presented stays at 200 ms.
        let (ts_extrap, _, _) = tracker.observe_at(2_500_000_000, Some((9_600.0, 2_000_000_000)), 9_600.0);
        assert!(ts_extrap >= 33_600.0, "timestamp wall-clock extrapolation advances sync clock");
        assert_eq!(
            tracker.confirmed_frames, 9_600.0,
            "confirmed_frames must use raw timestamp.frame_position without wall-clock extrapolation"
        );
        assert_eq!(tracker.confirmed_presented(), Some(Duration::from_millis(200)));
    }

    #[test]
    fn frames_read_without_timestamp_proof_including_suspend_never_advances_confirmed_presentation() {
        use std::time::Duration;
        let mut tracker = super::position::ClockTracker::new();
        tracker.rate = 48_000;
        tracker.base = Some(Duration::ZERO);
        tracker.written = 48_000;
        tracker.on_play(1_000_000_000, 0.0);

        // Legacy frames_read advances without any verified timestamp (e.g. AOSP legacy fallback):
        // confirmed presentation must remain None.
        let _ = tracker.observe_at(1_200_000_000, None, 9_600.0);
        assert_eq!(tracker.confirmed_frames, 0.0);
        assert_eq!(tracker.confirmed_presented(), None);

        // Now a verified hardware timestamp confirms 4,800 frames (100 ms).
        let _ = tracker.observe_at(1_300_000_000, Some((4_800.0, 1_300_000_000)), 9_600.0);
        assert_eq!(tracker.confirmed_frames, 4_800.0);
        assert_eq!(tracker.confirmed_presented(), Some(Duration::from_millis(100)));

        // Simulate suspend / pause + resume where legacy frames_read jumps ahead to an estimated
        // render position (24,000 frames) with only a stale pre-resume timestamp or None:
        // confirmed presentation must remain pinned at 4,800 frames (100 ms).
        tracker.on_pause();
        tracker.clear_anchors();
        tracker.on_play(2_000_000_000, 24_000.0);
        let stale_ts = Some((19_200.0, 1_900_000_000));
        let _ = tracker.observe_at(2_100_000_000, stale_ts, 24_000.0);
        let _ = tracker.observe_at(2_200_000_000, None, 36_000.0);
        assert_eq!(
            tracker.confirmed_frames, 4_800.0,
            "frames_read and stale pre-resume timestamps must not advance confirmed_frames across suspend"
        );
        assert_eq!(tracker.confirmed_presented(), Some(Duration::from_millis(100)));
    }
}
