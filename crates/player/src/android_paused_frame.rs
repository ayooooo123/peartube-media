//! Pure Android policy: a paused hardware decoder shows its held frame on a
//! replacement surface at once.
//!
//! Android destroys the video surface when the screen turns off or the window
//! changes (for example System PiP), and the codec owner moves to the new
//! surface. During playback the next due frame paints it on time. While
//! paused, the clock never reaches the held frame, so the new surface stayed
//! black until Play. A first open, and a paused seek on the same surface,
//! still wait for the clock.
//!
//! Kept outside `#[cfg(target_os = "android")]` so host `cargo test` exercises it.

#![forbid(unsafe_code)]

/// The output surface that last showed a decoded picture.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct PaintedSurface(Option<u64>);

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl PaintedSurface {
    /// Records that `surface` now shows a decoded picture.
    pub(crate) fn record(&mut self, surface: u64) {
        self.0 = Some(surface);
    }

    /// True when a paused owner should render its held frame on `surface` now:
    /// an earlier surface showed a picture and `surface` has none yet.
    pub(crate) fn show_held_while_paused(&self, surface: u64) -> bool {
        self.0.is_some_and(|painted| painted != surface)
    }
}

#[cfg(test)]
mod tests {
    use super::PaintedSurface;

    #[test]
    fn first_open_waits_for_the_clock() {
        assert!(!PaintedSurface::default().show_held_while_paused(1));
    }

    #[test]
    fn replacement_surface_shows_one_held_frame_while_paused() {
        let mut painted = PaintedSurface::default();
        painted.record(1);
        assert!(painted.show_held_while_paused(2));
        painted.record(2);
        assert!(
            !painted.show_held_while_paused(2),
            "later frames wait for the clock, so a paused picture does not advance"
        );
    }

    #[test]
    fn paused_seek_on_the_same_surface_keeps_waiting_for_the_clock() {
        let mut painted = PaintedSurface::default();
        painted.record(1);
        assert!(!painted.show_held_while_paused(1));
    }
}
