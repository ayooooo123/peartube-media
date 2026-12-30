//! Android VideoSink backed by a persistent owner thread via `video_owner`.
//!
//! All MediaCodec and software Surface operations occur on the owner thread.
//! The frontend communicates through a bounded, short-lock mailbox.

use super::backend::{BackendShared, BackendView};
use super::dovi_p5_gl::P5Gpu;
use super::surface::{SurfaceBinding, SurfaceBindingLease, SurfaceId};
use super::vsync::{VsyncPacer, release_lead_ns};
use crate::android_hdr::{SwApplied, SwColor, SwFrameShape, SwStandard, SwSurface, SwSurfaceState, HdrTransfer};
use crate::android_paused_frame::{PaintedSurface, PausedHold};
use crate::android_preview::{Intake, PreviewLane, QueuedPreview, SinkNow, SwPicture, SwPost, SwReport};
use crate::android_video::access_unit::{InputPlan, PictureInput, RpuRule};
use crate::android_video::dovi::{android_profile, profile_level_keys};
use crate::android_video::rate::{FormatNumber, open_with_rate, rate_keys};
use crate::android_video::release::{Release, failed_release, record_error, release};
use crate::android_video::switches::{dolby_vision_off, trace_on};
use crate::android_video::trace::Trace;
use crate::backend::{
    Clock, FrameDecision, FrameRateMode, PictureReady, PreparedFrameId, ProducerId, SinkError, VideoControl,
    VideoError, VideoMode, VideoOutput, VideoRequest, VideoSink, VideoTarget,
};
use crate::clock::current_monotonic_ns;
use crate::video_owner::{try_spawn, OwnerError, OwnerTicket};
use ndk::data_space::{DataSpace, DataSpaceRange, DataSpaceStandard, DataSpaceTransfer};
use ndk::hardware_buffer_format::HardwareBufferFormat;
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
    OutputBuffer,
};
use ndk::media::media_format::MediaFormat;
use ndk::native_window::NativeWindow;
use oxideav_core::{CodecParameters, ColorSignal, Packet, PixelFormat, VideoFrame};
use oxideav_pixfmt::FrameInfo;
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

/// Stuffs every byte of `src` straight into an uninitialized NDK buffer slice — LLVM lowers this tight stroke to memcpy without `unsafe`.
#[inline]
fn write_bytes_to_uninit(dst: &mut [std::mem::MaybeUninit<u8>], src: &[u8]) {
    for (d, &b) in dst[..src.len()].iter_mut().zip(src) {
        d.write(b);
    }
}

impl crate::android_hdr::SwWindow for NativeWindow {
    fn set_geometry(&self, w: u32, h: u32, format: i32) -> bool {
        self.set_buffers_geometry(w as i32, h as i32, Some(HardwareBufferFormat::from(format))).is_ok()
    }

    fn set_data_space(&self, data_space: i32) -> bool {
        self.set_buffers_data_space(DataSpace::from(data_space)).is_ok()
    }
}

/// Posts a held RGBA buffer as opaque black, which looks the same under any
/// data space, so stale or SDR pixels never show under an HDR one.
fn post_black_rgba(mut guard: ndk::native_window::NativeWindowBufferLockGuard<'_>) {
    if let Some(dst) = guard.bytes() {
        for px in dst.chunks_exact_mut(4) {
            for (d, b) in px.iter_mut().zip([0u8, 0, 0, 255]) {
                d.write(b);
            }
        }
    }
}

/// Covers the last picture on a window that no decoder uses any more. `software`: the CPU drew the pictures, so
/// it is connected to the window already, and EGL may be refused.
fn blacken_window(window: &NativeWindow, software: bool) {
    let Err(e) = super::dovi_p5_gl::post_black(window) else {
        return;
    };
    if !software {
        video_log(&format!("refused video: no black picture: {e}"));
        return;
    }
    let ready = window.set_buffers_geometry(16, 16, Some(HardwareBufferFormat::R8G8B8A8_UNORM)).is_ok()
        && window.set_buffers_data_space(DataSpace::Srgb).is_ok();
    match window.lock(None) {
        Ok(guard) if ready => post_black_rgba(guard),
        Ok(_) => video_log("refused video: the window took no black picture"),
        Err(e) => video_log(&format!("refused video: no black picture: {e:?}")),
    }
}

/// Android `ADataSpace` for a software P010 or YV12 surface.
fn sw_data_space(color: &SwColor) -> DataSpace {
    let standard = match color.standard {
        SwStandard::Bt2020 => DataSpaceStandard::Bt2020,
        SwStandard::Bt709 => DataSpaceStandard::Bt709,
        SwStandard::Bt601_525 => DataSpaceStandard::Bt601_525,
        SwStandard::Bt601_625 => DataSpaceStandard::Bt601_625,
    };
    let transfer = match color.transfer {
        Some(HdrTransfer::Pq) => DataSpaceTransfer::St2084,
        Some(HdrTransfer::Hlg) => DataSpaceTransfer::HLG,
        None => DataSpaceTransfer::Smpte170M,
    };
    let range = if color.full_range { DataSpaceRange::Full } else { DataSpaceRange::Limited };
    DataSpace::from_parts(standard, transfer, range)
}

const BUFFER_FLAG_KEY_FRAME: u32 = 1;
const BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
const BUFFER_FLAG_END_OF_STREAM: u32 = 4;

pub(crate) enum MailboxInput {
    Packet {
        producer: ProducerId,
        packet: Packet,
        pts: Duration,
        random_access: bool,
    },
    Frame {
        producer: ProducerId,
        request: VideoRequest,
        frame_epoch: u64,
        frame: VideoFrame,
        pts: Duration,
        prepared: Option<PreparedFrameId>,
    },
}

impl MailboxInput {
    pub fn producer(&self) -> ProducerId {
        match self {
            Self::Packet { producer, .. } | Self::Frame { producer, .. } => *producer,
        }
    }
}

/// Owner-held input: credit stays charged until accept-to-native or explicit discard.
pub(crate) struct OwnerHeldInput {
    pub input: MailboxInput,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparationSlot {
    pub producer: ProducerId,
    pub token: PreparedFrameId,
    pub decision: Option<FrameDecision>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecisionResult {
    Present,
    Discard,
    Cancelled,
}

pub(crate) struct MailboxState {
    pub current_request: Option<VideoRequest>,
    pub input: Option<MailboxInput>,
    /// False while mailbox OR owner holds the single shared credit.
    pub input_credit_available: bool,
    pub preparation: Option<PreparationSlot>,
    pub next_prepared_id: u64,
    pub eos_requested: Option<ProducerId>,
    pub eos_confirmed: Option<ProducerId>,
    pub transition_result: Option<(ProducerId, Result<VideoMode, VideoError>)>,
    pub async_error: Option<(ProducerId, VideoError)>,
    pub playing: bool,
    pub present_from: Duration,
    /// Concrete codec epoch; advanced on every flush/replacement.
    pub codec_epoch: u64,
    /// Invalidates accepted software input on any intervening reset.
    pub frame_epoch: u64,
    pub retire_requested: bool,
    /// The video was refused for good: its last picture must leave the screen.
    pub refused: bool,
    pub configured: bool,
    /// The preview of a seek, outside the input credit.
    pub preview: PreviewLane,
}

impl MailboxState {
    /// The owner set the output up for `producer`'s current request.
    fn is_configured(&self, producer: ProducerId) -> bool {
        self.configured
            && matches!(&self.transition_result, Some((p, Ok(_))) if *p == producer)
    }
    fn validate_frame_admission(
        &self,
        producer: ProducerId,
    ) -> Result<(VideoRequest, u64), VideoError> {
        match &self.current_request {
            Some(req) if req.producer == producer => {
                if req.control.cancelled(producer, req.seek_generation) {
                    return Err(VideoError::Superseded);
                }
            }
            Some(_) => return Err(VideoError::Superseded),
            None => return Err(VideoError::Superseded),
        }

        if let Some((p, err)) = &self.async_error {
            if *p == producer {
                return Err(err.clone());
            }
        }

        if self.eos_requested == Some(producer) {
            return Err(VideoError::Sink(SinkError::WouldBlock));
        }

        if !self.input_credit_available || self.input.is_some() {
            return Err(VideoError::Sink(SinkError::WouldBlock));
        }

        let request = self.current_request.as_ref().unwrap().clone();
        if !matches!(request.target, VideoTarget::Frames { .. }) {
            return Err(VideoError::Unsupported);
        }

        Ok((request, self.frame_epoch))
    }
}

pub struct VideoMailbox {
    state: Mutex<MailboxState>,
    wake_owner: Condvar,
    /// Real current request control wake; never a no-op stand-in once set.
    wake_frontend: Mutex<Option<Arc<dyn VideoControl>>>,
    prefer_software: AtomicBool,
}

impl VideoMailbox {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MailboxState {
                current_request: None,
                input: None,
                input_credit_available: true,
                preparation: None,
                next_prepared_id: 1,
                eos_requested: None,
                eos_confirmed: None,
                transition_result: None,
                async_error: None,
                playing: true,
                present_from: Duration::ZERO,
                codec_epoch: 0,
                frame_epoch: 0,
                retire_requested: false,
                refused: false,
                configured: false,
                preview: PreviewLane::default(),
            }),
            wake_owner: Condvar::new(),
            wake_frontend: Mutex::new(None),
            prefer_software: AtomicBool::new(false),
        }
    }

    pub fn set_prefer_software(&self, prefer: bool) {
        self.prefer_software.store(prefer, Ordering::SeqCst);
    }

    pub fn prefer_software(&self) -> bool {
        self.prefer_software.load(Ordering::SeqCst)
    }

    fn wake_frontend_outside(&self) {
        let ctrl = self.wake_frontend.lock().clone();
        if let Some(c) = ctrl {
            c.wake();
        }
    }

    pub fn set_request(&self, request: VideoRequest) {
        let mut state = self.state.lock();
        let changed = match &state.current_request {
            Some(existing) => {
                existing.producer != request.producer
                    || existing.output_revision != request.output_revision
                    || existing.seek_generation != request.seek_generation
                    || request_mode_key(&existing.target) != request_mode_key(&request.target)
            }
            None => true,
        };
        if changed {
            let preserving = state.current_request.as_ref().is_some_and(|old| {
                matches!(old.target, VideoTarget::Frames { .. })
                    && matches!(request.target, VideoTarget::Frames { reset: false, .. })
                    && old.seek_generation == request.seek_generation
                    && old.output_revision == request.output_revision
            });
            if !preserving {
                state.frame_epoch = state.frame_epoch.checked_add(1).expect("frame epoch exhausted");
                state.preparation = None;
            }
            // Seed present_from from the immutable compressed request (parity with Apple).
            if let VideoTarget::Compressed { present_from, .. } = &request.target {
                state.present_from = *present_from;
            }
        }
        *self.wake_frontend.lock() = Some(request.control.clone());
        state.current_request = Some(request);
        if changed {
            state.transition_result = None;
            state.async_error = None;
            state.eos_requested = None;
            state.eos_confirmed = None;
            state.configured = false;
            state.preview.clear();
            // Do not drop owner-held credit here; owner discards stale producer input.
            self.wake_owner.notify_all();
        }
    }

    pub fn request_retire(&self) {
        let mut state = self.state.lock();
        state.retire_requested = true;
        state.preview.clear();
        self.wake_owner.notify_all();
    }

    pub fn poll_transition_result(
        &self,
        producer: ProducerId,
    ) -> Poll<Result<VideoMode, VideoError>> {
        let state = self.state.lock();
        // Error precedes cached success (C7).
        if let Some((p, err)) = &state.async_error {
            if *p == producer {
                return Poll::Ready(Err(err.clone()));
            }
        }
        if let Some((p, res)) = &state.transition_result {
            if *p == producer {
                return Poll::Ready(res.clone());
            }
        }
        Poll::Pending
    }

    pub fn push_packet(
        &self,
        producer: ProducerId,
        packet: &mut Option<Packet>,
        pts: Duration,
        random_access: bool,
    ) -> Result<(), VideoError> {
        let mut state = self.state.lock();

        match &state.current_request {
            Some(req) if req.producer == producer => {
                if req.control.cancelled(producer, req.seek_generation) {
                    return Err(VideoError::Superseded);
                }
            }
            Some(_) => return Err(VideoError::Superseded),
            None => {}
        }

        if let Some((p, err)) = &state.async_error {
            if *p == producer {
                return Err(err.clone());
            }
        }

        if state.eos_requested == Some(producer) {
            return Err(VideoError::Sink(SinkError::WouldBlock));
        }

        if !state.input_credit_available || state.input.is_some() {
            return Err(VideoError::Sink(SinkError::WouldBlock));
        }

        let pkt = packet.take().expect("push_packet called with Some");
        state.input = Some(MailboxInput::Packet {
            producer,
            packet: pkt,
            pts,
            random_access,
        });
        state.input_credit_available = false;
        self.wake_owner.notify_all();
        Ok(())
    }

    pub fn push_frame(
        &self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<(), VideoError> {
        let mut state = self.state.lock();
        let (request, frame_epoch) = state.validate_frame_admission(producer)?;
        state.preview.played(frame_epoch);
        let f = frame.take().expect("push_frame called with Some");
        state.input = Some(MailboxInput::Frame {
            producer,
            request,
            frame_epoch,
            frame: f,
            pts,
            prepared: None,
        });
        state.input_credit_available = false;
        state.preparation = None;
        self.wake_owner.notify_all();
        Ok(())
    }

    /// Queues the preview of a seek for the owner thread. It takes no input
    /// credit and never waits. `output` and `suspended` are the backend's
    /// view of the surface now.
    pub fn push_preview(
        &self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
        output: VideoOutput,
        suspended: bool,
    ) -> Result<(), VideoError> {
        // User control code never runs under the mailbox lock.
        let control = {
            let state = self.state.lock();
            state
                .current_request
                .as_ref()
                .filter(|req| req.producer == producer)
                .map(|req| (req.control.clone(), req.seek_generation))
        };
        let cancelled = control.is_some_and(|(control, seek)| control.cancelled(producer, seek));
        let mut state = self.state.lock();
        let state = &mut *state;
        let now = SinkNow {
            request: state.current_request.as_ref(),
            cancelled,
            frame_epoch: state.frame_epoch,
            output,
            suspended,
            sealed: state.eos_requested == Some(producer),
            retiring: state.retire_requested,
        };
        let intake = Intake {
            configured: state.is_configured(producer),
            error: state.async_error.as_ref().filter(|(p, _)| *p == producer).map(|(_, err)| err),
        };
        state.preview.offer(&now, &intake, producer, frame, pts)?;
        self.wake_owner.notify_all();
        Ok(())
    }

    /// Takes the queued preview for the owner thread, unless it went stale
    /// while it waited.
    pub(crate) fn take_preview_for_owner(&self, backend: &BackendView) -> Option<QueuedPreview> {
        let preview = self.state.lock().preview.take()?;
        self.preview_shows(&preview, backend).then_some(preview)
    }

    /// Whether the owner may still post `preview`. Never waits.
    pub(crate) fn preview_shows(&self, preview: &QueuedPreview, backend: &BackendView) -> bool {
        let output = backend.video_output();
        let suspended = backend.is_suspended();
        // User control code never runs under the mailbox lock.
        let request = &preview.request;
        let cancelled = request.control.cancelled(request.producer, request.seek_generation);
        let state = self.state.lock();
        let now = SinkNow {
            request: state.current_request.as_ref(),
            cancelled,
            frame_epoch: state.frame_epoch,
            output,
            suspended,
            sealed: state.eos_requested == Some(request.producer),
            retiring: state.retire_requested,
        };
        state.preview.shows(preview, &now)
    }

    pub fn prepare_frame(
        &self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<PreparedFrameId, VideoError> {
        let mut state = self.state.lock();
        let (request, frame_epoch) = state.validate_frame_admission(producer)?;

        let token_val = state.next_prepared_id;
        let next_id = token_val.checked_add(1).ok_or_else(|| {
            VideoError::Sink(SinkError::Fatal("prepared frame id overflow".into()))
        })?;

        let token = PreparedFrameId(token_val);
        state.next_prepared_id = next_id;
        state.preview.played(frame_epoch);

        let f = frame.take().expect("prepare_frame called with Some");
        state.input = Some(MailboxInput::Frame {
            producer,
            request,
            frame_epoch,
            frame: f,
            pts,
            prepared: Some(token),
        });
        state.input_credit_available = false;
        state.preparation = Some(PreparationSlot {
            producer,
            token,
            decision: None,
        });
        self.wake_owner.notify_all();
        Ok(token)
    }

    pub fn decide_frame(
        &self,
        producer: ProducerId,
        token: PreparedFrameId,
        decision: FrameDecision,
    ) -> Result<(), VideoError> {
        let request = self.state.lock().current_request.clone()
            .ok_or(VideoError::Superseded)?;
        if request.control.cancelled(request.producer, request.seek_generation) {
            return Err(VideoError::Superseded);
        }
        let mut state = self.state.lock();
        if state.retire_requested
            || state.current_request.as_ref().map(|r| r.producer) != Some(request.producer)
        {
            return Err(VideoError::Superseded);
        }

        if let Some((p, err)) = &state.async_error {
            if *p == producer {
                return Err(err.clone());
            }
        }

        match &mut state.preparation {
            Some(slot) if slot.token == token && slot.producer == producer => {
                match slot.decision {
                    Some(existing) => {
                        if existing == decision {
                            Ok(())
                        } else {
                            Err(VideoError::Sink(SinkError::Fatal(
                                "conflicting decision for prepared frame".into(),
                            )))
                        }
                    }
                    None => {
                        slot.decision = Some(decision);
                        self.wake_owner.notify_all();
                        Ok(())
                    }
                }
            }
            _ => Err(VideoError::Superseded),
        }
    }

    pub fn present_from(&self, producer: ProducerId, start: Duration) -> Result<(), VideoError> {
        let mut state = self.state.lock();
        match &state.current_request {
            Some(req) if req.producer == producer => {
                state.present_from = start;
                self.wake_owner.notify_all();
                Ok(())
            }
            _ => Err(VideoError::Superseded),
        }
    }

    pub fn set_playing(&self, producer: ProducerId, playing: bool) -> Result<(), VideoError> {
        let mut state = self.state.lock();
        match &state.current_request {
            Some(req) if req.producer == producer => {
                state.playing = playing;
                self.wake_owner.notify_all();
                Ok(())
            }
            _ => Err(VideoError::Superseded),
        }
    }

    pub fn poll_finish(&self, producer: ProducerId) -> Poll<Result<(), VideoError>> {
        let mut state = self.state.lock();
        if let Some((p, err)) = &state.async_error {
            if *p == producer {
                return Poll::Ready(Err(err.clone()));
            }
        }
        if let Some(p) = state.eos_confirmed {
            if p == producer {
                return Poll::Ready(Ok(()));
            }
        }
        match &state.current_request {
            Some(req) if req.producer == producer => {}
            Some(_) => return Poll::Ready(Err(VideoError::Superseded)),
            None => {}
        }
        // Stale finish must not seal or occupy a different producer's marker (C12).
        match state.eos_requested {
            None => {
                state.eos_requested = Some(producer);
                // No preview shows after the producer's last picture.
                state.preview.clear();
                self.wake_owner.notify_all();
            }
            Some(existing) if existing == producer => {}
            Some(_) => return Poll::Ready(Err(VideoError::Superseded)),
        }
        Poll::Pending
    }

    pub fn eos_requested_producer(&self) -> Option<ProducerId> {
        self.state.lock().eos_requested
    }

    /// Take mailbox input into owner-held credit without restoring the credit (C8).
    pub fn take_input_for_owner(&self) -> Option<OwnerHeldInput> {
        let mut state = self.state.lock();
        state.input.take().map(|input| OwnerHeldInput { input })
    }

    pub fn release_input_credit(&self) {
        let mut state = self.state.lock();
        state.input_credit_available = true;
        state.preparation = None;
        drop(state);
        self.wake_frontend_outside();
        self.wake_owner.notify_all();
    }

    pub fn accept_owner_input(&self, held: OwnerHeldInput) {
        drop(held);
        self.release_input_credit();
    }

    pub fn discard_owner_input(&self, held: OwnerHeldInput) {
        drop(held);
        self.release_input_credit();
    }

    pub fn notify_owner(&self) {
        self.wake_owner.notify_all();
    }

    pub fn set_transition_result(
        &self,
        producer: ProducerId,
        res: Result<VideoMode, VideoError>,
    ) {
        {
            let mut state = self.state.lock();
            if matches!(res, Ok(_)) {
                state.configured = true;
            }
            state.transition_result = Some((producer, res));
        }
        self.wake_frontend_outside();
    }

    pub fn set_async_error(&self, producer: ProducerId, err: VideoError) {
        {
            let mut state = self.state.lock();
            record_error(&mut state.async_error, producer, err);
        }
        self.wake_frontend_outside();
    }

    pub fn confirm_eos(&self, producer: ProducerId) {
        {
            let mut state = self.state.lock();
            state.eos_confirmed = Some(producer);
        }
        self.wake_frontend_outside();
    }

    pub fn publish_picture_ready(&self, producer: ProducerId, pts: Duration) {
        let ready_cb = {
            let state = self.state.lock();
            match &state.current_request {
                Some(req) if req.producer == producer => match &req.target {
                    VideoTarget::Compressed { ready, .. } | VideoTarget::Frames { ready, .. } => {
                        Some(ready.clone())
                    }
                    _ => None,
                },
                _ => None,
            }
        };
        if let Some(ready) = ready_cb {
            ready.ready(pts);
        }
    }

    /// Only the native owner waits here. Cancellation can precede publication of
    /// a preserving successor; it is not, by itself, permission to lose input.
    fn await_frame_policy(
        &self,
        accepted: &VideoRequest,
        epoch: u64,
        backend: &BackendView,
    ) -> bool {
        loop {
            let desired = {
                let state = self.state.lock();
                if state.retire_requested || state.frame_epoch != epoch {
                    return false;
                }
                state.current_request.clone()
            };
            let output = backend.video_output();
            if backend.is_suspended() || !output.available
                || output.revision != accepted.output_revision
            {
                return false;
            }
            let Some(desired) = desired else { return false };
            let compatible = desired.producer == accepted.producer
                || (desired.seek_generation == accepted.seek_generation
                    && desired.output_revision == accepted.output_revision
                    && matches!(desired.target, VideoTarget::Frames { reset: false, .. }));
            if !compatible {
                return false;
            }
            // User control code never runs under the mailbox lock.
            let cancelled = desired.control.cancelled(desired.producer, desired.seek_generation);
            let expired_successor = desired.producer != accepted.producer
                && desired.control.active_now() > desired.deadline;
            let mut state = self.state.lock();
            if state.retire_requested || state.frame_epoch != epoch {
                return false;
            }
            if state.current_request.as_ref().map(|r| r.producer) != Some(desired.producer) {
                continue;
            }
            if expired_successor {
                return false;
            }
            if !cancelled {
                return true;
            }
            self.wake_owner.wait_for(&mut state, Duration::from_millis(10));
        }
    }

    /// Wait for a decision on a prepared frame token before window lock/post.
    ///
    /// Rechecks retirement, epoch, output revision/suspension, and request
    /// compatibility/cancellation on wakes. Control callbacks never run under locks.
    pub(crate) fn await_frame_decision(
        &self,
        token: PreparedFrameId,
        producer: ProducerId,
        accepted: &VideoRequest,
        epoch: u64,
        backend: &BackendView,
    ) -> DecisionResult {
        loop {
            let desired = {
                let state = self.state.lock();
                if state.retire_requested || state.frame_epoch != epoch {
                    return DecisionResult::Cancelled;
                }
                state.current_request.clone()
            };
            let output = backend.video_output();
            if backend.is_suspended()
                || !output.available
                || output.revision != accepted.output_revision
            {
                return DecisionResult::Cancelled;
            }
            let Some(desired) = desired else {
                return DecisionResult::Cancelled;
            };
            let compatible = desired.producer == accepted.producer
                || (desired.seek_generation == accepted.seek_generation
                    && desired.output_revision == accepted.output_revision
                    && matches!(desired.target, VideoTarget::Frames { reset: false, .. }));
            if !compatible {
                return DecisionResult::Cancelled;
            }

            // User control code never runs under the mailbox lock.
            let cancelled = desired.control.cancelled(desired.producer, desired.seek_generation);
            let expired_successor = desired.producer != accepted.producer
                && desired.control.active_now() > desired.deadline;

            let mut state = self.state.lock();
            if state.retire_requested || state.frame_epoch != epoch {
                return DecisionResult::Cancelled;
            }
            if state.current_request.as_ref().map(|r| r.producer) != Some(desired.producer) {
                continue;
            }
            if expired_successor {
                return DecisionResult::Cancelled;
            }

            match &state.preparation {
                Some(slot) if slot.token == token && slot.producer == producer => {
                    match slot.decision {
                        Some(FrameDecision::Discard) => {
                            return DecisionResult::Discard;
                        }
                        Some(FrameDecision::Present) => {
                            if !cancelled {
                                return DecisionResult::Present;
                            }
                            self.wake_owner.wait_for(&mut state, Duration::from_millis(10));
                        }
                        None => {
                            self.wake_owner.wait_for(&mut state, Duration::from_millis(10));
                        }
                    }
                }
                _ => {
                    return DecisionResult::Cancelled;
                }
            }
        }
    }

    #[cfg(test)]
    pub fn frame_epoch(&self) -> u64 {
        self.state.lock().frame_epoch
    }

    #[cfg(test)]
    pub fn set_next_prepared_id_for_test(&self, id: u64) {
        self.state.lock().next_prepared_id = id;
    }

    #[cfg(test)]
    pub fn present_from_for_test(&self) -> Duration {
        self.state.lock().present_from
    }

    pub fn codec_epoch(&self) -> u64 {
        self.state.lock().codec_epoch
    }

    pub fn bump_codec_epoch(&self) -> u64 {
        let mut state = self.state.lock();
        state.codec_epoch = state.codec_epoch.wrapping_add(1);
        state.codec_epoch
    }

    pub fn is_valid_codec_epoch(&self, epoch: u64) -> bool {
        self.state.lock().codec_epoch == epoch
    }

    pub fn has_pending_input(&self) -> bool {
        self.state.lock().input.is_some()
    }

    pub fn is_input_empty(&self) -> bool {
        self.state.lock().input.is_none()
    }

    pub fn is_credit_free_and_empty(&self) -> bool {
        let state = self.state.lock();
        state.input.is_none() && state.input_credit_available
    }

    pub fn wait_owner(&self, timeout: Duration) {
        let mut state = self.state.lock();
        self.wake_owner.wait_for(&mut state, timeout);
    }

    pub fn is_configured(&self, producer: ProducerId) -> bool {
        self.state.lock().is_configured(producer)
    }
}

fn request_mode_key(target: &VideoTarget) -> u8 {
    match target {
        VideoTarget::Compressed { .. } => 0,
        VideoTarget::Frames { .. } => 1,
        VideoTarget::Retired => 2,
    }
}

pub struct AndroidVideoSink {
    backend: BackendView,
    clock: Arc<dyn Clock>,
    mailbox: Arc<VideoMailbox>,
    owner_ticket: Option<OwnerTicket>,
    prefer_software: bool,
    frame_rate_mode: FrameRateMode,
    terminally_retired: bool,
    terminal_error: Option<VideoError>,
}

impl AndroidVideoSink {
    pub fn new(backend: Arc<BackendShared>, clock: Arc<dyn Clock>, frame_rate_mode: FrameRateMode) -> Self {
        Self::new_scoped(BackendView::shared_only(backend), clock, frame_rate_mode)
    }

    pub(crate) fn new_scoped(
        backend: BackendView,
        clock: Arc<dyn Clock>,
        frame_rate_mode: FrameRateMode,
    ) -> Self {
        Self {
            backend,
            clock,
            mailbox: Arc::new(VideoMailbox::new()),
            owner_ticket: None,
            frame_rate_mode,
            prefer_software: false,
            terminally_retired: false,
            terminal_error: None,
        }
    }

    pub fn prefer_software_decoder(&mut self, prefer: bool) {
        self.prefer_software = prefer;
        self.mailbox.set_prefer_software(prefer);
    }

    pub fn on_output_invalidated(&mut self) {
        // Output revision/suspension already revoke the old producer. Only the
        // native owner changes codec epochs when it flushes or replaces a codec:
        // this notification can arrive after the successor has configured.
        self.mailbox.notify_owner();
        self.mailbox.wake_frontend_outside();
    }
}

impl VideoSink for AndroidVideoSink {
    fn output(&self) -> VideoOutput {
        self.backend.video_output()
    }

    fn platform_decoder(&self) -> &'static str {
        "MediaCodec"
    }

    fn prefer_software_decoder(&mut self, prefer: bool) -> bool {
        AndroidVideoSink::prefer_software_decoder(self, prefer);
        true
    }

    fn needs_dovi_profile(&self) -> bool {
        true
    }

    fn refused(&mut self) {
        self.mailbox.state.lock().refused = true;
    }

    fn poll_transition(
        &mut self,
        request: &VideoRequest,
    ) -> Poll<Result<VideoMode, VideoError>> {
        if matches!(request.target, VideoTarget::Retired) {
            self.backend.set_video_hdr(false);
            if self.terminally_retired {
                if let Some(err) = &self.terminal_error {
                    return Poll::Ready(Err(err.clone()));
                }
                return Poll::Ready(Ok(VideoMode::Retired));
            }
            self.mailbox.request_retire();
            if let Some(ticket) = &self.owner_ticket {
                match ticket.poll() {
                    Poll::Ready(Ok(())) => {
                        self.terminally_retired = true;
                        self.owner_ticket = None;
                        return Poll::Ready(Ok(VideoMode::Retired));
                    }
                    Poll::Ready(Err(e)) => {
                        // Failed retirement stays failed; never becomes successful Retired (C7).
                        self.terminally_retired = true;
                        self.owner_ticket = None;
                        let err = VideoError::Sink(SinkError::Fatal(e));
                        self.terminal_error = Some(err.clone());
                        return Poll::Ready(Err(err));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            } else {
                self.terminally_retired = true;
                return Poll::Ready(Ok(VideoMode::Retired));
            }
        }

        if self.terminally_retired {
            if let Some(err) = &self.terminal_error {
                return Poll::Ready(Err(err.clone()));
            }
            return Poll::Ready(Ok(VideoMode::Retired));
        }

        if request
            .control
            .cancelled(request.producer, request.seek_generation)
        {
            return Poll::Ready(Err(VideoError::Superseded));
        }

        // Ticket failure before cached success (C7).
        if let Some(ticket) = &self.owner_ticket {
            if let Poll::Ready(Err(e)) = ticket.poll() {
                self.owner_ticket = None;
                // See `push_packet`'s note: a platform decoder that took the
                // native owner down with it must not end the film.
                return Poll::Ready(Err(if matches!(request.target, VideoTarget::Compressed { .. }) {
                    VideoError::Sink(SinkError::Fallback(e))
                } else {
                    VideoError::Sink(SinkError::Fatal(e))
                }));
            }
        }

        let cached = self.mailbox.poll_transition_result(request.producer);
        if let Poll::Ready(res) = cached {
            return Poll::Ready(res);
        }

        // Deadline applies only while transition is still pending (not steady configured).
        if !self.mailbox.is_configured(request.producer) {
            if let Some(error) = pending_transition_error(request) {
                return Poll::Ready(Err(error));
            }
        }

        if self.owner_ticket.is_none() {
            let mailbox = self.mailbox.clone();
            let backend = self.backend.clone();
            let clock = self.clock.clone();
            let frame_rate_mode = self.frame_rate_mode;
            let wake = {
                let ctrl = request.control.clone();
                Arc::new(move || ctrl.wake())
            };

            match try_spawn(
                move || run_video_owner(mailbox, backend, clock, frame_rate_mode),
                wake,
            ) {
                Ok(ticket) => self.owner_ticket = Some(ticket),
                Err(OwnerError::Capacity) => {
                    return Poll::Pending;
                }
                Err(OwnerError::Spawn(e)) => {
                    return Poll::Ready(Err(VideoError::Sink(SinkError::Fatal(e))));
                }
            }
        }

        match &request.target {
            VideoTarget::Compressed { params, .. } | VideoTarget::Frames { params, .. } => {
                self.backend.set_video_hdr(crate::android_hdr::video_is_hdr(params));
            }
            VideoTarget::Retired => {}
        }

        self.mailbox.set_request(request.clone());

        if let Some(ticket) = &self.owner_ticket {
            if let Poll::Ready(Err(e)) = ticket.poll() {
                self.owner_ticket = None;
                // A platform decoder that took its native owner down with it
                // must not end the film; the engine switches to software.
                return Poll::Ready(Err(if matches!(request.target, VideoTarget::Compressed { .. }) {
                    VideoError::Sink(SinkError::Fallback(e))
                } else {
                    VideoError::Sink(SinkError::Fatal(e))
                }));
            }
        }

        self.mailbox.poll_transition_result(request.producer)
    }

    fn push_packet(
        &mut self,
        producer: ProducerId,
        packet: &mut Option<Packet>,
        pts: Duration,
        random_access: bool,
    ) -> Result<(), VideoError> {
        self.mailbox
            .push_packet(producer, packet, pts, random_access)
    }

    fn push_frame(
        &mut self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<(), VideoError> {
        self.mailbox.push_frame(producer, frame, pts)
    }

    fn push_preview(
        &mut self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<(), VideoError> {
        self.mailbox.push_preview(
            producer,
            frame,
            pts,
            self.backend.video_output(),
            self.backend.is_suspended(),
        )
    }

    fn prepare_frame(
        &mut self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<PreparedFrameId, VideoError> {
        self.mailbox.prepare_frame(producer, frame, pts)
    }

    fn decide_frame(
        &mut self,
        producer: ProducerId,
        frame: PreparedFrameId,
        decision: FrameDecision,
    ) -> Result<(), VideoError> {
        self.mailbox.decide_frame(producer, frame, decision)
    }

    fn present_from(&mut self, producer: ProducerId, start: Duration) -> Result<(), VideoError> {
        self.mailbox.present_from(producer, start)
    }

    fn set_playing(&mut self, producer: ProducerId, playing: bool) -> Result<(), VideoError> {
        self.mailbox.set_playing(producer, playing)
    }

    fn frame_lead(&self) -> Duration {
        Duration::ZERO
    }

    fn poll_finish(&mut self, producer: ProducerId) -> Poll<Result<(), VideoError>> {
        if let Some(err) = &self.terminal_error {
            return Poll::Ready(Err(err.clone()));
        }
        if let Some(ticket) = &self.owner_ticket {
            if let Poll::Ready(Err(e)) = ticket.poll() {
                self.owner_ticket = None;
                return Poll::Ready(Err(VideoError::Sink(SinkError::Fatal(e))));
            }
        }
        self.mailbox.poll_finish(producer)
    }
}

impl Drop for AndroidVideoSink {
    fn drop(&mut self) {
        self.mailbox.request_retire();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CsdProgress {
    Need0,
    Need1,
    Done,
}

/// Profile 5 without a Dolby Vision decoder: the codec draws into `gpu`, which converts the colours.
struct P5Output {
    frames: crate::headers::dovi_p5::P5Frames,
    gpu: P5Gpu,
}

struct CodecMeta {
    mime: String,
    width: u32,
    height: u32,
    csd0: Vec<u8>,
    csd1: Vec<u8>,
    nal_length_size: usize,
    packets_are_annex_b: bool,
    bound_surface_id: SurfaceId,
    output_revision: u64,
    prefer_software: bool,
    has_seen_output: bool,
    csd_progress: CsdProgress,
    current_producer: ProducerId,
    codec_epoch: u64,
    convert_p7_to_81: bool,
    has_hdr_static_info: bool,
    nominal_fps: Option<f32>,
    input: PictureInput,
    /// `debug.peartube.dv` was 0 when the codec opened.
    dv_off: bool,
    /// The Dolby Vision record the codec was set up for.
    dovi_record: Option<Vec<u8>>,
    /// The codec gave out an input buffer for a picture or end of stream
    /// since it started or was last flushed.
    needs_flush: bool,
    /// Set by `debug.peartube.video` when the codec opens.
    trace: Option<Trace>,
    p5: Option<P5Output>,
}

impl CodecMeta {
    fn input_plan(&self) -> InputPlan {
        InputPlan {
            framing: if self.packets_are_annex_b {
                crate::headers::codec::Framing::AnnexB
            } else {
                crate::headers::codec::Framing::LengthPrefixed(self.nal_length_size as u8)
            },
            convert_p7_to_81: self.convert_p7_to_81,
            strip_hdr10_plus: self.mime == "video/dolby-vision",
            rpu: match self.mime.as_str() {
                "video/hevc" | "video/dolby-vision" if self.dv_off || self.p5.is_some() => {
                    RpuRule::Remove
                }
                "video/hevc" | "video/dolby-vision" => RpuRule::EveryPicture,
                _ => RpuRule::Ignore,
            },
        }
    }

    fn trace_output(&mut self, pts: Duration, action: &str, due_ns: Option<i64>) {
        if let Some(trace) = &mut self.trace {
            let due_ms = due_ns.map(|ns| ns / 1_000_000);
            video_log(&trace.output(pts.as_micros() as u64, action, due_ms));
        }
    }
}

/// Fields drop in this order: the codec draws into `meta.p5`, and that draws into the window.
struct CodecSession {
    codec: MediaCodec,
    meta: CodecMeta,
}

impl crate::android_video::teardown::Decoder for CodecSession {
    type Error = ndk::media_error::MediaError;
    fn stop(&self) -> Result<(), Self::Error> {
        self.codec.stop()
    }
}

impl CodecSession {
    fn can_reuse(
        &self,
        params: &CodecParameters,
        current_revision: u64,
        current_surface_id: Option<SurfaceId>,
        prefer_software: bool,
    ) -> bool {
        let mime = match codec_id_to_mime(&params.codec_id.0) {
            Some(m) => m,
            None => return false,
        };
        let mime_matches = self.meta.mime == mime
            || (self.meta.mime == "video/dolby-vision" && mime == "video/hevc");
        if !mime_matches {
            return false;
        }
        if self.meta.output_revision != current_revision {
            return false;
        }
        if Some(self.meta.bound_surface_id) != current_surface_id {
            return false;
        }
        if params.width.unwrap_or(0) != self.meta.width
            || params.height.unwrap_or(0) != self.meta.height
        {
            return false;
        }
        if self.meta.prefer_software != prefer_software {
            return false;
        }
        let (new_csd0, new_csd1, new_nls, new_annex_b) = extract_csd(mime, &params.extradata);
        self.meta.csd0 == new_csd0
            && self.meta.csd1 == new_csd1
            && self.meta.nal_length_size == new_nls
            && self.meta.packets_are_annex_b == new_annex_b
    }
}

/// Held output uses the real NDK borrowed OutputBuffer; codec and meta are split
/// so CSD/input can mutate meta without extending lifetimes (C1).
struct HeldOutput<'a> {
    buffer: OutputBuffer<'a>,
    pts: Duration,
    producer: ProducerId,
    codec_epoch: u64,
    eos: bool,
}

enum SessionOutcome {
    Retire,
    Reconfigure,
    SurfaceChanged,
    SurfaceLost,
}

#[derive(Clone, PartialEq, Eq)]
struct RequestKey {
    producer: ProducerId,
    seek_generation: u64,
    output_revision: u64,
    mode: u8,
}

fn try_drain_csd(codec: &MediaCodec, meta: &mut CodecMeta) -> Result<bool, VideoError> {
    loop {
        match meta.csd_progress {
            CsdProgress::Done => return Ok(true),
            CsdProgress::Need0 => {
                if meta.csd0.is_empty() {
                    meta.csd_progress = if meta.csd1.is_empty() {
                        CsdProgress::Done
                    } else {
                        CsdProgress::Need1
                    };
                    continue;
                }
                match codec.dequeue_input_buffer(Duration::ZERO) {
                    Ok(DequeuedInputBufferResult::Buffer(mut buf)) => {
                        let raw = buf.buffer_mut();
                        if raw.len() < meta.csd0.len() {
                            return Err(VideoError::Sink(SinkError::Fallback(
                                "CSD0 buffer capacity too small".into(),
                            )));
                        }
                        write_bytes_to_uninit(raw, &meta.csd0);
                        codec
                            .queue_input_buffer(
                                buf,
                                0,
                                meta.csd0.len(),
                                0,
                                BUFFER_FLAG_CODEC_CONFIG,
                            )
                            .map_err(|e| {
                                VideoError::Sink(SinkError::Fallback(format!(
                                    "queue CSD0 error: {e:?}"
                                )))
                            })?;
                        meta.csd_progress = if meta.csd1.is_empty() {
                            CsdProgress::Done
                        } else {
                            CsdProgress::Need1
                        };
                    }
                    Ok(DequeuedInputBufferResult::TryAgainLater) => return Ok(false),
                    Err(e) => {
                        return Err(VideoError::Sink(SinkError::Fallback(format!(
                            "dequeue for CSD0 error: {e:?}"
                        ))));
                    }
                }
            }
            CsdProgress::Need1 => {
                if meta.csd1.is_empty() {
                    meta.csd_progress = CsdProgress::Done;
                    continue;
                }
                match codec.dequeue_input_buffer(Duration::ZERO) {
                    Ok(DequeuedInputBufferResult::Buffer(mut buf)) => {
                        let raw = buf.buffer_mut();
                        if raw.len() < meta.csd1.len() {
                            return Err(VideoError::Sink(SinkError::Fallback(
                                "CSD1 buffer capacity too small".into(),
                            )));
                        }
                        write_bytes_to_uninit(raw, &meta.csd1);
                        codec
                            .queue_input_buffer(
                                buf,
                                0,
                                meta.csd1.len(),
                                0,
                                BUFFER_FLAG_CODEC_CONFIG,
                            )
                            .map_err(|e| {
                                VideoError::Sink(SinkError::Fallback(format!(
                                    "queue CSD1 error: {e:?}"
                                )))
                            })?;
                        meta.csd_progress = CsdProgress::Done;
                    }
                    Ok(DequeuedInputBufferResult::TryAgainLater) => return Ok(false),
                    Err(e) => {
                        return Err(VideoError::Sink(SinkError::Fallback(format!(
                            "dequeue for CSD1 error: {e:?}"
                        ))));
                    }
                }
            }
        }
    }
}

fn request_still_valid(
    backend: &BackendView,
    mailbox: &VideoMailbox,
    req: &VideoRequest,
    bound_surface: SurfaceId,
    codec_epoch: u64,
) -> bool {
    if req
        .control
        .cancelled(req.producer, req.seek_generation)
    {
        return false;
    }
    if backend.is_suspended() {
        return false;
    }
    if backend.current_surface_id() != Some(bound_surface) {
        return false;
    }
    if req.output_revision != backend.video_output().revision {
        return false;
    }
    let state = mailbox.state.lock();
    !state.retire_requested
        && state.codec_epoch == codec_epoch
        && state.current_request.as_ref().is_some_and(|current| current.producer == req.producer)
}

fn run_codec_session(
    session: &mut CodecSession,
    backend: &BackendView,
    mailbox: &Arc<VideoMailbox>,
    clock: &Arc<dyn Clock>,
    eos_input_queued: &mut Option<(ProducerId, u64)>,
    accepted_in_flight: &mut bool,
    painted: &mut PaintedSurface,
) -> SessionOutcome {
    // Split codec/meta so OutputBuffer can borrow codec while meta mutates (C1).
    let CodecSession { codec, meta } = session;
    let mut held_output: Option<HeldOutput<'_>> = None;
    let mut paused_hold = PausedHold::default();
    let mut vsync_pacer = VsyncPacer::new();

    loop {
        let (req_opt, retire_req, playing, present_from, eos_requested) = {
            let state = mailbox.state.lock();
            (
                state.current_request.clone(),
                state.retire_requested,
                state.playing,
                state.present_from,
                state.eos_requested,
            )
        };

        if retire_req {
            if let Some(held) = held_output.take() {
                let _ = codec.release_output_buffer(held.buffer, false);
            }
            return SessionOutcome::Retire;
        }

        if backend.is_suspended() {
            if let Some(held) = held_output.take()
                && let Err(e) = codec.release_output_buffer(held.buffer, false)
            {
                video_log(&format!("release output buffer on suspend: {e:?}"));
            }
            return SessionOutcome::SurfaceLost;
        }

        let current_surf = backend.current_surface_id();
        if current_surf != Some(meta.bound_surface_id) {
            if let Some(held) = held_output.take()
                && let Err(e) = codec.release_output_buffer(held.buffer, false)
            {
                video_log(&format!("release output buffer on surface change: {e:?}"));
            }
            return if current_surf.is_some() {
                SessionOutcome::SurfaceChanged
            } else {
                SessionOutcome::SurfaceLost
            };
        }

        // A picture of a cancelled request must not reach the window. The next request drops it.
        let (producer, surface, epoch) =
            (meta.current_producer, meta.bound_surface_id, meta.codec_epoch);
        let current = || {
            req_opt.as_ref().is_some_and(|req| {
                req.producer == producer
                    && request_still_valid(backend, mailbox, req, surface, epoch)
            })
        };
        if let Some(p5) = &mut meta.p5
            && let Err(e) = p5.gpu.draw_ready(&current)
        {
            refuse_p5(meta, mailbox, &e);
        }

        if let Some(req) = &req_opt {
            let current_rev = backend.video_output().revision;
            let is_stale_revision = req.output_revision != current_rev;
            let is_new_request = !is_stale_revision
                && (req.producer != meta.current_producer
                    || req.output_revision != meta.output_revision);

            if is_new_request {
                match &req.target {
                    VideoTarget::Compressed { params, .. } => {
                        let current_surf_id = backend.current_surface_id();
                        let prefer_software = mailbox.prefer_software();
                        if session_can_reuse(
                            meta,
                            params,
                            req.output_revision,
                            current_surf_id,
                            prefer_software,
                        ) {
                            // Quiesce held index BEFORE flush (C6).
                            if let Some(held) = held_output.take() {
                                if codec.release_output_buffer(held.buffer, false).is_err() {
                                    return SessionOutcome::Reconfigure;
                                }
                            }
                            let new_epoch = mailbox.bump_codec_epoch();
                            meta.codec_epoch = new_epoch;
                            meta.current_producer = req.producer;
                            meta.output_revision = req.output_revision;
                            *eos_input_queued = None;
                            *accepted_in_flight = false;
                            vsync_pacer.reset();
                            // Before the first picture the codec holds only its config data.
                            // A flush would queue that data a second time.
                            let flushed = meta.needs_flush;
                            let reset = if flushed { codec.flush() } else { Ok(()) };
                            match reset {
                                Ok(()) => {
                                    meta.needs_flush = false;
                                    meta.input.restart();
                                    if let Some(p5) = &mut meta.p5 {
                                        p5.frames = Default::default();
                                        p5.gpu.forget();
                                    }
                                    if let Some(trace) = &mut meta.trace {
                                        trace.flush();
                                        video_log(&format!("new producer flushed={flushed}"));
                                    }
                                    if flushed && !meta.has_seen_output {
                                        // Early CSD only before first output (C11).
                                        meta.csd_progress = if !meta.csd0.is_empty() {
                                            CsdProgress::Need0
                                        } else if !meta.csd1.is_empty() {
                                            CsdProgress::Need1
                                        } else {
                                            CsdProgress::Done
                                        };
                                    }
                                    // Do not blindly duplicate CSD after healthy flush with output.
                                    if req.control.cancelled(req.producer, req.seek_generation) {
                                        mailbox.set_transition_result(
                                            req.producer,
                                            Err(VideoError::Superseded),
                                        );
                                    } else {
                                        mailbox.set_transition_result(
                                            req.producer,
                                            Ok(VideoMode::Compressed),
                                        );
                                    }
                                }
                                Err(e) => {
                                    mailbox.set_async_error(
                                        req.producer,
                                        VideoError::Sink(SinkError::Fallback(format!(
                                            "flush: {e:?}"
                                        ))),
                                    );
                                    return SessionOutcome::Reconfigure;
                                }
                            }
                        } else {
                            if let Some(held) = held_output.take() {
                                let _ = codec.release_output_buffer(held.buffer, false);
                            }
                            return SessionOutcome::Reconfigure;
                        }
                    }
                    _ => {
                        if let Some(held) = held_output.take() {
                            let _ = codec.release_output_buffer(held.buffer, false);
                        }
                        return SessionOutcome::Reconfigure;
                    }
                }
            }
        }

        // Drain ready decoded frames and hand anything within 50 ms of VSYNC straight to
        // SurfaceFlinger's BLASTBufferQueue so hardware VSYNC latches cleanly and rpivid's
        // 4K output buffer pool never sits hostage in userspace.
        let mut next_release_wait: Option<Duration> = None;
        for _ in 0..4 {
            let mut dequeued_any = false;
            if held_output.is_none() && !paused_hold.blocks_output(playing, meta.current_producer.0)
            {
                if let Some(req) = &req_opt {
                    if !request_still_valid(
                        backend,
                        mailbox,
                        req,
                        meta.bound_surface_id,
                        meta.codec_epoch,
                    ) {
                        break;
                    }
                }
                match codec.dequeue_output_buffer(Duration::ZERO) {
                    Ok(DequeuedOutputBufferInfoResult::Buffer(out_buf)) => {
                        dequeued_any = true;
                        // Validate after native dequeue (C6).
                        if let Some(req) = &req_opt {
                            if req.producer != meta.current_producer
                                || !request_still_valid(backend, mailbox, req, meta.bound_surface_id, meta.codec_epoch)
                            {
                                let us = out_buf.info().presentation_time_us().max(0) as u64;
                                let _ = codec.release_output_buffer(out_buf, false);
                                meta.trace_output(Duration::from_micros(us), "cancelled", None);
                            } else {
                                meta.has_seen_output = true;
                                let info = *out_buf.info();
                                let flags = info.flags();
                                let size = info.size();
                                let pts_us = info.presentation_time_us().max(0) as u64;
                                let pts = Duration::from_micros(pts_us);
                                let eos = flags & BUFFER_FLAG_END_OF_STREAM != 0;
                                let due = pts >= present_from && (!eos || size > 0);
                                // A hidden picture is not ready: decoding goes on, also when paused.
                                let hidden = due
                                    && meta.p5.as_mut().is_some_and(|p5| p5.frames.hides(pts_us));
                                if hidden {
                                    refuse_lost_p5(meta, mailbox, false);
                                }

                                if eos {
                                    // Payload-bearing EOS: preserve final picture (C5).
                                    if due && !hidden {
                                        mailbox.publish_picture_ready(meta.current_producer, pts);
                                        held_output = Some(HeldOutput {
                                            buffer: out_buf,
                                            pts,
                                            producer: meta.current_producer,
                                            codec_epoch: meta.codec_epoch,
                                            eos: true,
                                        });
                                    } else {
                                        if let Err(e) = codec.release_output_buffer(out_buf, false) {
                                            mailbox.set_async_error(
                                                meta.current_producer,
                                                VideoError::Sink(SinkError::Fallback(format!(
                                                    "release eos: {e:?}"
                                                ))),
                                            );
                                        }
                                        finish_p5(meta, mailbox, backend, req_opt.as_ref());
                                        *accepted_in_flight = false;
                                        if mailbox.is_credit_free_and_empty()
                                            && held_output.is_none()
                                        {
                                            mailbox.confirm_eos(meta.current_producer);
                                        }
                                    }
                                } else if !due || hidden {
                                    meta.trace_output(pts, if hidden { "hidden" } else { "early" }, None);
                                    if let Some(p5) = &mut meta.p5 {
                                        p5.frames.take(pts_us);
                                    }
                                    if let Err(e) = codec.release_output_buffer(out_buf, false) {
                                        mailbox.set_async_error(
                                            meta.current_producer,
                                            VideoError::Sink(SinkError::Fallback(format!(
                                                "release early: {e:?}"
                                            ))),
                                        );
                                    }
                                } else {
                                    mailbox.publish_picture_ready(meta.current_producer, pts);
                                    held_output = Some(HeldOutput {
                                        buffer: out_buf,
                                        pts,
                                        producer: meta.current_producer,
                                        codec_epoch: meta.codec_epoch,
                                        eos: false,
                                    });
                                }
                            }
                        } else {
                            let _ = codec.release_output_buffer(out_buf, false);
                        }
                    }
                    Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => break,
                    Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                        meta.has_seen_output = true;
                        log_output_colour(&codec.output_format());
                        continue;
                    }
                    Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => continue,
                    Err(e) => {
                        mailbox.set_async_error(
                            meta.current_producer,
                            VideoError::Sink(SinkError::Fallback(format!(
                                "dequeue_output_buffer: {e:?}"
                            ))),
                        );
                        break;
                    }
                }
            }

            // Present or discard held output with validity checks (C6).
            if let Some(held) = &held_output {
                if !req_opt.as_ref().is_some_and(|req| {
                    req.producer == held.producer
                        && request_still_valid(backend, mailbox, req, meta.bound_surface_id, held.codec_epoch)
                }) {
                    let held_buf = held_output.take().unwrap();
                    meta.trace_output(held_buf.pts, "cancelled", None);
                    if let Err(error) = codec.release_output_buffer(held_buf.buffer, false) {
                        mailbox.set_async_error(meta.current_producer, VideoError::Sink(
                            SinkError::Fallback(format!("discard cancelled output: {error:?}")),
                        ));
                        return SessionOutcome::Reconfigure;
                    }
                    continue;
                }
                let pts = held.pts;
                let producer = held.producer;
                let is_eos = held.eos;
                let now = current_monotonic_ns();
                if !playing {
                    vsync_pacer.reset();
                    if !painted.claim_paused_render(meta.bound_surface_id.0, is_eos) {
                        break;
                    }
                    // A replacement surface has no picture yet, and the paused
                    // clock never reaches this frame: show it now, not black until Play.
                    // Until Play, take no more output, as if this frame were still held.
                    paused_hold.rendered(producer.0);
                    let held_buf = held_output.take().unwrap();
                    meta.trace_output(pts, "paused", None);
                    if let Err(e) = show_at(codec, meta, held_buf.buffer, pts, now) {
                        release_failed(mailbox, req_opt.as_ref(), producer, format!("release paused frame: {e}"));
                    }
                    break;
                }
                let Some(target) = clock.monotonic_ns_at(pts) else {
                    break;
                };
                // Clock mapping is an external call. Cancellation/retirement
                // can become visible while it is running.
                if !req_opt.as_ref().is_some_and(|req| {
                    request_still_valid(backend, mailbox, req, meta.bound_surface_id, meta.codec_epoch)
                }) {
                    let held_buf = held_output.take().unwrap();
                    meta.trace_output(pts, "cancelled", None);
                    if let Err(error) = codec.release_output_buffer(held_buf.buffer, false) {
                        mailbox.set_async_error(producer, VideoError::Sink(
                            SinkError::Fallback(format!("discard cancelled output: {error:?}")),
                        ));
                        return SessionOutcome::Reconfigure;
                    }
                    continue;
                }
                let vsync = backend.display_vsync();
                let lead_ns = release_lead_ns(vsync);
                let decision = release(target, now, lead_ns);
                if decision == Release::Late {
                    let held_buf = held_output.take().unwrap();
                    if let Some(req) = &req_opt {
                        req.control.frame_dropped();
                    }
                    meta.trace_output(pts, "late", Some(target - now));
                    if let Some(p5) = &mut meta.p5 {
                        p5.frames.take(pts.as_micros() as u64);
                    }
                    if let Err(e) = codec.release_output_buffer(held_buf.buffer, false) {
                        release_failed(mailbox, req_opt.as_ref(), producer, format!("release buffer: {e:?}"));
                    }
                    if is_eos {
                        finish_p5(meta, mailbox, backend, req_opt.as_ref());
                        *accepted_in_flight = false;
                        if mailbox.is_credit_free_and_empty() {
                            mailbox.confirm_eos(producer);
                        }
                    }
                } else if decision == Release::Show {
                    let held_buf = held_output.take().unwrap();
                    let present_ns = vsync_pacer.adjust(target, vsync);
                    meta.trace_output(pts, "show", Some(target - now));
                    match show_at(codec, meta, held_buf.buffer, pts, present_ns) {
                        Ok(()) => painted.record(meta.bound_surface_id.0),
                        Err(e) => {
                            release_failed(mailbox, req_opt.as_ref(), producer, format!("release buffer at time: {e}"));
                        }
                    }
                    if is_eos {
                        finish_p5(meta, mailbox, backend, req_opt.as_ref());
                        *accepted_in_flight = false;
                        if mailbox.is_credit_free_and_empty() {
                            mailbox.confirm_eos(producer);
                        }
                    }
                } else {
                    let wait_ns = ((target - (lead_ns - 6_000_000)).max(now + 1_000_000) - now) as u64;
                    next_release_wait = Some(Duration::from_nanos(wait_ns).min(Duration::from_millis(8)));
                    break;
                }
            } else if !dequeued_any {
                break;
            }
        }

        let mut csd_ready = true;
        match try_drain_csd(codec, meta) {
            Ok(ready) => csd_ready = ready,
            Err(err) => {
                mailbox.set_async_error(meta.current_producer, err);
                csd_ready = false;
            }
        }

        if csd_ready {
            // Snapshot under a short lock; never hold mailbox.state across take/native (C6/C8).
            let pending = {
                let state = mailbox.state.lock();
                state
                    .input
                    .as_ref()
                    .map(|i| (i.producer(), matches!(i, MailboxInput::Packet { .. })))
            };
            if let Some((producer, is_packet)) = pending {
                let stale = producer != meta.current_producer
                    || !is_packet
                    || req_opt.as_ref().is_some_and(|req| {
                        req.control.cancelled(producer, req.seek_generation)
                            || req.output_revision != backend.video_output().revision
                    });
                if stale {
                    if let Some(held) = mailbox.take_input_for_owner() {
                        mailbox.discard_owner_input(held);
                    }
                } else if let Some(req) = &req_opt {
                    let last = eos_requested == Some(producer);
                    if queue_picture(codec, meta, backend, mailbox, req, last) {
                        *accepted_in_flight = true;
                        if last {
                            *eos_input_queued = Some((producer, meta.codec_epoch));
                        }
                    }
                }
            }
        }

        // Exactly one empty EOS after all admitted input drained (C5).
        if let Some(eos_prod) = eos_requested {
            if meta.current_producer == eos_prod
                && mailbox.is_credit_free_and_empty()
                && *eos_input_queued != Some((eos_prod, meta.codec_epoch))
            {
                match codec.dequeue_input_buffer(Duration::ZERO) {
                    Ok(DequeuedInputBufferResult::Buffer(in_buf)) => {
                        meta.needs_flush = true;
                        match codec.queue_input_buffer(
                            in_buf,
                            0,
                            0,
                            0,
                            BUFFER_FLAG_END_OF_STREAM,
                        ) {
                            Ok(()) => {
                                *eos_input_queued = Some((eos_prod, meta.codec_epoch));
                                *accepted_in_flight = true;
                            }
                            Err(e) => {
                                mailbox.set_async_error(
                                    eos_prod,
                                    VideoError::Sink(SinkError::Fallback(format!(
                                        "queue EOS: {e:?}"
                                    ))),
                                );
                            }
                        }
                    }
                    Ok(DequeuedInputBufferResult::TryAgainLater) => {}
                    Err(e) => {
                        mailbox.set_async_error(
                            eos_prod,
                            VideoError::Sink(SinkError::Fallback(format!(
                                "dequeue for EOS: {e:?}"
                            ))),
                        );
                    }
                }
            }
        }

        // Finish only after output-side EOS handled and accepted input credit free (C5).
        // `accepted_in_flight` is cleared when an EOS output buffer is fully released.
        if let Some(eos_prod) = eos_requested {
            if meta.current_producer == eos_prod
                && *eos_input_queued == Some((eos_prod, meta.codec_epoch))
                && !*accepted_in_flight
                && held_output.is_none()
                && mailbox.is_credit_free_and_empty()
            {
                mailbox.confirm_eos(eos_prod);
            }
        }

        let wait_timeout = if mailbox.has_pending_input()
            || meta.p5.as_ref().is_some_and(|p5| p5.gpu.waiting())
        {
            Duration::from_millis(1)
        } else if let Some(wait) = next_release_wait {
            wait
        } else if held_output.is_some() || playing {
            Duration::from_millis(3)
        } else {
            Duration::from_millis(10)
        };
        mailbox.wait_owner(wait_timeout);
    }
}

/// Releases a picture to be shown at `present_ns`.
fn show_at(
    codec: &MediaCodec,
    meta: &mut CodecMeta,
    buffer: OutputBuffer<'_>,
    pts: Duration,
    mut present_ns: i64,
) -> Result<(), String> {
    if let Some(p5) = &mut meta.p5 {
        let Some(params) = p5.frames.take(pts.as_micros() as u64) else {
            // Its colours are not known.
            return codec
                .release_output_buffer(buffer, false)
                .map_err(|e| format!("{e:?}"));
        };
        present_ns = p5.gpu.expect(present_ns, params);
    }
    codec
        .release_output_buffer_at_time(buffer, present_ns)
        .map_err(|e| format!("{e:?}"))
}

/// Reports a picture that the codec could not release.
fn release_failed(mailbox: &VideoMailbox, req: Option<&VideoRequest>, producer: ProducerId, why: String) {
    let profile5 = req.is_some_and(|req| {
        matches!(&req.target, VideoTarget::Compressed { params, .. } if crate::headers::codec::is_dovi_profile5(params))
    });
    if profile5 {
        video_log(&format!("dv profile=5: {why}; refused"));
    }
    mailbox.set_async_error(producer, failed_release(profile5, why));
}

/// Refuses a Profile 5 video. Not a fallback: that waits for the next keyframe, and an old picture stays on screen
/// until then.
fn refuse_p5(meta: &CodecMeta, mailbox: &VideoMailbox, why: &str) {
    video_log(&format!("dv profile=5: {why}; refused"));
    mailbox.set_async_error(meta.current_producer, VideoError::Unsupported);
}

/// Refuses the video when the colours of its Profile 5 pictures are lost.
fn refuse_lost_p5(meta: &CodecMeta, mailbox: &VideoMailbox, ended: bool) {
    if meta.p5.as_ref().is_some_and(|p5| p5.frames.colour_lost(ended)) {
        refuse_p5(meta, mailbox, "the stream's colour data cannot be used");
    }
}

/// Puts the last Profile 5 pictures on screen before the end of the stream is reported.
fn finish_p5(
    meta: &mut CodecMeta,
    mailbox: &VideoMailbox,
    backend: &BackendView,
    req: Option<&VideoRequest>,
) {
    refuse_lost_p5(meta, mailbox, true);
    let (surface, epoch) = (meta.bound_surface_id, meta.codec_epoch);
    let current =
        || req.is_some_and(|req| request_still_valid(backend, mailbox, req, surface, epoch));
    if let Some(p5) = &mut meta.p5
        && let Err(e) = p5.gpu.finish(&current)
    {
        refuse_p5(meta, mailbox, &e);
    }
}

/// Queues the mailbox packet as one input buffer when the codec has a free
/// one. True when the codec took it. `last` also marks end of stream (C5).
fn queue_picture(
    codec: &MediaCodec,
    meta: &mut CodecMeta,
    backend: &BackendView,
    mailbox: &VideoMailbox,
    req: &VideoRequest,
    last: bool,
) -> bool {
    let fail = |message: String| {
        mailbox.set_async_error(
            req.producer,
            VideoError::Sink(SinkError::Fallback(message)),
        );
    };
    let mut in_buf = match codec.dequeue_input_buffer(Duration::ZERO) {
        Ok(DequeuedInputBufferResult::Buffer(buf)) => buf,
        Ok(DequeuedInputBufferResult::TryAgainLater) => return false,
        Err(e) => {
            fail(format!("dequeue_input_buffer: {e:?}"));
            return false;
        }
    };
    // From here the codec needs a flush before other input, queued or not.
    meta.needs_flush = true;
    let Some(held) = mailbox.take_input_for_owner() else {
        return false;
    };
    if !request_still_valid(backend, mailbox, req, meta.bound_surface_id, meta.codec_epoch) {
        mailbox.discard_owner_input(held);
        return false;
    }
    let MailboxInput::Packet { packet, pts, random_access, .. } = held.input else {
        mailbox.release_input_credit();
        return false;
    };

    let plan = meta.input_plan();
    let data = meta.input.prepare(plan, &packet.data);
    let raw_dest = in_buf.buffer_mut();
    if raw_dest.len() < data.len() {
        fail("input buffer capacity too small".into());
        mailbox.release_input_credit();
        return false;
    }
    let hdr_codec = match meta.mime.as_str() {
        "video/hevc" | "video/dolby-vision" => Some("hevc"),
        "video/avc" => Some("avc"),
        "video/av01" => Some("av1"),
        _ => None,
    };
    if let Some(cid) = hdr_codec
        && !meta.has_hdr_static_info
    {
        let (mdcv, clli) = crate::headers::codec::extract_hdr_static_metadata(
            cid,
            &data,
            crate::headers::codec::Framing::AnnexB,
        );
        if let Some(static_info) = build_cta861_hdr_static_info(mdcv, clli) {
            let mut hdr_params = MediaFormat::new();
            hdr_params.set_buffer("hdr-static-info", &static_info);
            let _ = codec.set_parameters(hdr_params);
            meta.has_hdr_static_info = true;
            backend.set_video_hdr(true);
        }
    }
    write_bytes_to_uninit(raw_dest, &data);
    let mut flags = if random_access { BUFFER_FLAG_KEY_FRAME } else { 0 };
    if last {
        flags |= BUFFER_FLAG_END_OF_STREAM;
    }
    let us = meta.input.stamp(pts);
    let framing = meta.input_plan().framing;
    if let Some(p5) = &mut meta.p5 {
        p5.frames.queue(&packet.data, framing, us);
    }
    let queued = codec.queue_input_buffer(in_buf, 0, data.len(), us, flags);
    if let Some(trace) = &mut meta.trace {
        let hevc = hdr_codec == Some("hevc");
        let reply = queued.as_ref().map_or_else(|e| format!("{e:?}"), |()| "ok".into());
        let mut line = trace.input(us, packet.data.len(), &data, flags, hevc, &reply);
        if meta.input.repeated_rpu() {
            line.push_str(" rpu=repeat");
        }
        video_log(&line);
    }
    if let Err(e) = &queued {
        fail(format!("queue_input_buffer: {e:?}"));
    }
    drop(data);
    mailbox.release_input_credit();
    queued.is_ok()
}

fn session_can_reuse(
    meta: &CodecMeta,
    params: &CodecParameters,
    current_revision: u64,
    current_surface_id: Option<SurfaceId>,
    prefer_software: bool,
) -> bool {
    let mime = match codec_id_to_mime(&params.codec_id.0) {
        Some(m) => m,
        None => return false,
    };
    let mime_matches = meta.mime == mime
        || (meta.mime == "video/dolby-vision" && mime == "video/hevc");
    if !mime_matches {
        return false;
    }
    if meta.mime == "video/hevc"
        && meta.p5.is_some() != crate::headers::codec::is_dovi_profile5(params)
    {
        return false;
    }
    if !crate::headers::codec::codec_fits_dovi_record(meta.dovi_record.as_deref(), params) {
        return false;
    }
    if meta.output_revision != current_revision {
        return false;
    }
    if Some(meta.bound_surface_id) != current_surface_id {
        return false;
    }
    if params.width.unwrap_or(0) != meta.width || params.height.unwrap_or(0) != meta.height {
        return false;
    }
    if meta.prefer_software != prefer_software {
        return false;
    }
    let (new_csd0, new_csd1, new_nls, new_annex_b) = extract_csd(mime, &params.extradata);
    meta.csd0 == new_csd0
        && meta.csd1 == new_csd1
        && meta.nal_length_size == new_nls
        && meta.packets_are_annex_b == new_annex_b
}

/// Stop/delete codec and drop window BEFORE healthy lease release (C2).
///
/// A codec being thrown away is not a playback failure. Some decoders answer
/// `ErrorUnknown` from `stop()` once they have erred or been stopped elsewhere;
/// measured on LineageOS Android TV (Pi 4), turning that into a fatal sink
/// error killed a playback that had already given the codec up.
fn teardown_codec_resources(
    session: Option<CodecSession>,
    window: &mut Option<NativeWindow>,
    lease: &mut Option<SurfaceBindingLease>,
) -> Result<(), String> {
    // MediaCodec Drop may panic; catch via owner catch_unwind at pool level.
    crate::android_video::teardown::give_back(session, window, lease, None);
    Ok(())
}

/// The last teardown of an owner. A refused video leaves a black window, unless the surface is no longer the one
/// on screen or another decoder has it.
fn retire_output(
    mailbox: &VideoMailbox,
    backend: &BackendView,
    session: Option<CodecSession>,
    window: &mut Option<NativeWindow>,
    lease: &mut Option<SurfaceBindingLease>,
) -> Result<(), String> {
    if !mailbox.state.lock().refused {
        return teardown_codec_resources(session, window, lease);
    }
    let software = session.is_none() && window.is_some();
    // A decoder that could not open has given the surface back, with the picture of the one before it.
    if lease.is_none()
        && let Some(binding) = backend.video_surface_binding()
        && let Ok(taken) = binding.try_acquire_lease()
    {
        match backend.import_window_for_lease(&taken) {
            Ok(imported) => {
                *window = Some(imported);
                *lease = Some(taken);
            }
            Err(_) => taken.release_healthy(),
        }
    }
    let on_screen = !backend.is_suspended()
        && lease.as_ref().is_some_and(|lease| backend.current_surface_id() == Some(lease.binding_id()));
    let blacken = |window: &NativeWindow| blacken_window(window, software);
    let blacken: Option<&dyn Fn(&NativeWindow)> = if on_screen { Some(&blacken) } else { None };
    crate::android_video::teardown::give_back(session, window, lease, blacken);
    Ok(())
}

/// Attempts an in-place `AMediaCodec_setOutputSurface` (Android API 23+) swap
/// so an active hardware/platform decoder survives a PiP/window surface swap
/// without codec teardown and reallocation.
///
/// On any failure (retired surface, lease contention, or OEM codec rejection),
/// the candidate lease is released cleanly and `false` is returned so the
/// caller falls back to full teardown + fresh codec configuration.
fn try_rebind_codec_output_surface(
    session: &mut CodecSession,
    backend: &BackendView,
    mailbox: &VideoMailbox,
    frame_rate_mode: FrameRateMode,
    current_window: &mut Option<NativeWindow>,
    active_lease: &mut Option<SurfaceBindingLease>,
    current_binding: &mut Option<Arc<SurfaceBinding>>,
) -> bool {
    if backend.is_suspended() {
        return false;
    }
    let Some(new_binding) = backend.video_surface_binding() else {
        return false;
    };
    if new_binding.id() == session.meta.bound_surface_id || new_binding.is_retiring() {
        return false;
    }
    let Ok(new_lease) = new_binding.try_acquire_lease() else {
        return false;
    };
    let Ok(new_window) = backend.import_window_for_lease(&new_lease) else {
        new_lease.release_healthy();
        return false;
    };
    let out = backend.video_output();
    if backend.is_suspended()
        || !out.available
        || backend.current_surface_id() != Some(new_binding.id())
    {
        drop(new_window);
        new_lease.release_healthy();
        return false;
    }
    if frame_rate_mode != FrameRateMode::Off
        && let Some(fps) = session.meta.nominal_fps
    {
        super::surface::set_window_frame_rate(
            &new_window,
            fps,
            frame_rate_mode == FrameRateMode::Seamless,
        );
    }
    let moved = match &mut session.meta.p5 {
        Some(p5) => p5.gpu.set_window(&new_window),
        None => session
            .codec
            .set_output_surface(&new_window)
            .map_err(|e| format!("{e:?}")),
    };
    match moved {
        Ok(()) => {
            drop(current_window.take());
            if let Some(old_lease) = active_lease.take() {
                old_lease.release_healthy();
            }
            *current_window = Some(new_window);
            *active_lease = Some(new_lease);
            *current_binding = Some(new_binding.clone());
            session.meta.bound_surface_id = new_binding.id();
            session.meta.output_revision = out.revision;
            session.meta.codec_epoch = mailbox.bump_codec_epoch();
            true
        }
        Err(e) => {
            video_log(&format!(
                "set_output_surface failed ({e}); falling back to codec reconfigure"
            ));
            drop(new_window);
            new_lease.release_healthy();
            false
        }
    }
}

fn run_video_owner(
    mailbox: Arc<VideoMailbox>,
    backend: BackendView,
    clock: Arc<dyn Clock>,
    frame_rate_mode: FrameRateMode,
) -> Result<(), String> {
    let mut active_codec: Option<CodecSession> = None;
    let mut active_lease: Option<SurfaceBindingLease> = None;
    let mut current_window: Option<NativeWindow> = None;
    let mut current_binding: Option<Arc<SurfaceBinding>> = None;
    let mut sw_frame_info: Option<(PixelFormat, u32, u32)> = None;
    let mut applied_request_key: Option<RequestKey> = None;
    let mut eos_input_queued: Option<(ProducerId, u64)> = None;
    let mut accepted_in_flight = false;
    let mut applied_sw_geometry: Option<(u32, u32, i32, i32)> = None;
    let mut sw_stream: Option<(Arc<CodecParameters>, ColorSignal)> = None;
    let mut sw_surfaces = SwSurfaceState::default();
    // Persists across codec sessions so a replacement surface is recognised.
    let mut painted = PaintedSurface::default();
    // The last preview the software path posted, for the log: its frame epoch
    // and its time.
    let mut preview_on_screen: Option<(u64, Duration)> = None;

    loop {
        if mailbox.state.lock().retire_requested {
            retire_output(&mailbox, &backend, active_codec.take(), &mut current_window, &mut active_lease)?;
            drop(current_binding.take());
            return Ok(());
        }

        // Software owners must release a revoked window even with no more input.
        if active_codec.is_none()
            && current_binding.as_ref().is_some_and(|binding| {
                binding.is_retiring()
                    || backend.current_surface_id() != Some(binding.id())
                    || backend.is_suspended()
                    || applied_request_key.as_ref().is_some_and(|key| {
                        key.output_revision != backend.video_output().revision
                    })
            })
        {
            teardown_codec_resources(None, &mut current_window, &mut active_lease)?;
            drop(current_binding.take());
            sw_frame_info = None;
            applied_sw_geometry = None;
            sw_surfaces = SwSurfaceState::default();
            if let Some(key) = applied_request_key.take() {
                mailbox.set_transition_result(
                    key.producer,
                    Err(VideoError::Sink(SinkError::Unavailable)),
                );
            }
        }

        if let Some(session) = &mut active_codec {
            match run_codec_session(
                session,
                &backend,
                &mailbox,
                &clock,
                &mut eos_input_queued,
                &mut accepted_in_flight,
                &mut painted,
            ) {
                SessionOutcome::Retire => {
                    retire_output(&mailbox, &backend, active_codec.take(), &mut current_window, &mut active_lease)?;
                    drop(current_binding.take());
                    return Ok(());
                }
                SessionOutcome::SurfaceChanged => {
                    if try_rebind_codec_output_surface(
                        session,
                        &backend,
                        &mailbox,
                        frame_rate_mode,
                        &mut current_window,
                        &mut active_lease,
                        &mut current_binding,
                    ) {
                        eos_input_queued = None;
                        accepted_in_flight = false;
                        continue;
                    }
                    teardown_codec_resources(active_codec.take(), &mut current_window, &mut active_lease)?;
                    drop(current_binding.take());
                    sw_frame_info = None;
                    applied_sw_geometry = None;
                    sw_surfaces = SwSurfaceState::default();
                    applied_request_key = None;
                    eos_input_queued = None;
                    accepted_in_flight = false;
                    continue;
                }
                SessionOutcome::Reconfigure | SessionOutcome::SurfaceLost => {
                    if let Err(e) = teardown_codec_resources(active_codec.take(), &mut current_window, &mut active_lease) {
                        // Quarantine already applied inside on stop failure.
                        return Err(e);
                    }
                    drop(current_binding.take());
                    sw_frame_info = None;
                    applied_sw_geometry = None;
                    sw_surfaces = SwSurfaceState::default();
                    applied_request_key = None;
                    eos_input_queued = None;
                    accepted_in_flight = false;
                    continue;
                }
            }
        }

        let (req_opt, retire_req, eos_requested) = {
            let state = mailbox.state.lock();
            (
                state.current_request.clone(),
                state.retire_requested,
                state.eos_requested,
            )
        };

        if retire_req {
            retire_output(&mailbox, &backend, None, &mut current_window, &mut active_lease)?;
            drop(current_binding.take());
            return Ok(());
        }

        if let Some(req) = &req_opt {
            let mode = request_mode_key(&req.target);
            let key = RequestKey {
                producer: req.producer,
                seek_generation: req.seek_generation,
                output_revision: req.output_revision,
                mode,
            };

            let needs_transition = match &applied_request_key {
                Some(applied) => applied != &key,
                None => true,
            };

            let finishing_predecessor = sw_frame_info.is_some()
                && matches!(req.target, VideoTarget::Frames { reset: false, .. })
                && applied_request_key.as_ref().is_some_and(|old| {
                    old.seek_generation == req.seek_generation
                        && old.output_revision == req.output_revision
                })
                && !mailbox.is_credit_free_and_empty();
            if needs_transition && !finishing_predecessor {
                if let Some(error) = pending_transition_error(req) {
                    mailbox.set_transition_result(req.producer, Err(error));
                    applied_request_key = Some(key);
                } else {
                    match &req.target {
                        VideoTarget::Compressed { params, .. } => {
                            // Retire software resources before replacement acquisition (C10).
                            if sw_frame_info.is_some() || current_window.is_some() {
                                if let Err(e) = teardown_codec_resources(None, &mut current_window, &mut active_lease) {
                                    mailbox.set_transition_result(
                                        req.producer,
                                        Err(VideoError::Sink(SinkError::Fatal(e))),
                                    );
                                    applied_request_key = Some(key);
                                    continue;
                                }
                                drop(current_binding.take());
                                sw_frame_info = None;
                                applied_sw_geometry = None;
                                sw_surfaces = SwSurfaceState::default();
                            }

                            let surface_binding = backend.video_surface_binding();
                            if let Some(binding) = surface_binding {
                                match binding.try_acquire_lease() {
                                    Ok(lease) => {
                                        match backend.import_window_for_lease(&lease) {
                                            Ok(window) => {
                                                if req.control.cancelled(
                                                    req.producer,
                                                    req.seek_generation,
                                                ) {
                                                    drop(window);
                                                    lease.release_healthy();
                                                    mailbox.set_transition_result(
                                                        req.producer,
                                                        Err(VideoError::Superseded),
                                                    );
                                                    applied_request_key = Some(key);
                                                    continue;
                                                }
                                                let epoch = mailbox.bump_codec_epoch();
                                                let prefer_software = mailbox.prefer_software();
                                                match configure_and_start_codec(
                                                    params,
                                                    &backend,
                                                    &window,
                                                    req,
                                                    binding.id(),
                                                    req.output_revision,
                                                    prefer_software,
                                                    frame_rate_mode,
                                                    epoch,
                                                ) {
                                                    Ok(session) => {
                                                        // Recheck after start before publication (C6).
                                                        let admission_error = pending_transition_error(req).or_else(|| {
                                                            (backend.current_surface_id() != Some(binding.id())
                                                                || backend.video_output().revision != req.output_revision
                                                                || backend.is_suspended())
                                                                .then_some(VideoError::Superseded)
                                                        });
                                                        if let Some(error) = admission_error {
                                                            let mut w = Some(window);
                                                            let mut l = Some(lease);
                                                            teardown_codec_resources(Some(session), &mut w, &mut l)?;
                                                            mailbox.set_transition_result(
                                                                req.producer,
                                                                Err(error),
                                                            );
                                                        } else {
                                                            active_lease = Some(lease);
                                                            current_binding = Some(binding.clone());
                                                            current_window = Some(window);
                                                            active_codec = Some(session);
                                                            mailbox.set_transition_result(
                                                                req.producer,
                                                                Ok(VideoMode::Compressed),
                                                            );
                                                            applied_request_key = Some(key);
                                                            continue;
                                                        }
                                                    }
                                                    Err(err) => {
                                                        drop(window);
                                                        lease.release_healthy();
                                                        mailbox.set_transition_result(
                                                            req.producer,
                                                            Err(err),
                                                        );
                                                    }
                                                }
                                                applied_request_key = Some(key);
                                            }
                                            Err(_) => {
                                                lease.release_healthy();
                                                mailbox.set_transition_result(
                                                    req.producer,
                                                    Err(VideoError::Sink(SinkError::Unavailable)),
                                                );
                                                applied_request_key = Some(key);
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        mailbox.set_transition_result(
                                            req.producer,
                                            Err(VideoError::Sink(SinkError::Unavailable)),
                                        );
                                        applied_request_key = Some(key);
                                    }
                                }
                            } else {
                                mailbox.set_transition_result(
                                    req.producer,
                                    Err(VideoError::Sink(SinkError::Unavailable)),
                                );
                                applied_request_key = Some(key);
                            }
                        }
                        VideoTarget::Frames {
                            params, reset, ..
                        } => {
                            let new_info = (
                                params.pixel_format.unwrap_or(PixelFormat::Yuv420P),
                                params.width.unwrap_or(0),
                                params.height.unwrap_or(0),
                            );

                            if *reset {
                                // reset=true: full reopen after quiescing prior software work.
                                if active_lease.is_some() || current_window.is_some() {
                                    if let Err(e) = teardown_codec_resources(None, &mut current_window, &mut active_lease) {
                                        mailbox.set_transition_result(
                                            req.producer,
                                            Err(VideoError::Sink(SinkError::Fatal(e))),
                                        );
                                        applied_request_key = Some(key);
                                        continue;
                                    }
                                    drop(current_binding.take());
                                    applied_sw_geometry = None;
                                    sw_surfaces = SwSurfaceState::default();
                                }
                            }
                            sw_frame_info = Some(new_info);

                            if current_window.is_none() {
                                let surface_binding = backend.video_surface_binding();
                                if let Some(binding) = surface_binding {
                                    match binding.try_acquire_lease() {
                                        Ok(lease) => match backend.import_window_for_lease(&lease)
                                        {
                                            Ok(window) => {
                                                let admission_error = pending_transition_error(req).or_else(|| {
                                                    (backend.current_surface_id() != Some(binding.id())
                                                        || backend.video_output().revision != req.output_revision
                                                        || backend.is_suspended())
                                                        .then_some(VideoError::Superseded)
                                                });
                                                if let Some(error) = admission_error {
                                                    drop(window);
                                                    lease.release_healthy();
                                                    mailbox.set_transition_result(
                                                        req.producer,
                                                        Err(error),
                                                    );
                                                } else {
                                                    if frame_rate_mode != FrameRateMode::Off {
                                                        if let Some(fps) = resolve_nominal_fps(params) {
                                                            super::surface::set_window_frame_rate(&window, fps, frame_rate_mode == FrameRateMode::Seamless);
                                                        }
                                                    }
                                                    active_lease = Some(lease);
                                                    current_binding = Some(binding.clone());
                                                    current_window = Some(window);
                                                    applied_sw_geometry = None;
                                                    sw_surfaces = SwSurfaceState::default();
                                                    mailbox.bump_codec_epoch();
                                                    mailbox.set_transition_result(
                                                        req.producer,
                                                        Ok(VideoMode::Frames),
                                                    );
                                                }
                                            }
                                            Err(_) => {
                                                lease.release_healthy();
                                                mailbox.set_transition_result(
                                                    req.producer,
                                                    Err(VideoError::Sink(SinkError::Unavailable)),
                                                );
                                            }
                                        },
                                        Err(_) => {
                                            mailbox.set_transition_result(
                                                req.producer,
                                                Err(VideoError::Sink(SinkError::Unavailable)),
                                            );
                                        }
                                    }
                                } else {
                                    mailbox.set_transition_result(
                                        req.producer,
                                        Err(VideoError::Sink(SinkError::Unavailable)),
                                    );
                                }
                            } else if active_lease.is_some() && current_window.is_some() {
                                let admission_error = pending_transition_error(req).or_else(|| {
                                    (backend.current_surface_id() != current_binding.as_ref().map(|binding| binding.id())
                                        || backend.video_output().revision != req.output_revision
                                        || backend.is_suspended())
                                        .then_some(VideoError::Superseded)
                                });
                                mailbox.set_transition_result(
                                    req.producer,
                                    admission_error.map_or(Ok(VideoMode::Frames), Err),
                                );
                            } else {
                                mailbox.set_transition_result(
                                    req.producer,
                                    Err(VideoError::Sink(SinkError::Unavailable)),
                                );
                            }
                            applied_request_key = Some(key);
                        }
                        VideoTarget::Retired => {
                            applied_request_key = Some(key);
                        }
                    }
                }
            }
        }

        // Software frame path.
        if active_codec.is_none() && sw_frame_info.is_some() {
            if let Some(window) = current_window.as_ref() {
                // The preview of a seek shows at once. It holds no input
                // credit and it reports nothing.
                if let Some(preview) = mailbox.take_preview_for_owner(&backend) {
                    let VideoTarget::Frames { params, ready, .. } = &preview.request.target else {
                        unreachable!("preview admission requires Frames");
                    };
                    // What a preview learns about the surface is not kept.
                    let mut surfaces = sw_surfaces;
                    let post = post_sw_frame(
                        window,
                        &preview.frame,
                        params,
                        &mut sw_stream,
                        &mut surfaces,
                        &mut applied_sw_geometry,
                        &mut || mailbox.preview_shows(&preview, &backend),
                    );
                    let seek = preview.request.seek_generation;
                    let pts_ms = preview.pts.as_millis();
                    if matches!(post, SwPost::Shown { .. }) {
                        video_log(&format!("preview shown pts_ms={pts_ms} seek={seek}"));
                        preview_on_screen = Some((preview.frame_epoch, preview.pts));
                    } else {
                        video_log(&format!("preview not shown pts_ms={pts_ms} seek={seek}: {post:?}"));
                    }
                    settle_sw_picture(
                        SwPicture::Preview.report(post, surfaces),
                        preview.pts,
                        preview.request.producer,
                        ready,
                        &mut sw_surfaces,
                        &backend,
                        &mailbox,
                    );
                }
                if sw_frame_info.is_some() {
                    let has_frame = {
                        let state = mailbox.state.lock();
                        matches!(state.input, Some(MailboxInput::Frame { .. }))
                    };
                    if has_frame {
                        if let Some(held) = mailbox.take_input_for_owner() {
                            let (frame, pts, producer, accepted, frame_epoch, prepared) = match held.input {
                                MailboxInput::Frame {
                                    frame,
                                    pts,
                                    producer,
                                    request,
                                    frame_epoch,
                                    prepared,
                                } => (frame, pts, producer, request, frame_epoch, prepared),
                                other => {
                                    mailbox.discard_owner_input(OwnerHeldInput { input: other });
                                    continue;
                                }
                            };
                            let (sw_params, ready) = match &accepted.target {
                                VideoTarget::Frames { params, ready, .. } => (params, ready),
                                _ => unreachable!("frame admission requires Frames"),
                            };
                            let req_ok = mailbox.await_frame_policy(&accepted, frame_epoch, &backend);
                            if !req_ok {
                                mailbox.release_input_credit();
                            } else {
                                // A late frame may already have been rejected while it was queued.
                                // Do not spend conversion time delaying the next useful picture.
                                let discarded = prepared.is_some_and(|token| {
                                    let state = mailbox.state.lock();
                                    state.preparation.as_ref().is_some_and(|slot| {
                                        slot.producer == producer
                                            && slot.token == token
                                            && slot.decision == Some(FrameDecision::Discard)
                                    })
                                });
                                if discarded {
                                    mailbox.release_input_credit();
                                    continue;
                                }
                                let mut surfaces = sw_surfaces;
                                let post = post_sw_frame(
                                    window,
                                    &frame,
                                    sw_params,
                                    &mut sw_stream,
                                    &mut surfaces,
                                    &mut applied_sw_geometry,
                                    &mut || match prepared {
                                        Some(token) => {
                                            mailbox.await_frame_decision(
                                                token,
                                                producer,
                                                &accepted,
                                                frame_epoch,
                                                &backend,
                                            ) == DecisionResult::Present
                                        }
                                        None => mailbox.await_frame_policy(&accepted, frame_epoch, &backend),
                                    },
                                );
                                let replaced = if matches!(post, SwPost::Shown { .. }) {
                                    preview_on_screen.take().filter(|(epoch, _)| *epoch == frame_epoch)
                                } else {
                                    None
                                };
                                if let Some((_, preview_pts)) = replaced {
                                    video_log(&format!(
                                        "preview pts_ms={} replaced by picture pts_ms={} seek={}",
                                        preview_pts.as_millis(),
                                        pts.as_millis(),
                                        accepted.seek_generation,
                                    ));
                                }
                                settle_sw_picture(
                                    SwPicture::Played.report(post, surfaces),
                                    pts,
                                    producer,
                                    ready,
                                    &mut sw_surfaces,
                                    &backend,
                                    &mailbox,
                                );
                                continue;
                            }
                        }
                    }
                }
            }
            if let Some(eos_prod) = eos_requested {
                if mailbox.is_credit_free_and_empty() {
                    mailbox.confirm_eos(eos_prod);
                }
            }
        }

        let wait_timeout = if mailbox.has_pending_input() {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(10)
        };
        mailbox.wait_owner(wait_timeout);
    }
}

/// Packs one software frame and posts it to `window`: as P010, as YV12 or as
/// RGBA, by what the frame and the surface allow. `go` is asked just before
/// a buffer is locked, and false withholds the frame. `surfaces` and
/// `applied` take what the window accepted and refused on the way.
fn post_sw_frame(
    window: &NativeWindow,
    frame: &VideoFrame,
    sw_params: &Arc<CodecParameters>,
    sw_stream: &mut Option<(Arc<CodecParameters>, ColorSignal)>,
    surfaces: &mut SwSurfaceState,
    applied: &mut SwApplied,
    go: &mut dyn FnMut() -> bool,
) -> SwPost {
    let src_fmt = sw_params.pixel_format.unwrap_or(PixelFormat::Yuv420P);
    let (w, h) = (sw_params.width.unwrap_or(0), sw_params.height.unwrap_or(0));
    if w == 0 || h == 0 {
        return SwPost::Dropped;
    }
    let stream_signal = match &*sw_stream {
        Some((params, signal)) if Arc::ptr_eq(params, sw_params) => *signal,
        _ => {
            let signal = crate::android_hdr::stream_color_signal(sw_params);
            *sw_stream = Some((Arc::clone(sw_params), signal));
            signal
        }
    };
    let color = crate::android_hdr::sw_color(sw_params, stream_signal, frame, src_fmt, w, h);
    let (yv12_ds, rgba_cs, full_range) = (sw_data_space(&color), color.rgba, color.full_range);
    let mut decision_checked = false;
    let p010_bits = match src_fmt {
        PixelFormat::Yuv420P10Le => Some(10u32),
        PixelFormat::Yuv420P12Le => Some(12),
        PixelFormat::Yuv420P16Le => Some(16),
        _ => None,
    };
    let shape = SwFrameShape {
        p010: p010_bits.is_some() && frame.planes.len() >= 3 && (w & 1) == 0 && (h & 1) == 0,
        yv12: src_fmt == PixelFormat::Yuv420P
            && frame.planes.len() >= 3
            && super::surface::yuv420p_planes_valid_for_yv12(
                w,
                h,
                (&frame.planes[0].data, frame.planes[0].stride),
                (&frame.planes[1].data, frame.planes[1].stride),
                (&frame.planes[2].data, frame.planes[2].stride),
            ),
    };
    let p010_plan = surfaces.plan(shape, color.transfer);
    if let Some(src_bits) = p010_bits.filter(|_| p010_plan.surface == SwSurface::P010) {
        if !go() {
            return SwPost::Dropped;
        }
        decision_checked = true;
        let p010_fmt = super::surface::HAL_PIXEL_FORMAT_YCBCR_P010;
        let p010_ds_id = i32::from(yv12_ds);
        if surfaces.configure(window, applied, SwSurface::P010, (w, h), p010_fmt, p010_ds_id) {
            if let Ok(mut guard) = window.lock(None) {
                if super::surface::write_p010_locked_guard(
                    &mut guard,
                    w,
                    h,
                    src_bits,
                    (&frame.planes[0].data, frame.planes[0].stride),
                    (&frame.planes[1].data, frame.planes[1].stride),
                    (&frame.planes[2].data, frame.planes[2].stride),
                ) {
                    drop(guard);
                    return SwPost::Shown { hdr_output: p010_plan.hdr_output };
                }
                drop(guard);
            }
            *applied = None;
        }
        // This surface keeps rejecting P010: later frames go straight to RGBA.
        surfaces.reject(SwSurface::P010);
    }
    // A buffer locked for YV12 that the RGBA route below writes instead.
    let mut rgba_held = None;
    let yv12_plan = surfaces.plan(shape, color.transfer);
    if yv12_plan.surface == SwSurface::Yv12 {
        if !go() {
            return SwPost::Dropped;
        }
        decision_checked = true;
        let yv12_fmt = super::surface::HAL_PIXEL_FORMAT_YV12;
        let yv12_ds_id = i32::from(yv12_ds);
        if surfaces.configure(window, applied, SwSurface::Yv12, (w, h), yv12_fmt, yv12_ds_id) {
            match window.lock(None) {
                Ok(mut guard) => {
                    if super::surface::write_yv12_locked_guard(
                        &mut guard,
                        w,
                        h,
                        full_range,
                        (&frame.planes[0].data, frame.planes[0].stride),
                        (&frame.planes[1].data, frame.planes[1].stride),
                        (&frame.planes[2].data, frame.planes[2].stride),
                    ) {
                        drop(guard);
                        return SwPost::Shown { hdr_output: yv12_plan.hdr_output };
                    }
                    // The buffer refused YV12, so the frame takes the RGBA route
                    // below (tone map, sRGB, HDR mode). An RGBA buffer of the
                    // frame's size carries it. Any other buffer is posted as is:
                    // a wrong-size YV12 buffer holds neutral black.
                    if surfaces.yv12_write_refused(
                        i32::from(guard.format()),
                        guard.width(),
                        guard.height(),
                        w as usize,
                        h as usize,
                    ) {
                        rgba_held = Some(guard);
                    } else {
                        drop(guard);
                    }
                    *applied = None;
                }
                Err(_) => {
                    surfaces.reject(SwSurface::Yv12);
                    *applied = None;
                }
            }
        }
    }

    // HDR reaches the sRGB surface tone-mapped to SDR.
    let rgba_plan = surfaces.plan(shape, color.transfer);
    let (rgba_bytes, src_stride) =
        match crate::android_hdr::sw_rgba(frame, src_fmt, w, h, rgba_cs, rgba_plan.tone_map) {
            Ok(converted) => converted,
            Err(e) => {
                if let Some(guard) = rgba_held.take() {
                    post_black_rgba(guard);
                }
                return SwPost::Failed(format!("convert: {e:?}"));
            }
        };
    if !decision_checked && !go() {
        return SwPost::Dropped;
    }
    let rgba_fmt_id = i32::from(HardwareBufferFormat::R8G8B8A8_UNORM);
    let srgb_ds_id = i32::from(DataSpace::Srgb);
    let configured = if rgba_held.is_some() {
        // The held buffer already has this size; the next frame
        // sets the RGBA geometry.
        surfaces.configure_held_rgba(window, (w, h), srgb_ds_id)
    } else {
        surfaces.configure(window, applied, SwSurface::Rgba, (w, h), rgba_fmt_id, srgb_ds_id)
    };
    if !configured {
        // The SDR pixels must not reach a buffer under the older (possibly
        // HDR) data space. Drop the frame: the next one sets both again.
        if let Some(guard) = rgba_held.take() {
            post_black_rgba(guard);
        }
        // RGBA is the last route: a surface that keeps refusing it shows
        // no video, so playback stops with an error.
        return if surfaces.is_rejected(SwSurface::Rgba) {
            SwPost::Failed("geometry: the surface refused RGBA buffers".into())
        } else {
            SwPost::Dropped
        };
    }
    let mut guard = match rgba_held.take().map_or_else(|| window.lock(None), Ok) {
        Ok(guard) => guard,
        Err(e) => return SwPost::Failed(format!("window.lock: {e:?}")),
    };
    let Some(bpp) = guard.format().bytes_per_pixel() else {
        return SwPost::Failed("locked buffer format has no bytes_per_pixel".into());
    };
    let dst_stride_bytes = guard.stride() * bpp;
    let copy_h = (h as usize).min(guard.height());
    let Some(dst) = guard.bytes() else {
        return SwPost::Failed("locked buffer has no writable bytes".into());
    };
    let copy_w = (w as usize * bpp).min(dst_stride_bytes).min(src_stride);
    for y in 0..copy_h {
        let s_off = y * src_stride;
        let d_off = y * dst_stride_bytes;
        if s_off + copy_w <= rgba_bytes.len() && d_off + copy_w <= dst.len() {
            write_bytes_to_uninit(
                &mut dst[d_off..d_off + copy_w],
                &rgba_bytes[s_off..s_off + copy_w],
            );
        }
    }
    drop(guard);
    SwPost::Shown { hdr_output: rgba_plan.hdr_output }
}

/// Applies what a software picture leaves behind in the sink. A preview
/// leaves nothing (`SwPicture::report`).
fn settle_sw_picture(
    report: SwReport,
    pts: Duration,
    producer: ProducerId,
    ready: &PictureReady,
    sw_surfaces: &mut SwSurfaceState,
    backend: &BackendView,
    mailbox: &VideoMailbox,
) {
    if let Some(surfaces) = report.surfaces {
        *sw_surfaces = surfaces;
    }
    if let Some(hdr) = report.hdr {
        backend.set_video_hdr(hdr);
    }
    if report.ready {
        ready.ready(pts);
    }
    if let Some(error) = report.error {
        mailbox.set_async_error(producer, VideoError::Sink(SinkError::Fatal(error)));
    }
    if report.release_credit {
        mailbox.release_input_credit();
    }
}

fn pending_transition_error(request: &VideoRequest) -> Option<VideoError> {
    if request.control.cancelled(request.producer, request.seek_generation) {
        Some(VideoError::Superseded)
    } else if request.control.active_now() > request.deadline {
        Some(VideoError::Sink(SinkError::Fatal(
            "native video transition timed out".into(),
        )))
    } else {
        None
    }
}

fn configure_and_start_codec(
    params: &CodecParameters,
    backend: &BackendView,
    window: &NativeWindow,
    request: &VideoRequest,
    surface_id: SurfaceId,
    output_revision: u64,
    force_software: bool,
    frame_rate_mode: FrameRateMode,
    codec_epoch: u64,
) -> Result<CodecSession, VideoError> {
    let check_current = || -> Result<(), VideoError> {
        if let Some(error) = pending_transition_error(request) {
            return Err(error);
        }
        if backend.current_surface_id() != Some(surface_id)
            || backend.video_output().revision != output_revision
            || backend.is_suspended()
        {
            return Err(VideoError::Superseded);
        }
        Ok(())
    };
    check_current()?;
    let base_mime = match codec_id_to_mime(&params.codec_id.0) {
        Some(m) => m,
        None => return Err(VideoError::Unsupported),
    };

    let nominal_fps = resolve_nominal_fps(params);
    if frame_rate_mode != FrameRateMode::Off {
        if let Some(fps) = nominal_fps {
            super::surface::set_window_frame_rate(window, fps, frame_rate_mode == FrameRateMode::Seamless);
        }
    }

    let mut parsed_cfg = crate::headers::codec::video_config(params, &[]);
    let dovi_box = crate::headers::codec::container_dovi_record(params);
    if let Some(cfg) = &mut parsed_cfg {
        crate::headers::codec::apply_dovi(
            cfg,
            dovi_box.as_deref(),
            &[],
            crate::headers::codec::video_framing(params),
        );
    }
    let dovi_cfg = parsed_cfg.as_ref().and_then(|c| c.dovi.clone());
    let convert_p7_to_81 = dovi_cfg.as_ref().is_some_and(|d| d.convert_p7_to_81);

    let (csd0, csd1, nal_len_size, packets_annex_b) = extract_csd(base_mime, &params.extradata);

    let build_media_format = |target_mime: &str, dovi_rec: Option<&[u8; 24]>, rate: bool| -> (MediaFormat, bool) {
        let mut format = MediaFormat::new();
        format.set_str("mime", target_mime);
        if let Some(w) = params.width {
            format.set_i32("width", w as i32);
        }
        if let Some(h) = params.height {
            format.set_i32("height", h as i32);
        }
        let max_input = match (params.width, params.height) {
            (Some(w), Some(h)) if w > 1920 || h > 1080 => 16 * 1024 * 1024,
            _ => 8 * 1024 * 1024,
        };
        format.set_i32("max-input-size", max_input);
        if !csd0.is_empty() {
            format.set_buffer("csd-0", &csd0);
        }
        if !csd1.is_empty() {
            format.set_buffer("csd-1", &csd1);
        }
        if let Some(rec) = dovi_rec {
            format.set_buffer("csd-2", rec);
        }
        let has_hdr_static = apply_android_hdr_and_color_keys(&mut format, params, parsed_cfg.as_ref());
        if rate {
            for (key, value) in rate_keys(nominal_fps) {
                match value {
                    FormatNumber::Int(value) => format.set_i32(key, value),
                    FormatNumber::Float(value) => format.set_f32(key, value),
                }
            }
        } else {
            video_log("decoder refused the format with rate keys; trying without them");
        }
        (format, has_hdr_static)
    };
    let start = |codec: MediaCodec, format: &MediaFormat, output: &NativeWindow| -> Result<MediaCodec, VideoError> {
        codec
            .configure(format, Some(output), MediaCodecDirection::Decoder)
            .map_err(|e| VideoError::Sink(SinkError::Fallback(format!("configure: {e:?}"))))?;
        check_current()?;
        codec
            .start()
            .map_err(|e| VideoError::Sink(SinkError::Fallback(format!("start: {e:?}"))))?;
        Ok(codec)
    };

    // Prefer a hardware Dolby Vision decoder whose advertised `CodecProfileLevel` matches the
    // stream's exact HEVC DV profile (e.g. `c2.mtk.dvhe.sth.decoder` for Profile 8, `dvhe.stn`
    // for Profile 5). Never call `from_decoder_type("video/dolby-vision")` blindly: on MediaTek
    // devices (Google TV Streamer, etc.) the first `video/dolby-vision` component is
    // `c2.mtk.dvav.ser.decoder` (AVC/H.264 Profile 9), which rejects HEVC packets until
    // `UNKNOWN_ERROR`. When no matching DV decoder exists, fall straight through to hardware
    // `video/hevc` (HDR10 base layer).
    // `debug.peartube.dv=0` plays the HDR10 or HLG base layer of profile 8 on the
    // plain HEVC decoder, to tell faults of the Dolby Vision path from others.
    // Some chips apply an RPU in that decoder too, so no picture keeps its RPU.
    let dv_off = dolby_vision_off(&super::audio::system_property(c"debug.peartube.dv"));
    if dv_off {
        video_log("debug.peartube.dv=0: Dolby Vision decoder off, RPU removed");
    }
    if !force_software && !dv_off && base_mime == "video/hevc" {
        if let Some(dv) = &dovi_cfg {
            if let Some((dv_name, max_level)) = find_dolby_vision_decoder(dv.profile) {
                let opened = open_with_rate(|rate| {
                    let dv_codec = MediaCodec::from_codec_name(&dv_name).ok_or_else(|| {
                        VideoError::Sink(SinkError::Fallback("create failed".into()))
                    })?;
                    check_current()?;
                    let (mut dv_fmt, has_hdr_static_info) =
                        build_media_format("video/dolby-vision", Some(&dv.record), rate);
                    for (key, value) in profile_level_keys(dv, max_level) {
                        dv_fmt.set_i32(key, value);
                    }
                    Ok((start(dv_codec, &dv_fmt, window)?, has_hdr_static_info))
                });
                match opened {
                    Ok((dv_codec, has_hdr_static_info)) => {
                        video_log(&format!(
                            "started DV decoder {dv_name} (profile={}, level={}, p7_to_81={convert_p7_to_81})",
                            dv.profile, dv.level
                        ));
                        return Ok(CodecSession {
                            codec: dv_codec,
                            meta: CodecMeta {
                                mime: "video/dolby-vision".to_string(),
                                width: params.width.unwrap_or(0),
                                height: params.height.unwrap_or(0),
                                csd0,
                                csd1,
                                nal_length_size: nal_len_size,
                                packets_are_annex_b: packets_annex_b,
                                bound_surface_id: surface_id,
                                output_revision,
                                prefer_software: false,
                                has_seen_output: false,
                                csd_progress: CsdProgress::Done,
                                current_producer: request.producer,
                                codec_epoch,
                                convert_p7_to_81,
                                has_hdr_static_info,
                                nominal_fps,
                                input: PictureInput::default(),
                                dv_off,
                                dovi_record: crate::headers::codec::container_dovi_record(params),
                                needs_flush: false,
                                trace: open_trace(),
                                p5: None,
                            },
                        });
                    }
                    Err(VideoError::Sink(SinkError::Fallback(e))) => video_log(&format!(
                        "DV decoder {dv_name}: {e}; falling back to video/hevc"
                    )),
                    Err(e) => return Err(e),
                }
            }
        }
    }

    // Profile 5 has no HDR10 base picture: a plain HEVC decoder gives codes that the GPU must convert.
    // A GPU that cannot, or that failed and asked for software, leaves no right picture.
    let p5 = if crate::headers::codec::is_dovi_profile5(params) {
        if force_software {
            video_log("dv profile=5: no software path; refused");
            return Err(VideoError::Unsupported);
        }
        let opened = P5Gpu::open(window, params.width.unwrap_or(0), params.height.unwrap_or(0))
            .and_then(|gpu| Ok((gpu.codec_window()?, gpu)));
        match opened {
            Ok((codec_window, gpu)) => {
                video_log("dv profile=5: video/hevc with GPU colour conversion");
                backend.set_video_hdr(true);
                Some((codec_window, P5Output { frames: Default::default(), gpu }))
            }
            Err(e) => {
                video_log(&format!("dv profile=5: no GPU conversion ({e}); video/hevc refused"));
                return Err(VideoError::Unsupported);
            }
        }
    } else {
        None
    };
    let output = p5.as_ref().map_or(window, |(codec_window, _)| codec_window);

    let (codec, has_hdr_static_info) = open_with_rate(|rate| {
        let codec = if force_software {
            let dav1d = (base_mime == "video/av01").then(|| MediaCodec::from_codec_name(DAV1D_DECODER)).flatten();
            match dav1d.or_else(|| software_decoder_name(base_mime).and_then(MediaCodec::from_codec_name)) {
                Some(c) => c,
                None => return Err(VideoError::Unsupported),
            }
        } else {
            match MediaCodec::from_decoder_type(base_mime) {
                // With no AV1 hardware, Android picks its libgav1 component; its dav1d one is faster.
                Some(c) if base_mime == "video/av01" && c.name().is_ok_and(|n| n == "c2.android.av1.decoder") => {
                    MediaCodec::from_codec_name(DAV1D_DECODER).unwrap_or(c)
                }
                Some(c) => c,
                None => return Err(VideoError::Unsupported),
            }
        };
        check_current()?;
        let (format, has_hdr_static_info) = build_media_format(base_mime, None, rate);
        Ok((start(codec, &format, output)?, has_hdr_static_info))
    })?;
    Ok(CodecSession {
        codec,
        meta: CodecMeta {
            mime: base_mime.to_string(),
            width: params.width.unwrap_or(0),
            height: params.height.unwrap_or(0),
            csd0,
            csd1,
            nal_length_size: nal_len_size,
            packets_are_annex_b: packets_annex_b,
            bound_surface_id: surface_id,
            output_revision,
            prefer_software: force_software,
            has_seen_output: false,
            csd_progress: CsdProgress::Done,
            current_producer: request.producer,
            codec_epoch,
            convert_p7_to_81,
            has_hdr_static_info,
            nominal_fps,
            input: PictureInput::default(),
            dv_off,
            dovi_record: crate::headers::codec::container_dovi_record(params),
            needs_flush: false,
            trace: open_trace(),
            p5: p5.map(|(_, p5)| p5),
        },
    })
}

fn resolve_nominal_fps(params: &CodecParameters) -> Option<f32> {
    params
        .frame_rate
        .filter(|r| r.num > 0 && r.den > 0)
        .map(|r| (r.num as f64 / r.den as f64) as f32)
        .or_else(|| {
            crate::headers::codec::video_config(params, &[])
                .and_then(|c| c.frame_rate)
                .map(|f| f as f32)
        })
        .filter(|&fps| fps.is_finite() && (1.0..=240.0).contains(&fps))
}

/// Encodes ISO `mdcv` (24 bytes) and `clli` (4 bytes) into Android `hdr-static-info` (25 bytes).
fn build_cta861_hdr_static_info(mdcv: Option<[u8; 24]>, clli: Option<[u8; 4]>) -> Option<[u8; 25]> {
    crate::headers::codec::build_android_hdr_static_info(mdcv, clli)
}

/// Populates Android `MediaFormat` `color-standard`, `color-transfer`, `color-range`, and
/// 25-byte CTA-861.3 Type 1 `hdr-static-info` from stream VUI/OBU or Matroska `VideoColour`.
/// Returns `true` when `hdr-static-info` was populated.
fn apply_android_hdr_and_color_keys(
    format: &mut MediaFormat,
    params: &CodecParameters,
    cfg: Option<&crate::headers::types::VideoConfig>,
) -> bool {
    let keys = crate::android_hdr::media_codec_color_keys_with(params, cfg);
    if let Some(standard) = keys.standard {
        format.set_i32("color-standard", standard);
    }
    if let Some(transfer) = keys.transfer {
        format.set_i32("color-transfer", transfer);
    }
    if let Some(range) = keys.range {
        format.set_i32("color-range", range);
    }
    if let Some(static_info) = keys.hdr_static_info {
        format.set_buffer("hdr-static-info", &static_info);
        true
    } else {
        false
    }
}

fn extract_csd(mime: &str, extradata: &[u8]) -> (Vec<u8>, Vec<u8>, usize, bool) {
    let mut csd0 = Vec::new();
    let mut csd1 = Vec::new();
    let mut nal_len_size = 4;
    let mut packets_annex_b = false;

    if mime == "video/avc" {
        if extradata.is_empty() {
            // Streams without out-of-band avcC extradata (e.g. MPEG-TS / HLS)
            // deliver Annex-B start-code framing with inline SPS/PPS.
            packets_annex_b = true;
        } else {
            packets_annex_b = is_annex_b(extradata);
            if let Some((s0, s1, nls)) = parse_avcc_to_annex_b(extradata) {
                csd0 = s0;
                csd1 = s1;
                nal_len_size = nls;
            }
        }
    } else if mime == "video/hevc" {
        if extradata.is_empty() {
            // Streams without out-of-band hvcC extradata (e.g. MPEG-TS / HLS)
            // deliver Annex-B start-code framing with inline VPS/SPS/PPS.
            packets_annex_b = true;
        } else {
            packets_annex_b = is_annex_b(extradata);
            if let Some((s0, nls)) = parse_hvcc_to_annex_b(extradata) {
                csd0 = s0;
                nal_len_size = nls;
            }
        }
    } else {
        // Only H.264/HEVC (and Dolby Vision over HEVC) packets are length-prefixed NAL units.
        // AV1 OBUs, VP8/VP9 frames and the MPEG video formats go to MediaCodec as they are:
        // run through the NAL converter, an AV1 packet's first bytes became a bogus length.
        packets_annex_b = mime != "video/dolby-vision";
        if !extradata.is_empty() {
            csd0 = extradata.to_vec();
        }
    }

    (csd0, csd1, nal_len_size, packets_annex_b)
}

/// The buffer trace of a codec that just opened, when the switch is on.
fn open_trace() -> Option<Trace> {
    trace_on(&super::audio::system_property(c"debug.peartube.video")).then(Trace::default)
}

/// The colours that the decoder says it gives, as `MediaFormat` numbers. They can differ from the ones it was asked for.
fn log_output_colour(format: &MediaFormat) {
    let [standard, transfer, range] = ["color-standard", "color-transfer", "color-range"].map(|key| format.i32(key));
    video_log(&format!("output format: color-standard={standard:?} color-transfer={transfer:?} color-range={range:?}"));
}

fn video_log(msg: &str) {
    super::audio::log_info(c"peartube-video", msg);
}

/// Finds a non-secure hardware `video/dolby-vision` decoder advertising `profile` in its
/// `CodecCapabilities.profileLevels`, returning `(codec_name, max_supported_level)`.
fn find_dolby_vision_decoder(profile: u8) -> Option<(String, i32)> {
    use jni::objects::{JObjectArray, JString, JValue};

    let target_profile = android_profile(profile)?;
    let Some(vm) = super::surface::SurfaceRegistry::global().java_vm() else {
        video_log(&format!("dv profile={profile}: no JavaVM yet; falling back to video/hevc"));
        return None;
    };
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(e) => {
            video_log(&format!("dv profile={profile}: JVM attach failed: {e}"));
            return None;
        }
    };

    let result = env.with_local_frame(16, |env| -> jni::errors::Result<Option<(String, i32)>> {
        // MediaCodecList.REGULAR_CODECS = 0
        let list = env.new_object("android/media/MediaCodecList", "(I)V", &[JValue::Int(0)])?;
        let infos_obj = env
            .call_method(&list, "getCodecInfos", "()[Landroid/media/MediaCodecInfo;", &[])?
            .l()?;
        let infos = JObjectArray::from(infos_obj);
        let len = env.get_array_length(&infos)?;
        let dv_mime = env.new_string("video/dolby-vision")?;
        let secure_feat = env.new_string("secure-playback")?;

        for i in 0..len {
            let matched = env.with_local_frame(16, |env| -> jni::errors::Result<Option<(String, i32)>> {
                let info = env.get_object_array_element(&infos, i)?;
                if info.is_null() {
                    return Ok(None);
                }
                if env.call_method(&info, "isEncoder", "()Z", &[])?.z()? {
                    return Ok(None);
                }
                let name_obj = env
                    .call_method(&info, "getName", "()Ljava/lang/String;", &[])?
                    .l()?;
                let name: String = env.get_string(&JString::from(name_obj))?.into();
                let lower = name.to_ascii_lowercase();
                if lower.contains(".secure")
                    || lower.starts_with("c2.android.")
                    || lower.starts_with("omx.google.")
                {
                    return Ok(None);
                }
                if env.call_method(&info, "isSoftwareOnly", "()Z", &[])?.z()? {
                    return Ok(None);
                }

                let types_obj = env
                    .call_method(&info, "getSupportedTypes", "()[Ljava/lang/String;", &[])?
                    .l()?;
                let types = JObjectArray::from(types_obj);
                let tlen = env.get_array_length(&types)?;
                let mut supports_dv = false;
                for j in 0..tlen {
                    let t_obj = env.get_object_array_element(&types, j)?;
                    if !t_obj.is_null() {
                        let t_str: String = env.get_string(&JString::from(t_obj))?.into();
                        if t_str.eq_ignore_ascii_case("video/dolby-vision") {
                            supports_dv = true;
                            break;
                        }
                    }
                }
                if !supports_dv {
                    return Ok(None);
                }

                let caps = env
                    .call_method(
                        &info,
                        "getCapabilitiesForType",
                        "(Ljava/lang/String;)Landroid/media/MediaCodecInfo$CodecCapabilities;",
                        &[JValue::Object(&dv_mime)],
                    )?
                    .l()?;
                if caps.is_null() {
                    return Ok(None);
                }
                let req_secure = env
                    .call_method(
                        &caps,
                        "isFeatureRequired",
                        "(Ljava/lang/String;)Z",
                        &[JValue::Object(&secure_feat)],
                    )?
                    .z()?;
                if req_secure {
                    return Ok(None);
                }

                let pls_obj = env
                    .get_field(
                        &caps,
                        "profileLevels",
                        "[Landroid/media/MediaCodecInfo$CodecProfileLevel;",
                    )?
                    .l()?;
                if pls_obj.is_null() {
                    return Ok(None);
                }
                let pls = JObjectArray::from(pls_obj);
                let plen = env.get_array_length(&pls)?;
                let mut best_level: Option<i32> = None;
                for k in 0..plen {
                    let pl = env.get_object_array_element(&pls, k)?;
                    if pl.is_null() {
                        continue;
                    }
                    let pl_profile = env.get_field(&pl, "profile", "I")?.i()?;
                    if pl_profile == target_profile {
                        let pl_level = env.get_field(&pl, "level", "I")?.i()?;
                        best_level = Some(best_level.map_or(pl_level, |cur| cur.max(pl_level)));
                    }
                }
                Ok(best_level.map(|lvl| (name, lvl)))
            })?;
            if matched.is_some() {
                return Ok(matched);
            }
        }
        Ok(None)
    });

    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }

    match result {
        Ok(Some((name, max_level))) => {
            video_log(&format!(
                "dv profile={profile} (0x{target_profile:x}) -> {name} (max_level={max_level})"
            ));
            Some((name, max_level))
        }
        Ok(None) => {
            video_log(&format!(
                "dv profile={profile} (0x{target_profile:x}): no matching hardware decoder; falling back to video/hevc"
            ));
            None
        }
        Err(e) => {
            video_log(&format!("dv profile={profile}: MediaCodecList JNI error: {e}"));
            None
        }
    }
}

/// Android's dav1d AV1 component (media mainline). On a Pixel 5a, a 2856x2160 AV1 film decoded
/// to a Surface at 1.40x real time through it and 0.89x through `c2.android.av1.decoder` (libgav1).
const DAV1D_DECODER: &str = "c2.android.av1-dav1d.decoder";

fn software_decoder_name(mime: &str) -> Option<&'static str> {
    match mime {
        "video/avc" => Some("c2.android.avc.decoder"),
        "video/hevc" => Some("c2.android.hevc.decoder"),
        "video/x-vnd.on2.vp8" => Some("c2.android.vp8.decoder"),
        "video/x-vnd.on2.vp9" => Some("c2.android.vp9.decoder"),
        "video/av01" => Some("c2.android.av1.decoder"),
        "video/mp4v-es" => Some("c2.android.mpeg4.decoder"),
        "video/3gpp" => Some("c2.android.h263.decoder"),
        _ => None,
    }
}

fn codec_id_to_mime(codec_id: &str) -> Option<&'static str> {
    match codec_id.to_ascii_lowercase().as_str() {
        "h264" | "avc" => Some("video/avc"),
        "hevc" | "h265" => Some("video/hevc"),
        "vp8" => Some("video/x-vnd.on2.vp8"),
        "vp9" => Some("video/x-vnd.on2.vp9"),
        "av1" => Some("video/av01"),
        "mpeg4" | "mpeg4video" | "mp4v-es" => Some("video/mp4v-es"),
        "h263" | "3gpp" => Some("video/3gpp"),
        "mpeg2video" | "mpeg2" => Some("video/mpeg2"),
        _ => None,
    }
}

fn is_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])
}

fn parse_avcc_to_annex_b(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>, usize)> {
    if is_annex_b(data) {
        return Some((data.to_vec(), Vec::new(), 4));
    }
    if data.len() < 7 || data[0] != 1 {
        return None;
    }
    let nal_length_size = ((data[4] & 0x03) + 1) as usize;
    let num_sps = (data[5] & 0x1F) as usize;
    let mut offset = 6;
    let mut csd0 = Vec::new();

    for _ in 0..num_sps {
        if offset + 2 > data.len() {
            return None;
        }
        let sps_len = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
        offset += 2;
        if offset + sps_len > data.len() {
            return None;
        }
        csd0.extend_from_slice(&[0, 0, 0, 1]);
        csd0.extend_from_slice(&data[offset..offset + sps_len]);
        offset += sps_len;
    }

    let mut csd1 = Vec::new();
    if offset < data.len() {
        let num_pps = data[offset] as usize;
        offset += 1;
        for _ in 0..num_pps {
            if offset + 2 > data.len() {
                return None;
            }
            let pps_len = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
            offset += 2;
            if offset + pps_len > data.len() {
                return None;
            }
            csd1.extend_from_slice(&[0, 0, 0, 1]);
            csd1.extend_from_slice(&data[offset..offset + pps_len]);
            offset += pps_len;
        }
    }

    Some((csd0, csd1, nal_length_size))
}

fn parse_hvcc_to_annex_b(data: &[u8]) -> Option<(Vec<u8>, usize)> {
    if is_annex_b(data) {
        return Some((data.to_vec(), 4));
    }
    if data.len() < 23 || data[0] != 1 {
        return None;
    }
    let nal_length_size = ((data[21] & 0x03) + 1) as usize;
    let num_arrays = data[22] as usize;
    let mut offset = 23;
    let mut csd0 = Vec::new();

    for _ in 0..num_arrays {
        if offset + 3 > data.len() {
            return None;
        }
        let num_nalus = u16::from_be_bytes([data[offset + 1], data[offset + 2]]) as usize;
        offset += 3;
        for _ in 0..num_nalus {
            if offset + 2 > data.len() {
                return None;
            }
            let nalu_len = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
            offset += 2;
            if offset + nalu_len > data.len() {
                return None;
            }
            csd0.extend_from_slice(&[0, 0, 0, 1]);
            csd0.extend_from_slice(&data[offset..offset + nalu_len]);
            offset += nalu_len;
        }
    }

    Some((csd0, nal_length_size))
}
