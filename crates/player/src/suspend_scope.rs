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
        let _ = self
            .packed
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |raw| {
                let next_rev = (raw >> 1).wrapping_add(1);
                Some((next_rev << 1) | bit)
            });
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

#[cfg(test)]
mod tests {
    use super::*;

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
        drop(scope1);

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
}
