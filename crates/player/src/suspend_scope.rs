//! Pure per-player suspension state machine shared across platforms.
//!
//! Kept outside platform-gated modules so host `cargo test` always compiles
//! and verifies the suspension isolation and revision invariants.

use crate::backend::VideoOutput;
use std::sync::atomic::{AtomicU64, Ordering};

/// Per-player suspension state layered over a shared surface/display backend.
///
/// Packs `(revision << 1) | suspended` into one `AtomicU64` so readers never
/// observe a torn pair of availability and revision. Dropping the owning
/// player drops this scope, so suspension state cannot survive a closed player
/// or poison a subsequent player on the same backend.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct SuspendScope {
    packed: AtomicU64,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl SuspendScope {
    pub(crate) fn new() -> Self {
        Self {
            packed: AtomicU64::new(0),
        }
    }

    pub(crate) fn snapshot(&self) -> (u64, bool) {
        let raw = self.packed.load(Ordering::SeqCst);
        (raw >> 1, (raw & 1) != 0)
    }

    pub(crate) fn is_suspended(&self) -> bool {
        (self.packed.load(Ordering::SeqCst) & 1) != 0
    }

    pub(crate) fn set_suspended(&self, suspended: bool) {
        let bit = u64::from(suspended);
        let mut raw = self.packed.load(Ordering::SeqCst);
        loop {
            let next_rev = (raw >> 1).wrapping_add(1);
            let next = (next_rev << 1) | bit;
            match self.packed.compare_exchange_weak(
                raw,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => raw = actual,
            }
        }
    }

    /// Combines a shared surface [`VideoOutput`] with this scope's suspension
    /// state and revision counter.
    pub(crate) fn combine_video_output(&self, base: VideoOutput) -> VideoOutput {
        let (scope_rev, scope_suspended) = self.snapshot();
        VideoOutput {
            revision: base.revision.wrapping_add(scope_rev),
            available: base.available && !scope_suspended,
        }
    }
}

/// Whether a subtitle buffer is tagged absolute-luminance BT2020 PQ instead of
/// sRGB. Only captions drawn over HDR video need PQ. A cleared buffer shows
/// nothing, and a PQ tag on it makes SurfaceFlinger count the empty overlay
/// layer as HDR content.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn overlay_is_pq(hdr_video: bool, draws_captions: bool) -> bool {
    hdr_video && draws_captions
}

/// The overlay that a newly bound subtitle surface draws: the captions last
/// asked for, because a new surface starts blank and captions change only when
/// a cue starts or ends. With no captions up, the pending overlay stays.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn overlay_for_new_surface<T: Clone>(
    pending: Option<T>,
    latest: Option<&T>,
) -> Option<T> {
    latest.cloned().or(pending)
}

/// A subtitle overlay that waits in the sink's queue for the owner thread.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) trait QueuedOverlay: Clone {
    /// Whether it draws captions, not only clears the surface.
    fn draws_captions(&self) -> bool;
    /// An overlay that clears the surface.
    fn clear() -> Self;
}

/// The overlay that waits for the subtitle owner thread, and the number of
/// `show()` requests so far. The owner keeps that number with each overlay it
/// takes. A later request makes the overlay stale, also while the sink is
/// suspended and the request itself never reaches the surface.
///
/// Also tracks `clear_owed`: whether a request made while suspended left old
/// pixels on the surface that have not yet been cleared. `clear_owed` stays
/// true until the owner posts a buffer to a bound surface for the current
/// request or a newer active `show()` request supersedes it.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct OverlayQueue<T> {
    pending: Option<T>,
    requests: u64,
    clear_owed: bool,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl<T> OverlayQueue<T> {
    pub(crate) const fn new() -> Self {
        Self {
            pending: None,
            requests: 0,
            clear_owed: false,
        }
    }

    /// Queues `overlay` in place of the overlay that waits.
    pub(crate) fn set(&mut self, overlay: Option<T>) {
        self.pending = overlay;
    }

    pub(crate) fn take(&mut self) -> Option<T> {
        self.pending.take()
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The number of `show()` requests so far.
    pub(crate) fn requests(&self) -> u64 {
        self.requests
    }

    /// Whether an overlay taken after `requests` requests is still the latest asked for.
    pub(crate) fn is_current(&self, requests: u64) -> bool {
        self.requests == requests
    }

    /// Queues an overlay that the owner took after `requests` requests and
    /// could not draw, unless a newer overlay waits or a later request ended it.
    pub(crate) fn requeue(&mut self, overlay: T, requests: u64) {
        if self.pending.is_none() && self.is_current(requests) {
            self.pending = Some(overlay);
        }
    }

    /// Records that the owner posted an overlay for `requests` to a bound
    /// surface. Satisfies an owed clear only if no newer request arrived
    /// while the owner was drawing.
    pub(crate) fn mark_delivered(&mut self, requests: u64) {
        if self.is_current(requests) {
            self.clear_owed = false;
        }
    }
}

/// The captions that a subtitle sink redraws on a newly bound surface.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct CaptionMemory<T> {
    latest: Option<T>,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl<T: QueuedOverlay> CaptionMemory<T> {
    pub(crate) const fn new() -> Self {
        Self { latest: None }
    }

    /// Publishes a `show()` request for `overlay` in `queue` and returns
    /// whether the sink draws it. The request number and the overlay change
    /// together, under the caller's one lock on `queue`, so the owner never
    /// takes an old caption with the new number. `None` is a request that the
    /// sink cannot draw: it still ends the captions up, so it queues a clear.
    ///
    /// Every request forgets the captions up. A request made while suspended
    /// never reaches the surface, so a caption that still waits in `queue`
    /// becomes a clear, and a clear remains owed until posted to a bound
    /// surface or superseded by a newer active request.
    pub(crate) fn request(
        &mut self,
        suspended: bool,
        queue: &mut OverlayQueue<T>,
        overlay: Option<T>,
    ) -> bool {
        queue.requests = queue.requests.wrapping_add(1);
        self.latest = None;
        if suspended {
            if queue.pending.as_ref().is_some_and(T::draws_captions) {
                queue.pending = Some(T::clear());
            }
            queue.clear_owed = true;
            return false;
        }
        let overlay = overlay.unwrap_or_else(T::clear);
        if overlay.draws_captions() {
            self.latest = Some(overlay.clone());
        }
        // A newer active request supersedes any suspended clear: captions
        // redraw on the next bound surface via `self.latest`, while an active
        // clear keeps `clear_owed` true until delivered to a bound surface.
        queue.clear_owed = !overlay.draws_captions();
        queue.pending = Some(overlay);
        true
    }

    /// Queues the overlay that a newly bound or resumed surface draws.
    ///
    /// When `clear_owed` is set and the sink is active, queues a clear if no
    /// caption or pending overlay already exists, without consuming
    /// `clear_owed`. The clear stays owed until the owner actually posts it
    /// to a bound surface (`OverlayQueue::mark_delivered`) or a newer active
    /// caption request supersedes it, so resuming while no surface is bound
    /// does not drop the owed clear before the same live surface rebinds.
    pub(crate) fn on_surface_changed(&self, suspended: bool, queue: &mut OverlayQueue<T>) {
        let pending = queue.take();
        let overlay = overlay_for_new_surface(pending, self.latest.as_ref());
        let next = if !suspended && queue.clear_owed {
            overlay.or_else(|| Some(T::clear()))
        } else {
            overlay
        };
        queue.set(next);
    }
}

/// Outcome of preparing an exclusive surface lease before drawing a subtitle
/// overlay in the owner loop.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OverlayLeaseStep {
    /// Proceed with the active lease held in `active_lease`.
    Ready,
    /// Suspended or no surface bound: any prior lease was released and the
    /// queued overlay must be dropped instead of re-queued.
    DropOverlay,
    /// Surface lease is currently held by another owner: caller should register
    /// a capacity wake and re-queue the overlay.
    RetryBusy,
}

/// Runs the early suspension check and exclusive surface-lease acquisition step
/// before native subtitle rendering.
///
/// Checking `suspended` before `try_acquire` guarantees a suspended old owner
/// never contends with or spins on a replacement player's lease.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn prepare_overlay_lease<Id: Copy + Eq, L, E>(
    suspended: bool,
    current_surface_id: Option<Id>,
    active_lease: &mut Option<L>,
    leased_id: &mut Option<Id>,
    release_lease: impl FnOnce(L),
    try_acquire: impl FnOnce() -> Result<L, E>,
) -> OverlayLeaseStep {
    if suspended {
        if let Some(lease) = active_lease.take() {
            release_lease(lease);
        }
        *leased_id = None;
        return OverlayLeaseStep::DropOverlay;
    }
    let Some(surface_id) = current_surface_id else {
        if let Some(lease) = active_lease.take() {
            release_lease(lease);
        }
        *leased_id = None;
        return OverlayLeaseStep::DropOverlay;
    };
    if *leased_id != Some(surface_id) {
        if let Some(lease) = active_lease.take() {
            release_lease(lease);
        }
        *leased_id = None;
        match try_acquire() {
            Ok(lease) => {
                *leased_id = Some(surface_id);
                *active_lease = Some(lease);
            }
            Err(_) => return OverlayLeaseStep::RetryBusy,
        }
    }
    OverlayLeaseStep::Ready
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_buffer_is_pq_only_while_it_draws_captions_over_hdr_video() {
        assert!(
            overlay_is_pq(true, true),
            "captions over HDR video keep their PQ brightness"
        );
        assert!(
            !overlay_is_pq(true, false),
            "a cleared buffer over HDR video is plain sRGB"
        );
        assert!(!overlay_is_pq(false, true));
        assert!(!overlay_is_pq(false, false));
    }

    #[test]
    fn new_subtitle_surface_redraws_the_captions_last_asked_for() {
        // The old surface was lost, which queued a clear, while a caption is still up.
        assert_eq!(
            overlay_for_new_surface(Some("clear"), Some(&"caption")),
            Some("caption")
        );
        assert_eq!(
            overlay_for_new_surface(None, Some(&"caption")),
            Some("caption")
        );
        // Nothing up: a new surface needs nothing new, and a queued overlay stays queued.
        assert_eq!(overlay_for_new_surface(Some("clear"), None), Some("clear"));
        assert_eq!(overlay_for_new_surface::<&str>(None, None), None);
    }

    impl QueuedOverlay for &'static str {
        fn draws_captions(&self) -> bool {
            *self != "clear"
        }
        fn clear() -> Self {
            "clear"
        }
    }

    #[test]
    fn new_surface_after_suspension_never_redraws_a_caption_that_ended() {
        // Shown while active: a new surface redraws it over a queued clear.
        let mut captions = CaptionMemory::new();
        let mut queue = OverlayQueue::new();
        assert!(captions.request(false, &mut queue, Some("caption")));
        queue.set(Some("clear"));
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(queue.take(), Some("caption"));

        // A seek while suspended clears the caption; the clear never reaches the surface.
        assert!(!captions.request(true, &mut queue, Some("clear")));
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(queue.take(), Some("clear"));
        queue.mark_delivered(queue.requests());

        // Any request while suspended, such as a new caption, forgets the caption up.
        assert!(captions.request(false, &mut queue, Some("old")));
        assert!(!captions.request(true, &mut queue, Some("new")));
        captions.on_surface_changed(false, &mut queue);
        let req = queue.requests();
        assert_eq!(queue.take(), Some("clear"));
        // Once delivered to a bound surface, the clear is no longer owed.
        queue.mark_delivered(req);
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(queue.take(), None);
    }

    #[test]
    fn resume_on_the_same_surface_clears_pixels_left_by_a_suspended_seek() {
        let mut captions = CaptionMemory::new();
        let mut queue = OverlayQueue::new();
        // The owner drew a caption, then the player was suspended.
        assert!(captions.request(false, &mut queue, Some("caption")));
        let drawn_at = queue.requests();
        assert_eq!(queue.take(), Some("caption"));
        queue.mark_delivered(drawn_at);

        // A seek while suspended ends the caption. The owner drops overlays
        // while suspended, so nothing may reach the surface yet.
        assert!(!captions.request(true, &mut queue, Some("clear")));
        // A surface change while still suspended keeps the clear owed.
        captions.on_surface_changed(true, &mut queue);
        assert_eq!(queue.take(), None);
        // Resume rebinds the same surface: its old pixels must go.
        captions.on_surface_changed(false, &mut queue);
        let req = queue.requests();
        assert_eq!(
            queue.take(),
            Some("clear"),
            "resume must clear the caption that the suspended seek ended"
        );
        // Once delivered, the clear is owed once.
        queue.mark_delivered(req);
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(queue.take(), None);
    }

    #[test]
    fn resume_without_bound_surface_keeps_clear_owed_until_surface_rebinds_and_delivers() {
        let mut captions = CaptionMemory::new();
        let mut queue = OverlayQueue::new();
        let mut active_lease: Option<&'static str> = None;
        let mut leased_id: Option<u64> = None;

        // 1. Caption drawn on live surface 7.
        assert!(captions.request(false, &mut queue, Some("caption")));
        let drawn_at = queue.requests();
        assert_eq!(queue.take(), Some("caption"));
        assert_eq!(
            prepare_overlay_lease(
                false,
                Some(7u64),
                &mut active_lease,
                &mut leased_id,
                |_| {},
                || Ok::<_, ()>("lease-7"),
            ),
            OverlayLeaseStep::Ready
        );
        queue.mark_delivered(drawn_at);

        // 2. Player suspends and loses its subtitle surface; a suspended seek ends the caption.
        assert!(!captions.request(true, &mut queue, Some("clear")));

        // 3. Resume runs while NO surface is currently bound (`android/backend.rs:resume`).
        captions.on_surface_changed(false, &mut queue);
        let resumed_clear = queue.take();
        assert_eq!(resumed_clear, Some("clear"));
        // Owner loop drops the clear because no surface is bound yet.
        assert_eq!(
            prepare_overlay_lease(
                false,
                None,
                &mut active_lease,
                &mut leased_id,
                |_| {},
                || Ok::<_, ()>("unreachable"),
            ),
            OverlayLeaseStep::DropOverlay
        );

        // 4. The same live surface 7 later rebinds: clear must STILL be queued so old pixels go.
        captions.on_surface_changed(false, &mut queue);
        let rebind_req = queue.requests();
        assert_eq!(
            queue.take(),
            Some("clear"),
            "rebinding the surface after an undelivered resume clear must still clear old pixels"
        );
        assert_eq!(
            prepare_overlay_lease(
                false,
                Some(7u64),
                &mut active_lease,
                &mut leased_id,
                |_| {},
                || Ok::<_, ()>("lease-7-again"),
            ),
            OverlayLeaseStep::Ready
        );
        queue.mark_delivered(rebind_req);

        // 5. After successful delivery, another surface change queues nothing.
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(queue.take(), None);
    }

    #[test]
    fn newer_active_caption_supersedes_owed_clear_and_stale_delivery_does_not_clear_it() {
        let mut captions = CaptionMemory::new();
        let mut queue = OverlayQueue::new();

        // Caption drawn, then a suspended request leaves a clear owed.
        assert!(captions.request(false, &mut queue, Some("old")));
        let old_req = queue.requests();
        assert_eq!(queue.take(), Some("old"));
        assert!(!captions.request(true, &mut queue, Some("clear")));

        // A stale delivery from the pre-suspend request must NOT consume the owed clear.
        queue.mark_delivered(old_req);
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(
            queue.take(),
            Some("clear"),
            "a stale delivery must not satisfy a newer owed clear"
        );

        // A newer active caption supersedes the owed clear.
        assert!(captions.request(false, &mut queue, Some("new")));
        assert_eq!(queue.take(), Some("new"));
        // Even before delivery, rebinding a surface draws the new caption (not a clear).
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(queue.take(), Some("new"));
    }

    #[test]
    fn suspended_request_turns_a_queued_caption_into_a_clear() {
        // A caption was queued while active, and the owner has not drawn it yet.
        let mut captions = CaptionMemory::new();
        let mut queue = OverlayQueue::new();
        assert!(captions.request(false, &mut queue, Some("caption")));

        // A clear asked for while suspended never reaches the surface itself.
        assert!(!captions.request(true, &mut queue, Some("clear")));
        assert_eq!(queue.take(), Some("clear"), "the queued caption has ended");

        // A queued clear stays queued: it removes pixels drawn before.
        queue.set(Some("clear"));
        assert!(!captions.request(true, &mut queue, None));
        assert_eq!(queue.take(), Some("clear"));
    }

    #[test]
    fn a_request_publishes_its_number_and_overlay_together() {
        let mut captions = CaptionMemory::new();
        let mut queue = OverlayQueue::new();
        assert!(captions.request(false, &mut queue, Some("caption")));
        let caption_at = queue.requests();

        // An active clear: whatever the owner takes next carries the new number.
        assert!(captions.request(false, &mut queue, Some("clear")));
        assert_eq!(
            queue.take(),
            Some("clear"),
            "the new number must never go out with the old caption"
        );
        assert!(!queue.is_current(caption_at));
        assert!(queue.is_current(queue.requests()));
    }

    #[test]
    fn a_request_the_sink_cannot_draw_ends_a_waiting_caption() {
        let mut captions = CaptionMemory::new();
        let mut queue = OverlayQueue::new();
        assert!(captions.request(false, &mut queue, Some("caption")));
        // Oversized captions: the sink cannot draw them, but the old caption has ended.
        assert!(captions.request(false, &mut queue, None));
        let req = queue.requests();
        assert_eq!(
            queue.take(),
            Some("clear"),
            "the owner must not take the old caption with the new number"
        );
        // Until delivered to a bound surface, a surface rebind still clears old pixels.
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(queue.take(), Some("clear"));
        queue.mark_delivered(req);
        captions.on_surface_changed(false, &mut queue);
        assert_eq!(queue.take(), None);
    }

    #[test]
    fn suspended_request_ends_a_caption_the_owner_already_took() {
        let mut captions = CaptionMemory::new();
        let mut queue = OverlayQueue::new();
        assert!(captions.request(false, &mut queue, Some("caption")));

        // The owner takes the caption, then finds the surface lease busy.
        let taken = queue.take().unwrap();
        let taken_at = queue.requests();
        // Before it requeues, a clear arrives while the sink is suspended.
        assert!(!captions.request(true, &mut queue, Some("clear")));
        queue.requeue(taken, taken_at);
        assert!(
            !queue.is_pending(),
            "the owner must not requeue an ended caption"
        );
        // An HDR mode change after resume must not redraw the caption that the
        // owner last drew.
        assert!(!queue.is_current(taken_at));

        // Control: with no later request, a busy lease requeues the caption.
        assert!(captions.request(false, &mut queue, Some("next")));
        let taken = queue.take().unwrap();
        let taken_at = queue.requests();
        queue.requeue(taken, taken_at);
        assert_eq!(queue.take(), Some("next"));
        assert!(queue.is_current(taken_at));
    }

    #[test]
    fn scope_suspension_is_isolated_across_pause_home_back_new_stream() {
        let live_surface = VideoOutput {
            revision: 1,
            available: true,
        };

        // Player 1 opens, suspends (Home/sleep), and is dropped on Back without resume.
        let scope1 = SuspendScope::new();
        let before = scope1.combine_video_output(live_surface);
        assert!(before.available);

        scope1.set_suspended(true);
        assert!(scope1.is_suspended());
        let suspended = scope1.combine_video_output(live_surface);
        assert!(!suspended.available, "suspended player 1 must see output unavailable");
        assert_ne!(
            suspended.revision, before.revision,
            "suspend must bump output revision atomically"
        );
        let _ = scope1;

        // Player 2 opens on the same live surface and starts unsuspended.
        let scope2 = SuspendScope::new();
        assert!(!scope2.is_suspended());
        let next = scope2.combine_video_output(live_surface);
        assert!(
            next.available,
            "new player scope must not inherit suspension from a dropped player"
        );
    }

    #[test]
    fn overlapping_scopes_never_interfere() {
        let live_surface = VideoOutput {
            revision: 3,
            available: true,
        };
        let scope1 = SuspendScope::new();
        let scope2 = SuspendScope::new();

        scope1.set_suspended(true);
        assert!(!scope1.combine_video_output(live_surface).available);
        assert!(
            scope2.combine_video_output(live_surface).available,
            "suspending scope1 must not suspend scope2"
        );

        scope2.set_suspended(false);
        assert!(
            !scope1.combine_video_output(live_surface).available,
            "resuming scope2 must not unsuspend scope1"
        );
    }

    #[test]
    fn surface_replacement_while_suspended_stays_unavailable_until_resumed() {
        let scope = SuspendScope::new();
        let surface1 = VideoOutput {
            revision: 1,
            available: true,
        };
        let surface2 = VideoOutput {
            revision: 2,
            available: true,
        };
        let no_surface = VideoOutput {
            revision: 3,
            available: false,
        };

        scope.set_suspended(true);
        assert!(!scope.combine_video_output(surface1).available);
        let after_swap = scope.combine_video_output(surface2);
        assert!(
            !after_swap.available,
            "surface replacement must not make a suspended scope available"
        );

        scope.set_suspended(false);
        let after_resume = scope.combine_video_output(surface2);
        assert!(after_resume.available, "resuming scope with live surface makes output available");
        assert_ne!(after_resume.revision, after_swap.revision);

        assert!(
            !scope.combine_video_output(no_surface).available,
            "unsuspended scope still respects missing surface"
        );
    }

    #[test]
    fn suspended_subtitle_owner_drops_overlay_without_contending_for_held_lease() {
        let scope = SuspendScope::new();
        scope.set_suspended(true);

        let mut active_lease: Option<&'static str> = None;
        let mut leased_id: Option<u64> = None;
        let mut acquire_attempts = 0u64;
        let mut released = 0u64;

        // Replacement player holds the exclusive lease on surface 42 (`try_acquire` fails).
        let step = prepare_overlay_lease(
            scope.is_suspended(),
            Some(42u64),
            &mut active_lease,
            &mut leased_id,
            |_| released += 1,
            || -> Result<&'static str, &'static str> {
                acquire_attempts += 1;
                Err("already leased")
            },
        );

        assert_eq!(
            step,
            OverlayLeaseStep::DropOverlay,
            "suspended subtitle owner must drop queued overlay instead of retrying a held lease"
        );
        assert_eq!(
            acquire_attempts, 0,
            "suspended subtitle owner must not attempt lease acquisition while suspended"
        );
        assert_eq!(released, 0);
        assert!(active_lease.is_none());
        assert!(leased_id.is_none());

        // Control: once resumed, an active owner facing a held lease does attempt acquisition
        // and enters RetryBusy.
        scope.set_suspended(false);
        let resumed_step = prepare_overlay_lease(
            scope.is_suspended(),
            Some(42u64),
            &mut active_lease,
            &mut leased_id,
            |_| released += 1,
            || -> Result<&'static str, &'static str> {
                acquire_attempts += 1;
                Err("already leased")
            },
        );
        assert_eq!(resumed_step, OverlayLeaseStep::RetryBusy);
        assert_eq!(acquire_attempts, 1);
    }
}
