//! A backwards scrub can show a picture the previous seek decoded and
//! discarded. Only move preroll frames; normal playback and unpaced decoding
//! neither allocate a cache nor copy pixels. One cache per video session.

use super::{entry, packet_fence, PacketFence, RetainedFrame, RetainedFramePayload, Seek, SeekOrigin, SoftwareFrame};
use oxideav_core::{Packet, StreamInfo};
use std::collections::VecDeque;
use std::time::Duration;

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_PICTURES: usize = 64;

struct Picture {
    frame: SoftwareFrame,
    pts: f64,
    /// A target between this and `pts` also lands here. Never bridge
    /// a picture the seek planner left undecoded.
    after: Option<f64>,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct Cache {
    landing: Option<PacketFence>,
    pictures: VecDeque<Picture>,
    bytes: usize,
    target: f64,
    previous: Option<f64>,
    skipped: Option<f64>,
    /// Suppress just the first matching output when the fresh decoder
    /// reconstructs its references on play. A new seek cancels this mark.
    pub(super) preview: Option<f64>,
}

impl Cache {
    /// Called on the first restart packet, after demux established the
    /// actual show floor. Never reuse partial recovery or dependent frames.
    pub(super) fn begin(&mut self, stream: &StreamInfo, packet: &Packet, seek: Seek) -> Option<RetainedFrame> {
        if seek.origin != SeekOrigin::User || seek.show_from != seek.target
            || packet.pts.is_none() || entry::entry(&stream.params, &packet.data) != entry::Entry::Refresh
        {
            *self = Self::default();
            return None;
        }
        let landing = packet_fence(packet);
        if self.landing != Some(landing) {
            *self = Self { landing: Some(landing), ..Self::default() };
        }
        self.previous = None;
        self.skipped = None;
        let target = seek.show_from;
        let backwards = target < self.target;
        self.target = target;
        if !backwards {
            return None;
        }
        // Discard the suffix even on a miss. Otherwise an earlier landing
        // cannot refill the window with the pictures before its new target.
        let mut candidate = None;
        while self.pictures.back().is_some_and(|p| p.pts >= target) {
            let picture = self.pictures.pop_back()?;
            self.bytes -= picture.bytes;
            candidate = Some(picture);
        }
        let picture = candidate.filter(|p| p.pts == target || p.after.is_some_and(|after| after < target))?;
        self.preview = Some(picture.pts);
        Some(RetainedFrame {
            payload: RetainedFramePayload::Frame(picture.frame),
            pts: Duration::from_secs_f64(picture.pts),
        })
    }

    pub(super) fn collecting(&self) -> bool {
        self.landing.is_some()
    }

    pub(super) fn skipped(&mut self, pts: f64) {
        self.skipped = Some(self.skipped.map_or(pts, |last| last.max(pts)));
    }

    pub(super) fn forget_format(&mut self) {
        self.pictures.clear();
        self.bytes = 0;
        self.previous = None;
    }

    pub(super) fn remember(&mut self, frame: SoftwareFrame, pts: f64) {
        if self.landing.is_none() {
            return;
        }
        if frame.pts().is_none_or(|ticks| ticks < 0) {
            self.previous = None;
            return;
        }
        let after = self.previous.replace(pts).map(|p| self.skipped.map_or(p, |s| s.max(p)));
        // Re-decoding the same GOP on resume must not fill it with duplicates.
        if self.pictures.back().is_some_and(|p| p.pts >= pts) {
            return;
        }
        let bytes = match &frame {
            SoftwareFrame::Picture(picture) => picture.retained_bytes(),
            SoftwareFrame::Owned(frame) => {
                frame.planes.capacity() * std::mem::size_of::<oxideav_core::VideoPlane>()
                    + frame.planes.iter().map(|plane| plane.data.capacity()).sum::<usize>()
            }
        };
        if bytes > MAX_BYTES {
            return;
        }
        while self.bytes + bytes > MAX_BYTES || self.pictures.len() == MAX_PICTURES {
            self.bytes -= self.pictures.pop_front().unwrap().bytes;
        }
        self.bytes += bytes;
        self.pictures.push_back(Picture { frame, pts, after, bytes });
    }

    pub(super) fn already_shown(&mut self, pts: f64) -> bool {
        if self.landing.is_none() {
            return false;
        }
        let shown = self.preview.take() == Some(pts);
        // Don't pin the seek window through ordinary playback.
        if pts > self.target + 1.0 {
            *self = Self::default();
        }
        shown
    }
}
