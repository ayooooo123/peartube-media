//! Pure Android policy: a paused hardware decoder shows its held frame on a
//! replacement surface at once.
//!
//! Android destroys the video surface when the screen turns off or the window
//! changes (for example System PiP), and the codec owner moves to the new
//! surface. During playback the next due frame paints it on time. While the
//! clock stands still (paused or buffering), it never reaches the held frame,
//! so the new surface stayed black until Play. A first open, a paused seek on
//! the same surface, and end of stream still wait for the clock. Each new
//! surface gets one try, so a failed render never lets later frames show.
//!
//! Kept outside `#[cfg(target_os = "android")]` so host `cargo test` exercises it.

#![forbid(unsafe_code)]

/// The output surface that last showed a decoded picture, or got its one
/// paused try.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct PaintedSurface(Option<u64>);

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl PaintedSurface {
    /// Records that `surface` shows a decoded picture, or got its paused try.
    pub(crate) fn record(&mut self, surface: u64) {
        self.0 = Some(surface);
    }

    /// True when a paused owner should render its held frame on `surface` now:
    /// an earlier surface showed a picture, `surface` had no try yet, and the
    /// frame is not end of stream (that one still waits for Play).
    pub(crate) fn show_held_while_paused(&self, surface: u64, eos: bool) -> bool {
        !eos && self.0.is_some_and(|painted| painted != surface)
    }
}

#[cfg(test)]
mod tests {
    use super::PaintedSurface;

    #[test]
    fn first_open_waits_for_the_clock() {
        assert!(!PaintedSurface::default().show_held_while_paused(1, false));
    }

    #[test]
    fn replacement_surface_shows_one_held_frame_while_paused() {
        let mut painted = PaintedSurface::default();
        painted.record(1);
        assert!(painted.show_held_while_paused(2, false));
        painted.record(2);
        assert!(
            !painted.show_held_while_paused(2, false),
            "later frames wait for the clock, so a paused picture does not advance"
        );
    }

    #[test]
    fn paused_seek_on_the_same_surface_keeps_waiting_for_the_clock() {
        let mut painted = PaintedSurface::default();
        painted.record(1);
        assert!(!painted.show_held_while_paused(1, false));
    }

    #[test]
    fn end_of_stream_on_a_replacement_surface_waits_for_play() {
        let mut painted = PaintedSurface::default();
        painted.record(1);
        assert!(!painted.show_held_while_paused(2, true));
    }
}
