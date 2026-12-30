//! The order in which a platform decoder and its surface are given back.

/// A started decoder. Dropping it deletes it.
pub(crate) trait Decoder {
    type Error: std::fmt::Debug;
    fn stop(&self) -> Result<(), Self::Error>;
}

/// The right to draw into one surface. Dropping it without `release` or
/// `retire` holds the surface for good.
pub(crate) trait Lease {
    /// Nothing uses the surface any more: another decoder may take it.
    fn release(self);
    /// The surface may still be in use: no decoder may take it again, but its
    /// owner may replace it with a new one.
    fn retire(self);
}

/// Stops and deletes the decoder, drops the window, then gives the surface back.
///
/// A decoder that has reported an error refuses `stop`. Its delete is no proof
/// that it let go of the surface: Android can finish the shutdown later, on a
/// thread of its own, and hides that from the caller. So that surface is
/// retired, not released. A delete that hangs or panics does neither, and the
/// surface stays held.
///
/// `blacken` takes a refused video's last picture off the window.
pub(crate) fn give_back<D: Decoder, W, L: Lease>(
    decoder: Option<D>,
    window: &mut Option<W>,
    lease: &mut Option<L>,
    blacken: Option<&dyn Fn(&W)>,
) {
    let mut stopped = true;
    if let Some(decoder) = decoder {
        if let Err(e) = decoder.stop() {
            eprintln!("[peartube-android] codec stop failed: {e:?}; retiring its surface");
            stopped = false;
        }
        // The decoder can draw through `window`, so it goes first.
        drop(decoder);
    }
    if let (Some(blacken), Some(window)) = (blacken, window.as_ref()) {
        blacken(window);
    }
    drop(window.take());
    if let Some(lease) = lease.take() {
        if stopped {
            lease.release();
        } else {
            lease.retire();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    type Log = RefCell<Vec<&'static str>>;

    struct Codec<'a> {
        log: &'a Log,
        failed: bool,
        delete_panics: bool,
    }
    impl Decoder for Codec<'_> {
        type Error = &'static str;
        fn stop(&self) -> Result<(), &'static str> {
            self.log.borrow_mut().push("stop");
            if self.failed { Err("the codec already failed") } else { Ok(()) }
        }
    }
    impl Drop for Codec<'_> {
        fn drop(&mut self) {
            if self.delete_panics {
                panic!("delete failed");
            }
            self.log.borrow_mut().push("delete");
        }
    }

    struct Window<'a>(&'a Log);
    impl Drop for Window<'_> {
        fn drop(&mut self) {
            self.0.borrow_mut().push("window");
        }
    }

    struct Surface<'a> {
        log: &'a Log,
        given_back: bool,
    }
    impl Lease for Surface<'_> {
        fn release(mut self) {
            self.given_back = true;
            self.log.borrow_mut().push("surface free");
        }
        fn retire(mut self) {
            self.given_back = true;
            self.log.borrow_mut().push("surface retired");
        }
    }
    impl Drop for Surface<'_> {
        fn drop(&mut self) {
            if !self.given_back {
                self.log.borrow_mut().push("surface held");
            }
        }
    }

    fn run(failed: bool, delete_panics: bool, refused: bool) -> Vec<&'static str> {
        let log = Log::default();
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let mut window = Some(Window(&log));
            let mut lease = Some(Surface { log: &log, given_back: false });
            let blacken = |window: &Window| window.0.borrow_mut().push("black");
            let blacken: Option<&dyn Fn(&Window)> = if refused { Some(&blacken) } else { None };
            give_back(Some(Codec { log: &log, failed, delete_panics }), &mut window, &mut lease, blacken);
        }));
        log.into_inner()
    }

    #[test]
    fn a_failed_decoder_retires_its_surface_once_it_is_deleted() {
        assert_eq!(run(true, false, false), ["stop", "delete", "window", "surface retired"]);
    }

    #[test]
    fn a_healthy_decoder_gives_its_surface_back_in_the_same_order() {
        assert_eq!(run(false, false, false), ["stop", "delete", "window", "surface free"]);
    }

    /// The decoder and its GPU output let go of the window first. The next video gets the surface after.
    #[test]
    fn a_refused_video_leaves_a_black_window() {
        assert_eq!(run(false, false, true), ["stop", "delete", "black", "window", "surface free"]);
        assert_eq!(run(true, false, true), ["stop", "delete", "black", "window", "surface retired"]);
        assert_eq!(run(true, true, true), ["stop", "surface held", "window"]);
    }

    #[test]
    fn a_decoder_that_cannot_be_deleted_keeps_its_surface_held() {
        assert_eq!(run(true, true, false), ["stop", "surface held", "window"]);
    }
}
