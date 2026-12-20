//! Pure Android policy: a paused hardware decoder shows its held frame on a
//! replacement surface at once.
//!
//! Android destroys the video surface when the screen turns off or the window
//! changes (for example System PiP), and the codec owner moves to the new
//! surface. During playback the next due frame paints it on time. While the
//! clock stands still (paused or buffering), it never reaches the held frame,
//! so the new surface stayed black until Play. A first open, a paused seek on
//! the same surface, and end of stream still wait for the clock.
//!
//! Each new surface gets one try. After it, the owner takes no more decoder
//! output until Play, as if the shown frame were still held. So a failed
//! render never lets later frames show, and end of stream still waits for Play.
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
    /// Records that `surface` shows a decoded picture.
    pub(crate) fn record(&mut self, surface: u64) {
        self.0 = Some(surface);
    }

    /// True when a paused owner should render its held frame on `surface` now:
    /// an earlier surface showed a picture, `surface` had no try yet, and the
    /// frame is not end of stream. A true answer records the try, so each
    /// surface gets one, even when the render fails.
    pub(crate) fn claim_paused_render(&mut self, surface: u64, eos: bool) -> bool {
        let claim = !eos && self.0.is_some_and(|painted| painted != surface);
        if claim {
            self.0 = Some(surface);
        }
        claim
    }
}

/// The producer whose frame a paused owner rendered. Until Play, the owner
/// takes no more decoder output from it, as if that frame were still held.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct PausedHold(Option<u64>);

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl PausedHold {
    /// Records that the paused owner rendered a frame from `producer`.
    pub(crate) fn rendered(&mut self, producer: u64) {
        self.0 = Some(producer);
    }

    /// True while the owner must leave decoder output alone: it is not playing
    /// and its paused render came from `producer`. Play ends the hold.
    pub(crate) fn blocks_output(&mut self, playing: bool, producer: u64) -> bool {
        if playing {
            self.0 = None;
        }
        self.0 == Some(producer)
    }
}

#[cfg(test)]
mod tests {
    use super::{PaintedSurface, PausedHold};

    #[test]
    fn first_open_waits_for_the_clock() {
        assert!(!PaintedSurface::default().claim_paused_render(1, false));
    }

    #[test]
    fn replacement_surface_gets_one_paused_render() {
        let mut painted = PaintedSurface::default();
        painted.record(1);
        assert!(painted.claim_paused_render(2, false));
        assert!(
            !painted.claim_paused_render(2, false),
            "one try per surface, even after a failed render, so a paused picture does not advance"
        );
    }

    #[test]
    fn paused_seek_on_the_same_surface_keeps_waiting_for_the_clock() {
        let mut painted = PaintedSurface::default();
        painted.record(1);
        assert!(!painted.claim_paused_render(1, false));
    }

    #[test]
    fn end_of_stream_on_a_replacement_surface_waits_for_play() {
        let mut painted = PaintedSurface::default();
        painted.record(1);
        assert!(!painted.claim_paused_render(2, true));
    }

    #[test]
    fn paused_render_holds_later_output_until_play() {
        let mut hold = PausedHold::default();
        assert!(!hold.blocks_output(false, 7));
        hold.rendered(7);
        assert!(
            hold.blocks_output(false, 7),
            "later frames and end of stream wait for Play"
        );
        assert!(!hold.blocks_output(true, 7));
        assert!(
            !hold.blocks_output(false, 7),
            "after Play, a new pause takes output as before"
        );
    }

    #[test]
    fn new_request_while_paused_takes_output() {
        let mut hold = PausedHold::default();
        hold.rendered(7);
        assert!(!hold.blocks_output(false, 8));
    }
}
