//! The order in which a platform decoder and its surface are given back.

/// A started decoder. Dropping it deletes it, and returns only when the
/// decoder has let go of its surface.
pub(crate) trait Decoder {
    type Error: std::fmt::Debug;
    fn stop(&self) -> Result<(), Self::Error>;
}

/// The right to draw into one surface. Dropping it without `release` says that
/// the surface may still be in use, and holds it for good.
pub(crate) trait Lease {
    fn release(self);
}

/// Stops and deletes the decoder, drops the window, then releases the surface.
///
/// A decoder that has reported an error always refuses `stop`: Android answers
/// at once and leaves the shutdown to the delete. So a refused `stop` says
/// nothing about the surface, and the delete is the proof. A delete that hangs
/// or panics never reaches the release, and the surface stays held.
pub(crate) fn give_back<D: Decoder, W, L: Lease>(
    decoder: Option<D>,
    window: &mut Option<W>,
    lease: &mut Option<L>,
) {
    if let Some(decoder) = decoder {
        if let Err(e) = decoder.stop() {
            eprintln!("[peartube-android] codec stop failed: {e:?}; deleting it");
        }
        // The decoder can draw through `window`, so it goes first.
        drop(decoder);
    }
    drop(window.take());
    if let Some(lease) = lease.take() {
        lease.release();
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
        released: bool,
    }
    impl Lease for Surface<'_> {
        fn release(mut self) {
            self.released = true;
            self.log.borrow_mut().push("surface free");
        }
    }
    impl Drop for Surface<'_> {
        fn drop(&mut self) {
            if !self.released {
                self.log.borrow_mut().push("surface held");
            }
        }
    }

    fn run(failed: bool, delete_panics: bool) -> Vec<&'static str> {
        let log = Log::default();
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let mut window = Some(Window(&log));
            let mut lease = Some(Surface { log: &log, released: false });
            give_back(Some(Codec { log: &log, failed, delete_panics }), &mut window, &mut lease);
        }));
        log.into_inner()
    }

    #[test]
    fn a_failed_decoder_gives_its_surface_back_once_it_is_deleted() {
        assert_eq!(run(true, false), ["stop", "delete", "window", "surface free"]);
    }

    #[test]
    fn a_healthy_decoder_gives_its_surface_back_in_the_same_order() {
        assert_eq!(run(false, false), ["stop", "delete", "window", "surface free"]);
    }

    #[test]
    fn a_decoder_that_cannot_be_deleted_keeps_its_surface_held() {
        assert_eq!(run(true, true), ["stop", "surface held", "window"]);
    }
}
