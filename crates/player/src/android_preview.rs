//! Pure Android policy: the preview of a seek that is still decoding.
//!
//! An exact software seek decodes from a keyframe to its target. On a slow
//! processor that takes seconds. The engine hands the sink a picture from
//! before the target (`VideoSink::push_preview`), and the sink shows it at
//! once.
//!
//! A preview is not playback. It waits in its own slot, so it takes no input
//! credit and never waits for one. It reports nothing: no readiness, no HDR
//! mode and no error. The owner thread asks again just before it locks a
//! buffer, so a preview from before a new seek, producer or surface never
//! shows. Once the seek's own picture is admitted, the sink refuses the
//! previews of that seek. A producer that ended and a sink that closes show
//! none and keep no frame.
//!
//! The sink's playing flag is not a fence. The engine holds the clock for the
//! whole seek, so the flag is false whenever a preview arrives. The engine
//! spaces previews in active time, which stands still while the user pauses.
//!
//! Kept outside `#[cfg(target_os = "android")]` so host `cargo test` exercises it.

use crate::android_hdr::SwSurfaceState;
use crate::backend::{ProducerId, SinkError, VideoError, VideoOutput, VideoRequest, VideoTarget};
use oxideav_core::VideoFrame;
use std::time::Duration;

/// What the sink knows at the moment it judges a preview.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct SinkNow<'a> {
    /// The request the engine last set.
    pub request: Option<&'a VideoRequest>,
    /// The engine cancelled the seek or the producer of the preview.
    pub cancelled: bool,
    /// Advances on every seek reset and output change.
    pub frame_epoch: u64,
    /// The surface output as the backend reports it now.
    pub output: VideoOutput,
    /// The player is suspended.
    pub suspended: bool,
    /// The producer of `request` sent its last input (`poll_finish`).
    pub sealed: bool,
    /// The sink is closing.
    pub retiring: bool,
}

/// What the sink's input side says about the producer of a new preview.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct Intake<'a> {
    /// The owner set the surface up for this producer's software frames.
    pub configured: bool,
    /// An error the owner reported for this producer.
    pub error: Option<&'a VideoError>,
}

/// One preview on its way to the surface.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) struct QueuedPreview {
    /// The request the preview was offered under.
    pub request: VideoRequest,
    /// The frame epoch the preview was offered under.
    pub frame_epoch: u64,
    pub frame: VideoFrame,
    pub pts: Duration,
}

/// The slot a preview waits in for the owner thread, and the fences that
/// keep a stale preview off the surface.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Default)]
pub(crate) struct PreviewLane {
    queued: Option<QueuedPreview>,
    /// The frame epoch that already admitted a played picture.
    played: Option<u64>,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl PreviewLane {
    /// Queues `frame` as the preview of `producer`. Success takes the frame
    /// and drops an older preview the owner has not taken yet. Every error
    /// leaves the frame with the caller. `Unsupported` means the sink is not
    /// showing software frames, so it shows no preview at all.
    pub(crate) fn offer(
        &mut self,
        now: &SinkNow<'_>,
        intake: &Intake<'_>,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<(), VideoError> {
        let request = match now.request {
            Some(request) if request.producer == producer && !now.cancelled && !now.retiring => request,
            _ => return Err(VideoError::Superseded),
        };
        if !matches!(request.target, VideoTarget::Frames { .. }) {
            return Err(VideoError::Unsupported);
        }
        if let Some(error) = intake.error {
            return Err(error.clone());
        }
        // The producer ended, or the owner is not set up yet.
        if now.sealed || !intake.configured {
            return Err(SinkError::WouldBlock.into());
        }
        // The request was made for an output that is no longer the current one.
        if now.suspended || now.output.revision != request.output_revision {
            return Err(VideoError::Superseded);
        }
        if !now.output.available {
            return Err(SinkError::Unavailable.into());
        }
        // The seek's own picture is already on its way to the surface.
        if self.played == Some(now.frame_epoch) {
            return Err(VideoError::Superseded);
        }
        let Some(frame) = frame.take() else {
            return Err(SinkError::WouldBlock.into());
        };
        self.queued = Some(QueuedPreview {
            request: request.clone(),
            frame_epoch: now.frame_epoch,
            frame,
            pts,
        });
        Ok(())
    }

    /// Hands the queued preview to the owner thread.
    pub(crate) fn take(&mut self) -> Option<QueuedPreview> {
        self.queued.take()
    }

    /// Whether the owner may still post `preview`. False once a newer seek,
    /// producer or surface took over, or a played picture was admitted.
    /// False once the producer ended or the sink closes.
    pub(crate) fn shows(&self, preview: &QueuedPreview, now: &SinkNow<'_>) -> bool {
        !now.sealed
            && !now.retiring
            && !now.cancelled
            && now.frame_epoch == preview.frame_epoch
            && self.played != Some(preview.frame_epoch)
            && now.request.is_some_and(|request| request.producer == preview.request.producer)
            && !now.suspended
            && now.output.available
            && now.output.revision == preview.request.output_revision
    }

    /// A played picture was admitted under `frame_epoch`. It replaces the
    /// previews of its seek: the queued one is dropped, and none shows or is
    /// taken until the next reset.
    pub(crate) fn played(&mut self, frame_epoch: u64) {
        self.played = Some(frame_epoch);
        self.queued = None;
    }

    /// Drops the queued preview and its frame. The request changed, the
    /// player paused, the producer ended or the sink closes.
    pub(crate) fn clear(&mut self) {
        self.queued = None;
    }
}

/// How a software picture left the owner thread.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SwPost {
    /// The surface took the picture. `hdr_output` says whether it shows HDR.
    Shown { hdr_output: bool },
    /// The picture was withheld, or the surface did not take it this time.
    Dropped,
    /// The surface can show no picture. Playback stops with this message.
    Failed(String),
}

/// What a software picture leaves behind in the sink.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SwReport {
    /// The HDR mode the subtitle surface follows from now on.
    pub hdr: Option<bool>,
    /// Tell the engine that the picture reached the output (`PictureReady`).
    pub ready: bool,
    /// A fatal error for the producer.
    pub error: Option<String>,
    /// Give the input credit back.
    pub release_credit: bool,
    /// The buffer formats the surface rejected, as this picture found them.
    pub surfaces: Option<SwSurfaceState>,
}

/// The two kinds of software picture the owner posts.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwPicture {
    /// A picture of the film, pushed with input credit.
    Played,
    /// The preview of a seek.
    Preview,
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
impl SwPicture {
    /// What this picture leaves behind after `post`. `surfaces` is what it
    /// learned about the surface on its way. A played picture reports all of
    /// it. A preview reports nothing, so only the preview itself is ever lost.
    pub(crate) fn report(self, post: SwPost, surfaces: SwSurfaceState) -> SwReport {
        if self == SwPicture::Preview {
            return SwReport::default();
        }
        let mut report = SwReport {
            release_credit: true,
            surfaces: Some(surfaces),
            ..SwReport::default()
        };
        match post {
            SwPost::Shown { hdr_output } => {
                report.hdr = Some(hdr_output);
                report.ready = true;
            }
            SwPost::Dropped => {}
            SwPost::Failed(error) => report.error = Some(error),
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::android_hdr::SwSurface;
    use crate::backend::{PictureReady, VideoControl};
    use oxideav_core::{CodecId, CodecParameters};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    /// What the engine sees of the sink through a request.
    #[derive(Default)]
    struct Engine {
        cancelled: AtomicBool,
        ready: AtomicU64,
        dropped: AtomicU64,
    }

    impl VideoControl for Engine {
        fn cancelled(&self, _producer: ProducerId, _seek_generation: u64) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }

        fn active_now(&self) -> Instant {
            Instant::now()
        }

        fn wake(&self) {}

        fn frame_dropped(&self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The sink state the mailbox keeps around the lane.
    struct Sink {
        engine: Arc<Engine>,
        request: Option<VideoRequest>,
        frame_epoch: u64,
        output: VideoOutput,
        suspended: bool,
        configured: bool,
        sealed: bool,
        retiring: bool,
        error: Option<VideoError>,
        lane: PreviewLane,
    }

    /// The format of a source whose pictures are `size` pixels wide and high.
    fn params_of(size: u32) -> Arc<CodecParameters> {
        let mut params = CodecParameters::video(CodecId::new("h264"));
        params.width = Some(size);
        params.height = Some(size);
        Arc::new(params)
    }

    fn params() -> Arc<CodecParameters> {
        params_of(16)
    }

    fn picture_ready(engine: &Arc<Engine>) -> PictureReady {
        let engine = engine.clone();
        PictureReady::new(move |_| {
            engine.ready.fetch_add(1, Ordering::SeqCst);
        })
    }

    impl Sink {
        /// A sink set up to show the software frames of `producer` on a
        /// surface.
        fn frames(producer: u64) -> Sink {
            let mut sink = Sink {
                engine: Arc::new(Engine::default()),
                request: None,
                frame_epoch: 0,
                output: VideoOutput { revision: 4, available: true },
                suspended: false,
                configured: true,
                sealed: false,
                retiring: false,
                error: None,
                lane: PreviewLane::default(),
            };
            sink.seek(producer);
            sink
        }

        fn request(&self, producer: u64, target: VideoTarget) -> VideoRequest {
            VideoRequest {
                producer: ProducerId(producer),
                seek_generation: self.frame_epoch,
                output_revision: self.output.revision,
                target,
                deadline: Instant::now() + Duration::from_secs(5),
                control: self.engine.clone(),
            }
        }

        fn frames_target_of(&self, size: u32) -> VideoTarget {
            VideoTarget::Frames { params: params_of(size), ready: picture_ready(&self.engine), reset: true }
        }

        fn frames_target(&self) -> VideoTarget {
            self.frames_target_of(16)
        }

        /// A user seek: a new producer and a reset, as `set_request` sees it.
        fn seek(&mut self, producer: u64) {
            self.open(producer, 16);
        }

        /// A new source on the same sink: a new producer, a reset and
        /// pictures of another size, as `set_request` sees it.
        fn open(&mut self, producer: u64, size: u32) {
            self.frame_epoch += 1;
            self.engine.cancelled.store(false, Ordering::SeqCst);
            self.sealed = false;
            self.request = Some(self.request(producer, self.frames_target_of(size)));
            self.lane.clear();
        }

        /// A software format change: a new producer, the same seek and epoch.
        fn format_change(&mut self, producer: u64) {
            self.sealed = false;
            self.request = Some(self.request(producer, self.frames_target()));
            self.lane.clear();
        }

        /// The producer sent its last input, as `poll_finish` sees it.
        fn finish(&mut self) {
            self.sealed = true;
            self.lane.clear();
        }

        /// The sink closes, as `request_retire` sees it.
        fn retire(&mut self) {
            self.retiring = true;
            self.lane.clear();
        }

        fn now(&self) -> SinkNow<'_> {
            SinkNow {
                request: self.request.as_ref(),
                cancelled: self.engine.cancelled.load(Ordering::SeqCst),
                frame_epoch: self.frame_epoch,
                output: self.output,
                suspended: self.suspended,
                sealed: self.sealed,
                retiring: self.retiring,
            }
        }

        /// The engine offers a preview. Returns the sink's answer and whether
        /// the frame stayed with the engine.
        fn offer(&mut self, producer: u64, pts_ms: u64) -> (Result<(), VideoError>, bool) {
            let mut frame = Some(VideoFrame { pts: None, planes: vec![] });
            let now = SinkNow {
                request: self.request.as_ref(),
                cancelled: self.engine.cancelled.load(Ordering::SeqCst),
                frame_epoch: self.frame_epoch,
                output: self.output,
                suspended: self.suspended,
                sealed: self.sealed,
                retiring: self.retiring,
            };
            let intake = Intake { configured: self.configured, error: self.error.as_ref() };
            let answer = self.lane.offer(
                &now,
                &intake,
                ProducerId(producer),
                &mut frame,
                Duration::from_millis(pts_ms),
            );
            (answer, frame.is_some())
        }

        /// The last check of the owner thread before it locks a buffer.
        fn shows(&self, preview: &QueuedPreview) -> bool {
            self.lane.shows(preview, &self.now())
        }

        /// The engine pushed a played picture and the sink admitted it.
        fn play_picture(&mut self) {
            self.lane.played(self.frame_epoch);
        }
    }

    fn pts_ms(preview: &QueuedPreview) -> u128 {
        preview.pts.as_millis()
    }

    #[test]
    fn a_preview_is_queued_at_once_and_the_owner_takes_it() {
        let mut sink = Sink::frames(7);
        let (answer, left) = sink.offer(7, 1_000);
        assert!(answer.is_ok(), "{answer:?}");
        assert!(!left, "the sink took the frame");

        let preview = sink.lane.take().expect("the owner takes the preview");
        assert_eq!(pts_ms(&preview), 1_000);
        assert_eq!(preview.request.producer, ProducerId(7));
        assert!(sink.shows(&preview));
        assert!(sink.lane.take().is_none(), "a preview shows once");

        assert_eq!(sink.engine.ready.load(Ordering::SeqCst), 0, "a preview is not the seek's picture");
        assert_eq!(sink.engine.dropped.load(Ordering::SeqCst), 0, "a preview is not a dropped frame");
    }

    #[test]
    fn a_newer_preview_replaces_one_the_owner_has_not_taken() {
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());
        let (answer, left) = sink.offer(7, 1_500);
        assert!(answer.is_ok(), "a second preview never waits for the first: {answer:?}");
        assert!(!left);

        let preview = sink.lane.take().expect("the newer preview");
        assert_eq!(pts_ms(&preview), 1_500);
        assert!(sink.lane.take().is_none(), "the older preview is gone");
    }

    #[test]
    fn only_a_sink_that_shows_software_frames_takes_previews() {
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());

        let compressed = VideoTarget::Compressed {
            params: params(),
            ready: picture_ready(&sink.engine),
            present_from: Duration::ZERO,
        };
        for target in [compressed, VideoTarget::Retired] {
            let mut sink = Sink::frames(7);
            sink.request = Some(sink.request(7, target));
            let (answer, left) = sink.offer(7, 1_000);
            assert!(matches!(answer, Err(VideoError::Unsupported)), "{answer:?}");
            assert!(left, "a refused frame stays with the engine");
            assert!(sink.lane.take().is_none());
        }
    }

    #[test]
    fn a_preview_for_an_older_producer_never_shows() {
        let mut sink = Sink::frames(7);
        let (answer, left) = sink.offer(6, 900);
        assert!(matches!(answer, Err(VideoError::Superseded)), "{answer:?}");
        assert!(left);
        assert!(sink.lane.take().is_none());

        // The owner holds a preview while the producer is replaced.
        assert!(sink.offer(7, 1_000).0.is_ok());
        let held = sink.lane.take().expect("the owner takes the preview");
        assert!(sink.shows(&held));
        sink.format_change(8);
        assert!(!sink.shows(&held), "the old producer's preview is not posted");

        // A preview still queued when the producer is replaced.
        assert!(sink.offer(8, 1_200).0.is_ok());
        sink.format_change(9);
        assert!(sink.lane.take().is_none());

        // The new producer shows its own.
        assert!(sink.offer(9, 1_400).0.is_ok());
        let fresh = sink.lane.take().expect("the new producer's preview");
        assert!(sink.shows(&fresh));
    }

    #[test]
    fn a_second_seek_cancels_the_preview_of_the_first() {
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());
        let held = sink.lane.take().expect("the owner takes the preview");
        assert!(sink.shows(&held));

        // The user seeks again. The engine has not sent the new request yet.
        sink.engine.cancelled.store(true, Ordering::SeqCst);
        assert!(!sink.shows(&held), "a cancelled seek shows no preview");
        let (answer, left) = sink.offer(7, 1_100);
        assert!(matches!(answer, Err(VideoError::Superseded)), "{answer:?}");
        assert!(left);

        // The second seek arrives.
        sink.seek(8);
        assert!(!sink.shows(&held), "the first seek's preview stays off the second seek's screen");
        let (answer, left) = sink.offer(7, 1_200);
        assert!(matches!(answer, Err(VideoError::Superseded)), "{answer:?}");
        assert!(left);

        let (answer, _) = sink.offer(8, 5_000);
        assert!(answer.is_ok(), "the second seek shows its own preview: {answer:?}");
        let fresh = sink.lane.take().expect("the second seek's preview");
        assert_eq!(pts_ms(&fresh), 5_000);
        assert!(sink.shows(&fresh));
    }

    #[test]
    fn a_reset_fences_a_preview_from_before_it() {
        let mut sink = Sink::frames(7);

        // Queued before the reset, taken after it.
        assert!(sink.offer(7, 1_000).0.is_ok());
        sink.seek(8);
        assert!(sink.lane.take().is_none(), "the reset drops the queued preview");

        // Taken before the reset, about to be posted after it. The epoch
        // fences it even if the producer number were the same.
        assert!(sink.offer(8, 2_000).0.is_ok());
        let held = sink.lane.take().expect("the owner takes the preview");
        assert!(sink.shows(&held));
        sink.frame_epoch += 1;
        assert!(!sink.shows(&held));
    }

    #[test]
    fn a_surface_change_fences_a_preview() {
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());
        let held = sink.lane.take().expect("the owner takes the preview");
        assert!(sink.shows(&held));

        // A new surface: the request was made for the old one.
        sink.output.revision += 1;
        assert!(!sink.shows(&held), "a preview for the old surface is not posted to the new one");
        let (answer, left) = sink.offer(7, 1_100);
        assert!(matches!(answer, Err(VideoError::Superseded)), "{answer:?}");
        assert!(left);
        sink.output.revision -= 1;

        // The surface is gone.
        sink.output.available = false;
        assert!(!sink.shows(&held));
        let (answer, left) = sink.offer(7, 1_100);
        assert!(matches!(answer, Err(VideoError::Sink(SinkError::Unavailable))), "{answer:?}");
        assert!(left);
        sink.output.available = true;

        // The player is suspended.
        sink.suspended = true;
        assert!(!sink.shows(&held));
        let (answer, left) = sink.offer(7, 1_100);
        assert!(matches!(answer, Err(VideoError::Superseded)), "{answer:?}");
        assert!(left);
        sink.suspended = false;

        assert!(sink.lane.take().is_none(), "no refused preview was queued");
        assert!(sink.shows(&held));
    }

    #[test]
    fn no_preview_shows_after_the_seeks_own_picture() {
        // The picture arrives while a preview is queued.
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());
        sink.play_picture();
        assert!(sink.lane.take().is_none(), "the picture replaces the queued preview");

        // The picture arrives while the owner holds a preview.
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());
        let held = sink.lane.take().expect("the owner takes the preview");
        assert!(sink.shows(&held));
        sink.play_picture();
        assert!(!sink.shows(&held), "the preview is not posted over the seek's picture");

        // A preview that arrives after the picture.
        let (answer, left) = sink.offer(7, 1_500);
        assert!(matches!(answer, Err(VideoError::Superseded)), "{answer:?}");
        assert!(left);
        assert!(sink.lane.take().is_none());

        // The next seek shows previews again.
        sink.seek(8);
        let (answer, _) = sink.offer(8, 9_000);
        assert!(answer.is_ok(), "{answer:?}");
        let fresh = sink.lane.take().expect("the next seek's preview");
        assert!(sink.shows(&fresh));
    }

    #[test]
    fn a_sink_that_is_not_ready_loses_only_that_preview() {
        let mut sink = Sink::frames(7);

        // The owner has not set the surface up for this producer yet.
        sink.configured = false;
        let (answer, left) = sink.offer(7, 1_000);
        assert!(matches!(answer, Err(VideoError::Sink(SinkError::WouldBlock))), "{answer:?}");
        assert!(left);
        sink.configured = true;

        // The producer already sent its last input.
        sink.sealed = true;
        let (answer, left) = sink.offer(7, 1_000);
        assert!(matches!(answer, Err(VideoError::Sink(SinkError::WouldBlock))), "{answer:?}");
        assert!(left);
        sink.sealed = false;

        // The owner reported an error. The preview repeats it and adds none.
        sink.error = Some(VideoError::Sink(SinkError::Fatal("window.lock".into())));
        let (answer, left) = sink.offer(7, 1_000);
        assert!(
            matches!(&answer, Err(VideoError::Sink(SinkError::Fatal(message))) if message == "window.lock"),
            "{answer:?}"
        );
        assert!(left);
        sink.error = None;

        assert!(sink.lane.take().is_none(), "no refused preview was queued");
        let (answer, left) = sink.offer(7, 1_500);
        assert!(answer.is_ok(), "the next preview shows: {answer:?}");
        assert!(!left);
    }

    #[test]
    fn a_closing_sink_shows_no_preview_and_keeps_no_frame() {
        // The producer sent its last input.
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());
        let held = sink.lane.take().expect("the owner takes the preview");
        assert!(sink.shows(&held));
        assert!(sink.offer(7, 1_500).0.is_ok());
        sink.finish();
        assert!(!sink.shows(&held), "no preview shows after the last picture");
        assert!(sink.lane.take().is_none(), "the queued frame is released");
        let (answer, left) = sink.offer(7, 2_000);
        assert!(matches!(answer, Err(VideoError::Sink(SinkError::WouldBlock))), "{answer:?}");
        assert!(left);

        // The sink is retired.
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());
        let held = sink.lane.take().expect("the owner takes the preview");
        assert!(sink.shows(&held));
        assert!(sink.offer(7, 1_500).0.is_ok());
        sink.retire();
        assert!(!sink.shows(&held), "a closing sink posts no preview");
        assert!(sink.lane.take().is_none(), "the queued frame is released");
        let (answer, left) = sink.offer(7, 2_000);
        assert!(matches!(answer, Err(VideoError::Superseded)), "{answer:?}");
        assert!(left);
        assert!(sink.lane.take().is_none(), "no refused preview was queued");
    }

    #[test]
    fn a_source_change_keeps_the_old_sources_preview_off_the_surface() {
        let mut sink = Sink::frames(7);
        assert!(sink.offer(7, 1_000).0.is_ok());
        let held = sink.lane.take().expect("the owner takes the preview");
        assert!(sink.shows(&held));
        assert!(sink.offer(7, 1_500).0.is_ok());

        // Another source opens on the same sink. Its pictures have another size.
        sink.open(8, 32);
        assert!(!sink.shows(&held), "the old source's preview is not posted");
        assert!(sink.lane.take().is_none(), "the old source's queued frame is released");
        let (answer, left) = sink.offer(7, 2_000);
        assert!(matches!(answer, Err(VideoError::Superseded)), "{answer:?}");
        assert!(left);
        assert!(sink.lane.take().is_none(), "no refused preview was queued");

        // The new source shows its own preview, packed by its own format.
        let (answer, _) = sink.offer(8, 0);
        assert!(answer.is_ok(), "{answer:?}");
        let fresh = sink.lane.take().expect("the new source's preview");
        assert_eq!(fresh.request.producer, ProducerId(8));
        let VideoTarget::Frames { params, .. } = &fresh.request.target else {
            panic!("the preview carries a frames request");
        };
        assert_eq!(params.width, Some(32));
        assert!(sink.shows(&fresh));
    }

    /// What a picture learned about its surface on the way.
    fn learned() -> SwSurfaceState {
        let mut surfaces = SwSurfaceState::default();
        surfaces.reject(SwSurface::P010);
        surfaces
    }

    #[test]
    fn a_shown_preview_reports_nothing_that_playback_owns() {
        let played = SwPicture::Played.report(SwPost::Shown { hdr_output: true }, learned());
        assert_eq!(
            played,
            SwReport {
                hdr: Some(true),
                ready: true,
                error: None,
                release_credit: true,
                surfaces: Some(learned()),
            },
            "a played picture reports readiness, its HDR mode and its credit"
        );

        // No readiness: the position, the clock and the sound wait for the
        // seek's own picture. No HDR mode, no credit and no surface record.
        let preview = SwPicture::Preview.report(SwPost::Shown { hdr_output: true }, learned());
        assert_eq!(preview, SwReport::default());
    }

    #[test]
    fn a_preview_that_does_not_show_is_lost_without_an_error() {
        let failed = || SwPost::Failed("window.lock".into());
        assert_eq!(
            SwPicture::Played.report(failed(), learned()),
            SwReport {
                hdr: None,
                ready: false,
                error: Some("window.lock".into()),
                release_credit: true,
                surfaces: Some(learned()),
            },
            "a played picture that the surface cannot show stops playback"
        );
        assert_eq!(
            SwPicture::Played.report(SwPost::Dropped, learned()),
            SwReport { release_credit: true, surfaces: Some(learned()), ..SwReport::default() }
        );

        assert_eq!(SwPicture::Preview.report(failed(), learned()), SwReport::default());
        assert_eq!(SwPicture::Preview.report(SwPost::Dropped, learned()), SwReport::default());
    }
}
