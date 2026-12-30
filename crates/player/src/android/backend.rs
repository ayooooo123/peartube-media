use super::audio::AndroidAudioSink;
use super::subtitle::AndroidSubtitleSink;
use super::surface::{
    BackendRetireObserver, SurfaceBindError, SurfaceBinding, SurfaceBindingLease, SurfaceId,
    SurfaceRegistry,
};
use super::video::AndroidVideoSink;
use super::vsync::DisplayVsync;
use crate::backend::{
    AudioSink, Backend, Clock, FrameDecision, PreparedFrameId, ProducerId, SubtitleImage,
    SubtitleSink, VideoError, VideoMode, VideoOutput, VideoRequest, VideoSink,
};
use crate::suspend_scope::SuspendScope;
#[cfg(target_os = "android")]
use ndk::native_window::NativeWindow;
use oxideav_core::{Packet, VideoFrame};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;

pub struct BackendShared {
    pub output_revision: AtomicU64,
    pub output_available: AtomicBool,
    pub video_is_hdr: AtomicBool,
    pub video_surface: RwLock<Option<Arc<SurfaceBinding>>>,
    pub subtitle_surface: RwLock<Option<Arc<SurfaceBinding>>>,
    pub active_audio: Mutex<Option<Weak<Mutex<AndroidAudioSink>>>>,
    pub active_video: Mutex<Option<Weak<Mutex<AndroidVideoSink>>>>,
    pub active_subtitles: Mutex<Option<Weak<Mutex<AndroidSubtitleSink>>>>,
    video_sinks: Mutex<Vec<Weak<Mutex<AndroidVideoSink>>>>,
    subtitle_sinks: Mutex<Vec<Weak<Mutex<AndroidSubtitleSink>>>>,
    pub display_vsync: Mutex<Option<DisplayVsync>>,
}

impl BackendRetireObserver for BackendShared {
    fn on_surface_retired(&self, id: SurfaceId) {
        let mut invalidated_video = false;
        {
            let mut v_guard = self.video_surface.write();
            if let Some(b) = v_guard.as_ref() {
                if b.id() == id {
                    *v_guard = None;
                    self.output_available.store(false, Ordering::SeqCst);
                    self.output_revision.fetch_add(1, Ordering::SeqCst);
                    invalidated_video = true;
                }
            }
        }
        if invalidated_video {
            self.notify_video_sinks();
        }

        let mut invalidated_subs = false;
        {
            let mut s_guard = self.subtitle_surface.write();
            if let Some(b) = s_guard.as_ref() {
                if b.id() == id {
                    *s_guard = None;
                    invalidated_subs = true;
                }
            }
        }
        if invalidated_subs {
            self.notify_subtitle_sinks_lost();
        }
    }
}

impl BackendShared {
    pub fn video_output(&self) -> VideoOutput {
        let has = self.video_surface.read().is_some();
        VideoOutput {
            revision: self.output_revision.load(Ordering::SeqCst),
            available: has && self.output_available.load(Ordering::SeqCst),
        }
    }

    pub fn video_surface_binding(&self) -> Option<Arc<SurfaceBinding>> {
        self.video_surface.read().clone()
    }

    pub fn subtitle_surface_binding(&self) -> Option<Arc<SurfaceBinding>> {
        self.subtitle_surface.read().clone()
    }

    pub fn set_video_hdr(&self, hdr: bool) {
        let prev = self.video_is_hdr.swap(hdr, Ordering::SeqCst);
        if prev != hdr {
            self.notify_subtitle_sinks_changed();
        }
    }

    pub fn is_video_hdr(&self) -> bool {
        self.video_is_hdr.load(Ordering::SeqCst)
    }

    pub fn current_surface_id(&self) -> Option<SurfaceId> {
        self.video_surface.read().as_ref().map(|b| b.id())
    }

    fn live_sinks<T>(slot: &Mutex<Vec<Weak<Mutex<T>>>>) -> Vec<Arc<Mutex<T>>> {
        let mut sinks = slot.lock();
        let mut live = Vec::with_capacity(sinks.len());
        sinks.retain(|entry| {
            if let Some(sink) = entry.upgrade() {
                live.push(sink);
                true
            } else {
                false
            }
        });
        live
    }

    fn register_video_sink(&self, weak: Weak<Mutex<AndroidVideoSink>>) {
        *self.active_video.lock() = Some(weak.clone());
        let mut sinks = self.video_sinks.lock();
        sinks.retain(|entry| entry.strong_count() > 0);
        sinks.push(weak);
    }

    fn register_subtitle_sink(&self, weak: Weak<Mutex<AndroidSubtitleSink>>) {
        *self.active_subtitles.lock() = Some(weak.clone());
        let mut sinks = self.subtitle_sinks.lock();
        sinks.retain(|entry| entry.strong_count() > 0);
        sinks.push(weak);
    }

    fn notify_video_sinks(&self) {
        for sink in Self::live_sinks(&self.video_sinks) {
            sink.lock().on_output_invalidated();
        }
    }

    fn notify_subtitle_sinks_lost(&self) {
        for sink in Self::live_sinks(&self.subtitle_sinks) {
            sink.lock().on_surface_lost();
        }
    }

    fn notify_subtitle_sinks_changed(&self) {
        for sink in Self::live_sinks(&self.subtitle_sinks) {
            sink.lock().on_surface_changed();
        }
    }

    pub fn display_vsync(&self) -> Option<DisplayVsync> {
        *self.display_vsync.lock()
    }

    /// Owner/lease-bound import. No frontend path; short handle locks only.
    #[cfg(target_os = "android")]
    pub(crate) fn import_window_for_lease(
        &self,
        lease: &SurfaceBindingLease,
    ) -> Result<NativeWindow, String> {
        lease.ensure_window()
    }
}

/// Sink-facing view combining shared surface/display state with optional
/// per-player suspension state.
#[derive(Clone)]
pub(crate) struct BackendView {
    shared: Arc<BackendShared>,
    scope: Option<Arc<SuspendScope>>,
}

impl BackendView {
    pub(crate) fn shared_only(shared: Arc<BackendShared>) -> Self {
        Self {
            shared,
            scope: None,
        }
    }

    pub(crate) fn scoped(shared: Arc<BackendShared>, scope: Arc<SuspendScope>) -> Self {
        Self {
            shared,
            scope: Some(scope),
        }
    }

    pub(crate) fn is_suspended(&self) -> bool {
        self.scope.as_ref().is_some_and(|scope| scope.is_suspended())
    }

    pub(crate) fn video_output(&self) -> VideoOutput {
        match &self.scope {
            Some(scope) => loop {
                let base1 = self.shared.video_output();
                let combined = scope.combine_video_output(base1);
                let base2 = self.shared.video_output();
                if base1.revision == base2.revision && base1.available == base2.available {
                    return combined;
                }
            },
            None => self.shared.video_output(),
        }
    }

    pub(crate) fn video_surface_binding(&self) -> Option<Arc<SurfaceBinding>> {
        self.shared.video_surface_binding()
    }

    pub(crate) fn subtitle_surface_binding(&self) -> Option<Arc<SurfaceBinding>> {
        self.shared.subtitle_surface_binding()
    }

    pub(crate) fn set_video_hdr(&self, hdr: bool) {
        self.shared.set_video_hdr(hdr);
    }

    pub(crate) fn is_video_hdr(&self) -> bool {
        self.shared.is_video_hdr()
    }

    pub(crate) fn current_surface_id(&self) -> Option<SurfaceId> {
        self.shared.current_surface_id()
    }

    pub(crate) fn display_vsync(&self) -> Option<DisplayVsync> {
        self.shared.display_vsync()
    }

    #[cfg(target_os = "android")]
    pub(crate) fn import_window_for_lease(
        &self,
        lease: &SurfaceBindingLease,
    ) -> Result<NativeWindow, String> {
        self.shared.import_window_for_lease(lease)
    }
}

pub struct AndroidBackend {
    shared: Arc<BackendShared>,
    /// Scope used by direct `Backend` calls on `AndroidBackend` itself, kept
    /// isolated from every per-player scope returned by `player_scope()`.
    direct_scope: Arc<AndroidPlayerScope>,
}

impl AndroidBackend {
    pub fn new() -> Arc<Self> {
        let shared = Arc::new(BackendShared {
            output_revision: AtomicU64::new(1),
            output_available: AtomicBool::new(false),
            video_is_hdr: AtomicBool::new(false),
            video_surface: RwLock::new(None),
            subtitle_surface: RwLock::new(None),
            active_audio: Mutex::new(None),
            active_video: Mutex::new(None),
            active_subtitles: Mutex::new(None),
            video_sinks: Mutex::new(Vec::new()),
            subtitle_sinks: Mutex::new(Vec::new()),
            display_vsync: Mutex::new(None),
        });

        SurfaceRegistry::global()
            .register_observer(Arc::downgrade(&shared) as Weak<dyn BackendRetireObserver>);

        let direct_scope = Arc::new(AndroidPlayerScope::new(shared.clone()));
        Arc::new(Self {
            shared,
            direct_scope,
        })
    }

    pub fn shared(&self) -> &Arc<BackendShared> {
        &self.shared
    }

    /// Updates the display's hardware VSYNC anchor (`CLOCK_MONOTONIC`) and refresh period.
    pub fn set_display_vsync(&self, hw_vsync_ns: i64, period_ns: i64) {
        if period_ns > 0 {
            *self.shared.display_vsync.lock() = Some(DisplayVsync {
                hw_vsync_ns,
                period_ns,
            });
        } else {
            *self.shared.display_vsync.lock() = None;
        }
    }

    pub fn clear_display_vsync(&self) {
        *self.shared.display_vsync.lock() = None;
    }

    pub fn set_video_surface(
        &self,
        surface: Arc<SurfaceBinding>,
    ) -> Result<VideoOutput, SurfaceBindError> {
        // Serialize phase admission with publication under the surface write lock.
        let mut guard = self.shared.video_surface.write();
        surface.admit_for_publish()?;
        let replaced = guard.as_ref().map(|b| b.id()) != Some(surface.id());
        *guard = Some(surface);
        self.shared.output_available.store(true, Ordering::SeqCst);
        if replaced {
            self.shared.output_revision.fetch_add(1, Ordering::SeqCst);
        }
        drop(guard);
        self.wake_active_video();
        Ok(self.direct_scope.video_output())
    }

    pub fn clear_video_surface(&self) -> VideoOutput {
        let mut guard = self.shared.video_surface.write();
        *guard = None;
        self.shared.output_available.store(false, Ordering::SeqCst);
        self.shared.output_revision.fetch_add(1, Ordering::SeqCst);
        drop(guard);
        self.wake_active_video();
        self.direct_scope.video_output()
    }

    pub fn set_subtitle_surface(
        &self,
        surface: Arc<SurfaceBinding>,
    ) -> Result<(), SurfaceBindError> {
        let mut guard = self.shared.subtitle_surface.write();
        surface.admit_for_publish()?;
        let changed = guard.as_ref().map(|b| b.id()) != Some(surface.id());
        *guard = Some(surface);
        drop(guard);
        if changed {
            self.wake_active_subtitles_changed();
        }
        Ok(())
    }

    pub fn clear_subtitle_surface(&self) {
        *self.shared.subtitle_surface.write() = None;
        // A lost surface, not a changed one: with no overlay to draw, the owner
        // otherwise keeps its lease on the old surface, which then cannot retire.
        self.shared.notify_subtitle_sinks_lost();
    }

    pub fn video_output(&self) -> VideoOutput {
        self.direct_scope.video_output()
    }

    fn wake_active_video(&self) {
        self.shared.notify_video_sinks();
    }

    fn wake_active_subtitles_changed(&self) {
        self.shared.notify_subtitle_sinks_changed();
    }
}

struct AudioSinkWrapper {
    inner: Arc<Mutex<AndroidAudioSink>>,
}

impl AudioSink for AudioSinkWrapper {
    fn open(&mut self, sample_rate: u32, layout: oxideav_core::ChannelLayout) -> Result<(), crate::backend::SinkError> {
        self.inner.lock().open(sample_rate, layout)
    }

    fn open_pcm(
        &mut self,
        sample_rate: u32,
        layout: oxideav_core::ChannelLayout,
        format: crate::backend::PcmFormat,
        mode: crate::backend::AudioOutputMode,
    ) -> Result<(), crate::backend::SinkError> {
        self.inner.lock().open_pcm(sample_rate, layout, format, mode)
    }

    fn write(&mut self, pcm: &[f32], pts: Duration) -> Result<usize, crate::backend::SinkError> {
        self.inner.lock().write(pcm, pts)
    }

    fn write_pcm(
        &mut self,
        pcm: crate::backend::PcmSlice<'_>,
        pts: Duration,
    ) -> Result<usize, crate::backend::SinkError> {
        self.inner.lock().write_pcm(pcm, pts)
    }

    fn open_compressed(
        &mut self,
        params: &oxideav_core::CodecParameters,
        first_packet: &[u8],
    ) -> Result<bool, crate::backend::SinkError> {
        self.inner.lock().open_compressed(params, first_packet)
    }

    fn open_compressed_with_mode(
        &mut self,
        params: &oxideav_core::CodecParameters,
        first_packet: &[u8],
        mode: crate::backend::AudioOutputMode,
    ) -> Result<bool, crate::backend::SinkError> {
        self.inner.lock().open_compressed_with_mode(params, first_packet, mode)
    }

    fn write_packet(
        &mut self,
        packet: &[u8],
        pts: Duration,
        frames: u32,
    ) -> Result<bool, crate::backend::SinkError> {
        self.inner.lock().write_packet(packet, pts, frames)
    }

    fn drain(&mut self) -> Result<bool, crate::backend::SinkError> {
        self.inner.lock().drain()
    }

    fn play(&mut self) {
        self.inner.lock().play()
    }

    fn pause(&mut self) {
        self.inner.lock().pause()
    }

    fn flush(&mut self) {
        self.inner.lock().flush()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.inner.lock().clock()
    }

    fn confirmed_presentation(&mut self) -> Option<Duration> {
        self.inner.lock().confirmed_presentation()
    }

    fn output_channels(&self) -> Option<u16> {
        self.inner.lock().output_channels()
    }
}

struct VideoSinkWrapper {
    inner: Arc<Mutex<AndroidVideoSink>>,
}

impl VideoSink for VideoSinkWrapper {
    fn output(&self) -> VideoOutput {
        self.inner.lock().output()
    }

    fn platform_decoder(&self) -> &'static str {
        self.inner.lock().platform_decoder()
    }

    fn prefer_software_decoder(&mut self, prefer: bool) -> bool {
        self.inner.lock().prefer_software_decoder(prefer);
        true
    }

    fn refused(&mut self) {
        self.inner.lock().refused();
    }

    fn needs_dovi_profile(&self) -> bool {
        self.inner.lock().needs_dovi_profile()
    }

    fn poll_transition(
        &mut self,
        request: &VideoRequest,
    ) -> Poll<Result<VideoMode, VideoError>> {
        self.inner.lock().poll_transition(request)
    }

    fn push_packet(
        &mut self,
        producer: ProducerId,
        packet: &mut Option<Packet>,
        pts: Duration,
        random_access: bool,
    ) -> Result<(), VideoError> {
        self.inner
            .lock()
            .push_packet(producer, packet, pts, random_access)
    }

    fn push_frame(
        &mut self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<(), VideoError> {
        self.inner.lock().push_frame(producer, frame, pts)
    }

    fn push_preview(
        &mut self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<(), VideoError> {
        self.inner.lock().push_preview(producer, frame, pts)
    }

    fn prepare_frame(
        &mut self,
        producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<PreparedFrameId, VideoError> {
        self.inner.lock().prepare_frame(producer, frame, pts)
    }

    fn decide_frame(
        &mut self,
        producer: ProducerId,
        frame: PreparedFrameId,
        decision: FrameDecision,
    ) -> Result<(), VideoError> {
        self.inner.lock().decide_frame(producer, frame, decision)
    }

    fn present_from(&mut self, producer: ProducerId, start: Duration) -> Result<(), VideoError> {
        self.inner.lock().present_from(producer, start)
    }

    fn set_playing(&mut self, producer: ProducerId, playing: bool) -> Result<(), VideoError> {
        self.inner.lock().set_playing(producer, playing)
    }

    fn frame_lead(&self) -> Duration {
        self.inner.lock().frame_lead()
    }

    fn poll_finish(&mut self, producer: ProducerId) -> Poll<Result<(), VideoError>> {
        self.inner.lock().poll_finish(producer)
    }
}

struct SubtitleSinkWrapper {
    inner: Arc<Mutex<AndroidSubtitleSink>>,
}

impl SubtitleSink for SubtitleSinkWrapper {
    fn show(&mut self, images: &[SubtitleImage], video_width: u32, video_height: u32) {
        self.inner.lock().show(images, video_width, video_height)
    }
}

#[derive(Default)]
struct ScopeSinks {
    audio: Option<Weak<Mutex<AndroidAudioSink>>>,
    video: Option<Weak<Mutex<AndroidVideoSink>>>,
    subtitles: Option<Weak<Mutex<AndroidSubtitleSink>>>,
}

struct AndroidPlayerScope {
    shared: Arc<BackendShared>,
    scope: Arc<SuspendScope>,
    /// Serializes sink registration against `suspend`/`resume` so a newly
    /// created audio sink cannot race with `resume` and remain suspended.
    sinks: Mutex<ScopeSinks>,
}

impl AndroidPlayerScope {
    fn new(shared: Arc<BackendShared>) -> Self {
        Self {
            shared,
            scope: Arc::new(SuspendScope::new()),
            sinks: Mutex::new(ScopeSinks::default()),
        }
    }

    fn view(&self) -> BackendView {
        BackendView::scoped(self.shared.clone(), self.scope.clone())
    }

    fn video_output(&self) -> VideoOutput {
        self.view().video_output()
    }
}

impl Backend for AndroidPlayerScope {
    fn audio(&self) -> Box<dyn AudioSink> {
        let (sink, _clock) = AndroidAudioSink::new();
        let sink_arc = Arc::new(Mutex::new(sink));
        let weak = Arc::downgrade(&sink_arc);
        {
            let mut sinks = self.sinks.lock();
            sinks.audio = Some(weak.clone());
            *self.shared.active_audio.lock() = Some(weak);
            if self.scope.is_suspended() {
                sink_arc.lock().suspend();
            }
        }
        Box::new(AudioSinkWrapper { inner: sink_arc })
    }

    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        self.video_with_frame_rate(clock, crate::backend::FrameRateMode::Seamless)
    }

    fn video_with_frame_rate(
        &self,
        clock: Arc<dyn Clock>,
        mode: crate::backend::FrameRateMode,
    ) -> Box<dyn VideoSink> {
        let sink = AndroidVideoSink::new_scoped(self.view(), clock, mode);
        let sink_arc = Arc::new(Mutex::new(sink));
        let weak = Arc::downgrade(&sink_arc);
        {
            let mut sinks = self.sinks.lock();
            sinks.video = Some(weak.clone());
        }
        self.shared.register_video_sink(weak);
        Box::new(VideoSinkWrapper { inner: sink_arc })
    }

    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        let sink = AndroidSubtitleSink::new_scoped(self.view());
        let sink_arc = Arc::new(Mutex::new(sink));
        let weak = Arc::downgrade(&sink_arc);
        {
            let mut sinks = self.sinks.lock();
            sinks.subtitles = Some(weak.clone());
        }
        self.shared.register_subtitle_sink(weak);
        Box::new(SubtitleSinkWrapper { inner: sink_arc })
    }

    fn suspend(&self) {
        // Sinks hold no reference to AndroidPlayerScope, so holding `sinks`
        // while notifying them serializes concurrent suspend/resume/audio
        // calls without introducing a lock inversion.
        let sinks = self.sinks.lock();
        self.scope.set_suspended(true);
        if let Some(audio_sink) = sinks.audio.as_ref().and_then(|w| w.upgrade()) {
            audio_sink.lock().suspend();
        }
        if let Some(video_sink) = sinks.video.as_ref().and_then(|w| w.upgrade()) {
            video_sink.lock().on_output_invalidated();
        }
        if let Some(sub_sink) = sinks.subtitles.as_ref().and_then(|w| w.upgrade()) {
            sub_sink.lock().on_surface_lost();
        }
    }

    fn resume(&self) {
        let sinks = self.sinks.lock();
        self.scope.set_suspended(false);
        if let Some(audio_sink) = sinks.audio.as_ref().and_then(|w| w.upgrade()) {
            let _ = audio_sink.lock().resume();
        }
        if let Some(video_sink) = sinks.video.as_ref().and_then(|w| w.upgrade()) {
            video_sink.lock().on_output_invalidated();
        }
        if let Some(sub_sink) = sinks.subtitles.as_ref().and_then(|w| w.upgrade()) {
            sub_sink.lock().on_surface_changed();
        }
    }
}

impl Backend for AndroidBackend {
    fn player_scope(&self) -> Option<Arc<dyn Backend>> {
        Some(Arc::new(AndroidPlayerScope::new(self.shared.clone())))
    }

    fn audio(&self) -> Box<dyn AudioSink> {
        self.direct_scope.audio()
    }

    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        self.direct_scope.video(clock)
    }

    fn video_with_frame_rate(
        &self,
        clock: Arc<dyn Clock>,
        mode: crate::backend::FrameRateMode,
    ) -> Box<dyn VideoSink> {
        self.direct_scope.video_with_frame_rate(clock, mode)
    }

    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        self.direct_scope.subtitles()
    }

    fn suspend(&self) {
        self.direct_scope.suspend();
    }

    fn resume(&self) {
        self.direct_scope.resume();
    }
}
