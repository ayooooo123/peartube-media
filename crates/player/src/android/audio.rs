use super::clock::{AudioClock, AudioClockState, SendAudioStream};
use crate::audio_mix::{StereoMix, android_surround_order};
use crate::channel_order::reorder_interleaved;
use crate::backend::{AudioOutputMode, AudioSink, Clock, PcmFormat, PcmSlice, SinkError};
use crate::clock::current_monotonic_ns;
use crate::iec61937::{Iec61937Codec, Iec61937Packetizer};
use ndk::audio::{AudioDirection, AudioFormat, AudioPerformanceMode, AudioStreamBuilder, AudioStreamState};
use oxideav_core::ChannelLayout;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

/// Every PCM stream opens in the normal performance mode. LowLatency let Android pick an
/// exclusive MMAP endpoint when it was free and the shared mixer when it was not, and the
/// stream is reopened on every seek: on a Pixel 9 Pro the same passage played at full level
/// on MMAP and quieter on the mixer, changing from one seek to the next.
const MEDIA_PERFORMANCE_MODE: AudioPerformanceMode = AudioPerformanceMode::None;
const AAUDIO_FORMAT_PCM_I24_PACKED: i32 = ndk_sys::AAUDIO_FORMAT_PCM_I24_PACKED as i32;
const AAUDIO_FORMAT_PCM_I32: i32 = ndk_sys::AAUDIO_FORMAT_PCM_I32 as i32;
const AAUDIO_FORMAT_IEC61937: i32 = ndk_sys::AAUDIO_FORMAT_IEC61937 as i32;

// android.media constants, checked with `javap -constants` against android.jar (API 36).
const JAVA_USAGE_MEDIA: i32 = 1;
const JAVA_CONTENT_TYPE_MOVIE: i32 = 3;

fn java_bitstream_encoding(codec: Iec61937Codec) -> i32 {
    match codec {
        Iec61937Codec::Ac3 => 5,          // ENCODING_AC3
        Iec61937Codec::Eac3 => 6,         // ENCODING_E_AC3
        Iec61937Codec::DtsCore => 7,      // ENCODING_DTS
        Iec61937Codec::DtsHd { .. } => 8, // ENCODING_DTS_HD
        Iec61937Codec::TrueHd => 14,      // ENCODING_DOLBY_TRUEHD
    }
}

fn java_pcm_encoding(format: PcmFormat) -> i32 {
    match format {
        PcmFormat::S16 => 2,  // ENCODING_PCM_16BIT
        PcmFormat::S24 => 21, // ENCODING_PCM_24BIT_PACKED
        PcmFormat::S32 => 22, // ENCODING_PCM_32BIT
        _ => 4,               // ENCODING_PCM_FLOAT
    }
}

/// Java's CHANNEL_OUT_* bits are AAudio's channel bits shifted up by two.
fn java_channel_mask(channels: u16) -> i32 {
    match channels {
        0..=2 => 12,  // CHANNEL_OUT_STEREO
        3..=6 => 252, // CHANNEL_OUT_5POINT1
        _ => 6396,    // CHANNEL_OUT_7POINT1_SURROUND
    }
}

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(prio: i32, tag: *const std::ffi::c_char, text: *const std::ffi::c_char) -> i32;
}

/// Writes an info line to Android logcat under `tag`.
pub(super) fn log_info(tag: &std::ffi::CStr, msg: &str) {
    if let Ok(text) = std::ffi::CString::new(msg) {
        // 4 = ANDROID_LOG_INFO
        unsafe { __android_log_write(4, tag.as_ptr(), text.as_ptr()) };
    }
}

/// Output-route decisions go to logcat under `peartube-audio`, so a device's choice can be read back.
fn route_log(msg: &str) {
    log_info(c"peartube-audio", msg);
}

/// `AudioTrack.isDirectPlaybackSupported` (API 29): whether the current route (an HDMI
/// sink, say) plays this format itself. No JavaVM yet or any Java failure answers false,
/// so callers fall back to the mixed stereo path; each answer and failure is logged.
fn direct_playback_supported(encoding: i32, sample_rate: u32, java_mask: i32) -> bool {
    use jni::objects::JValue;
    let what = format!("direct encoding={encoding} rate={sample_rate} mask={java_mask}");
    let Some(vm) = super::surface::SurfaceRegistry::global().java_vm() else {
        route_log(&format!("{what}: no JavaVM yet"));
        return false;
    };
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(e) => {
            route_log(&format!("{what}: attach failed: {e}"));
            return false;
        }
    };
    let supported = env.with_local_frame(8, |env| -> jni::errors::Result<bool> {
        let fb = env.new_object("android/media/AudioFormat$Builder", "()V", &[])?;
        let set = "(I)Landroid/media/AudioFormat$Builder;";
        env.call_method(&fb, "setEncoding", set, &[JValue::Int(encoding)])?;
        env.call_method(&fb, "setSampleRate", set, &[JValue::Int(sample_rate.min(i32::MAX as u32) as i32)])?;
        env.call_method(&fb, "setChannelMask", set, &[JValue::Int(java_mask)])?;
        let format = env.call_method(&fb, "build", "()Landroid/media/AudioFormat;", &[])?.l()?;
        let ab = env.new_object("android/media/AudioAttributes$Builder", "()V", &[])?;
        let set = "(I)Landroid/media/AudioAttributes$Builder;";
        env.call_method(&ab, "setUsage", set, &[JValue::Int(JAVA_USAGE_MEDIA)])?;
        env.call_method(&ab, "setContentType", set, &[JValue::Int(JAVA_CONTENT_TYPE_MOVIE)])?;
        let attrs = env.call_method(&ab, "build", "()Landroid/media/AudioAttributes;", &[])?.l()?;
        env.call_static_method(
            "android/media/AudioTrack",
            "isDirectPlaybackSupported",
            "(Landroid/media/AudioFormat;Landroid/media/AudioAttributes;)Z",
            &[JValue::Object(&format), JValue::Object(&attrs)],
        )?
        .z()
    });
    if env.exception_check().unwrap_or(false) {
        // Prints the Java exception to logcat (System.err) before clearing it.
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    match &supported {
        Ok(yes) => route_log(&format!("{what}: {yes}")),
        Err(e) => route_log(&format!("{what}: JNI error: {e}")),
    }
    supported.unwrap_or(false)
}

pub struct AndroidAudioSink {
    clock: AudioClock,
    sample_rate: u32,
    channels: u16,
    output_channels: u16,
    output_format: PcmFormat,
    mode: AudioOutputMode,
    layout: ChannelLayout,
    mix: Option<StereoMix>,
    /// Source channel per output slot when a 5.1/7.1 layout differs from Android's default order.
    order: Option<[u8; 8]>,
    reorder_buf: Vec<u8>,
    stereo: [f32; 2048],
    iec: Option<Iec61937Packetizer>,
    iec_buf: Vec<u8>,
    iec_carrier_rate: u32,
    iec_carrier_channels: u16,
    suspended: bool,
    /// Set when `request_start()` fails with `Disconnected` / `InvalidState` so
    /// the next write triggers an immediate reopen instead of blocking or
    /// silently stalling.
    needs_reopen: bool,
}

impl AndroidAudioSink {
    pub fn new() -> (Self, Arc<dyn Clock>) {
        let clock = AudioClock { inner: Arc::new(Mutex::new(AudioClockState::new())) };
        let clock_dyn = Arc::new(clock.clone());
        (
            Self {
                clock,
                sample_rate: 0,
                channels: 0,
                output_channels: 0,
                output_format: PcmFormat::F32,
                mode: AudioOutputMode::Auto,
                layout: ChannelLayout::Stereo,
                mix: None,
                order: None,
                reorder_buf: Vec::new(),
                stereo: [0.0; 2048],
                iec: None,
                iec_buf: Vec::new(),
                iec_carrier_rate: 0,
                iec_carrier_channels: 0,
                suspended: false,
                needs_reopen: false,
            },
            clock_dyn,
        )
    }

    pub fn suspend(&mut self) {
        let old = {
            let mut state = self.clock.inner.lock();
            if state.tracker.playing {
                state.observe();
            }
            state.tracker.clear_anchors();
            state.stream.take()
        };
        self.suspended = true;
        self.needs_reopen = false;
        if let Some(stream) = old {
            let _ = stream.0.request_stop();
        }
    }

    pub fn resume(&mut self) -> Result<(), SinkError> {
        self.suspended = false;
        self.needs_reopen = false;
        if let Some(pktzr) = &self.iec {
            let codec = pktzr.codec();
            self.open_iec_stream(codec, self.sample_rate)?;
            return Ok(());
        }
        if self.sample_rate != 0 {
            self.create_pcm_stream(self.sample_rate, self.layout, self.output_format, self.mode)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// Stops and drops the active `AAudioStream` so exclusive HDMI IEC61937
    /// ALSA outputs (`card 0, device 0`) are released before opening a replacement.
    fn close_stream(&self) {
        let old = {
            let mut state = self.clock.inner.lock();
            let old = state.stream.take();
            state.tracker.clear_anchors();
            old
        };
        if let Some(stream) = old {
            let _ = stream.0.request_stop();
        }
    }

    fn flush_iec_in_place(&self) -> bool {
        let existing = {
            let state = self.clock.inner.lock();
            state.stream.clone()
        };
        let Some(stream) = existing else {
            return false;
        };
        let mut st = stream.0.state();
        if matches!(st, AudioStreamState::Starting | AudioStreamState::Started) {
            let _ = stream.0.request_pause();
            st = stream.0.state();
        }
        if st == AudioStreamState::Pausing {
            if let Ok(next) = stream.0.wait_for_state_change(AudioStreamState::Pausing, 80_000_000) {
                st = next;
            }
        }
        let ok = match st {
            AudioStreamState::Open | AudioStreamState::Flushed => true,
            AudioStreamState::Paused | AudioStreamState::Pausing | AudioStreamState::Stopped => {
                if stream.0.request_flush().is_ok() {
                    let _ = stream.0.wait_for_state_change(AudioStreamState::Flushing, 80_000_000);
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if ok {
            let mut state = self.clock.inner.lock();
            let keep_stream = state.stream.take();
            let keep_rate = state.tracker.rate;
            *state = AudioClockState::new();
            state.tracker.rate = keep_rate;
            state.stream = keep_stream;
            route_log(&format!("iec flush in-place ok (prev_state={st:?})"));
        } else {
            route_log(&format!("iec flush in-place fell back (state={st:?})"));
        }
        ok
    }

    fn install_stream(&self, stream: ndk::audio::AudioStream, clock_rate: u32) {
        let old = {
            let mut state = self.clock.inner.lock();
            let old = state.stream.take();
            *state = AudioClockState::new();
            state.tracker.rate = clock_rate;
            state.stream = Some(Arc::new(SendAudioStream(stream)));
            old
        };
        if let Some(stream) = old {
            let _ = stream.0.request_stop();
        }
    }

    fn create_pcm_stream(
        &mut self,
        rate: u32,
        layout: ChannelLayout,
        format: PcmFormat,
        mode: AudioOutputMode,
    ) -> Result<(), SinkError> {
        self.close_stream();
        let channels = layout.channel_count();
        let order = if channels > 2 { android_surround_order(layout) } else { None };
        let multichannel = order.is_some()
            && match mode {
                AudioOutputMode::BitPerfectPcm | AudioOutputMode::Passthrough => true,
                // Auto keeps every channel only where the route plays them directly; elsewhere it folds to stereo.
                AudioOutputMode::Auto => {
                    direct_playback_supported(java_pcm_encoding(format), rate, java_channel_mask(channels))
                }
                AudioOutputMode::Stereo => false,
            };
        if channels > 2 && !multichannel {
            route_log(&format!(
                "pcm {channels}ch {:?} mode={mode:?} android_order={order:?}: folding to stereo",
                layout.positions()
            ));
        }
        self.order = None;

        if matches!(format, PcmFormat::S16 | PcmFormat::S24 | PcmFormat::S32) || multichannel {
            if let Ok(mut b) = AudioStreamBuilder::new() {
                b = b.sample_rate(rate as i32).direction(AudioDirection::Output);
                b = b.performance_mode(MEDIA_PERFORMANCE_MODE);
                let out_ch = if multichannel { channels } else { channels.min(2) };
                b = b.channel_count(i32::from(out_ch));
                let (target_fmt, aaudio_fmt) = if out_ch < channels {
                    (PcmFormat::F32, AudioFormat::PCM_Float)
                } else {
                    match format {
                        PcmFormat::S16 => (PcmFormat::S16, AudioFormat::PCM_I16),
                        PcmFormat::S24 => (PcmFormat::S24, AudioFormat::from(AAUDIO_FORMAT_PCM_I24_PACKED)),
                        PcmFormat::S32 => (PcmFormat::S32, AudioFormat::from(AAUDIO_FORMAT_PCM_I32)),
                        _ => (PcmFormat::F32, AudioFormat::PCM_Float),
                    }
                };
                b = b.format(aaudio_fmt);
                // A stream AAudio opened in another shape would be fed bytes it reads differently.
                let opened = b.open_stream();
                match &opened {
                    Ok(s) => route_log(&format!(
                        "pcm open rate={rate} channels={out_ch} format={aaudio_fmt:?}: got format={:?} channels={}",
                        s.format(),
                        s.channel_count()
                    )),
                    Err(e) => route_log(&format!("pcm open rate={rate} channels={out_ch} format={aaudio_fmt:?}: {e:?}")),
                }
                if let Ok(stream) = opened
                    && stream.format() == aaudio_fmt
                    && stream.channel_count() == i32::from(out_ch)
                {
                    self.output_channels = out_ch;
                    self.output_format = target_fmt;
                    self.mix = if out_ch < channels {
                        Some(StereoMix::new(layout).map_err(|e| SinkError::Fatal(e.into()))?)
                    } else {
                        // Identity orders (5.1) need no copy.
                        self.order = order.filter(|o| o.iter().take(usize::from(channels)).enumerate().any(|(i, &c)| usize::from(c) != i));
                        None
                    };
                    self.install_stream(stream, rate);
                    return Ok(());
                }
            }
        }

        let out_ch = channels.min(2);
        let stream = AudioStreamBuilder::new()
            .map_err(|e| SinkError::Fatal(format!("AAudio builder: {e:?}")))?
            .channel_count(i32::from(out_ch))
            .sample_rate(rate as i32)
            .format(AudioFormat::PCM_Float)
            .direction(AudioDirection::Output)
            .performance_mode(MEDIA_PERFORMANCE_MODE)
            .open_stream()
            .map_err(|e| SinkError::Fatal(format!("AAudio open: {e:?}")))?;
        self.output_channels = out_ch;
        self.output_format = PcmFormat::F32;
        self.mix = if out_ch < channels {
            Some(StereoMix::new(layout).map_err(|e| SinkError::Fatal(e.into()))?)
        } else {
            None
        };
        self.install_stream(stream, rate);
        Ok(())
    }

    fn open_iec_stream(&mut self, codec: Iec61937Codec, source_rate: u32) -> Result<bool, SinkError> {
        self.close_stream();
        let (carrier_rate, carrier_ch) = codec.carrier_shape(source_rate);
        let Ok(mut b) = AudioStreamBuilder::new() else {
            return Ok(false);
        };
        b = b
            .sample_rate(carrier_rate as i32)
            .channel_count(i32::from(carrier_ch))
            .direction(AudioDirection::Output)
            .performance_mode(AudioPerformanceMode::None);
        let iec = AudioFormat::from(AAUDIO_FORMAT_IEC61937);
        let stream = match b.format(iec).open_stream() {
            Ok(s) => s,
            Err(e) => {
                route_log(&format!("iec open {codec:?} rate={carrier_rate} channels={carrier_ch}: {e:?}"));
                return Ok(false);
            }
        };
        route_log(&format!(
            "iec open {codec:?} rate={carrier_rate} channels={carrier_ch}: got format={:?} channels={}",
            stream.format(),
            stream.channel_count()
        ));
        // A stream opened as anything but IEC 61937 would play the bitstream as PCM noise.
        if stream.format() != iec || stream.channel_count() != i32::from(carrier_ch) {
            return Ok(false);
        }
        self.iec_carrier_rate = carrier_rate;
        self.iec_carrier_channels = carrier_ch;
        self.install_stream(stream, carrier_rate);
        Ok(true)
    }

    fn flush_iec_bytes(&mut self, pts: Duration) -> Result<bool, SinkError> {
        if self.iec_buf.is_empty() {
            return Ok(true);
        }
        if self.needs_reopen {
            self.needs_reopen = false;
            return Err(SinkError::Fatal("AAudio IEC61937 stream disconnected on start".into()));
        }
        let (stream, playing) = {
            let state = self.clock.inner.lock();
            (state.stream.clone().ok_or(SinkError::Unavailable)?, state.tracker.playing)
        };
        let frame_bytes = usize::from(self.iec_carrier_channels.max(1)) * 2;
        let frames = self.iec_buf.len() / frame_bytes;
        if frames == 0 {
            return Ok(true);
        }
        let before = stream.0.frames_written();
        let timeout = if playing { 20_000_000 } else { 0 };
        let res = unsafe {
            stream
                .0
                .write(self.iec_buf.as_ptr().cast(), frames as i32, timeout)
        };
        let written = match res {
            Ok(n) => n as usize,
            Err(ndk::audio::AudioError::__Unknown(n)) if n > 0 => n as usize,
            Err(e) => return Err(SinkError::Fatal(format!("AAudio IEC61937 write: {e:?}"))),
        };
        if written == 0 {
            return Ok(false);
        }
        self.iec_buf.drain(..written * frame_bytes);
        let mut state = self.clock.inner.lock();
        let now_ns = current_monotonic_ns();
        if state.tracker.base.is_none() {
            state.tracker.base = Some(pts);
            state.base_frame = before;
            state.base_read_frame = stream.0.frames_read();
            state.tracker.started_ns = now_ns;
        }
        state.tracker.written += written as u64;
        if state.tracker.playing
            && state.tracker.written > state.tracker.resume_written
            && now_ns - state.tracker.started_ns >= 100_000_000
        {
            let buf_frames = stream.0.buffer_size_in_frames().max(0) as f64;
            let est = (state.tracker.written as f64 - buf_frames).max(state.tracker.held_frames);
            state.tracker.write_anchor = Some((est, now_ns));
        }
        Ok(self.iec_buf.is_empty())
    }
}

impl Drop for AndroidAudioSink {
    fn drop(&mut self) {
        // Video may retain the clock after the audio lane exits.
        self.suspend();
    }
}

impl AudioSink for AndroidAudioSink {
    fn open(&mut self, sample_rate: u32, layout: ChannelLayout) -> Result<(), SinkError> {
        self.open_pcm(sample_rate, layout, PcmFormat::F32, AudioOutputMode::Auto)
    }

    fn open_pcm(
        &mut self,
        sample_rate: u32,
        layout: ChannelLayout,
        format: PcmFormat,
        mode: AudioOutputMode,
    ) -> Result<(), SinkError> {
        let channels = layout.channel_count();
        if sample_rate == 0 || sample_rate > i32::MAX as u32 || channels == 0 || channels > 64 {
            return Err(SinkError::Fatal(format!(
                "invalid audio format {sample_rate} Hz / {channels} channels"
            )));
        }
        self.iec = None;
        self.iec_buf.clear();
        self.needs_reopen = false;
        self.sample_rate = sample_rate;
        self.channels = channels;
        self.layout = layout;
        self.mode = mode;
        if !self.suspended {
            self.create_pcm_stream(sample_rate, layout, format, mode)?;
        } else {
            self.output_format = format;
        }
        Ok(())
    }

    fn write(&mut self, pcm: &[f32], pts: Duration) -> Result<usize, SinkError> {
        let channels = self.channels.max(1);
        let bytes = unsafe {
            std::slice::from_raw_parts(pcm.as_ptr().cast::<u8>(), pcm.len() * 4)
        };
        self.write_pcm(
            PcmSlice {
                format: PcmFormat::F32,
                channels,
                data: bytes,
            },
            pts,
        )
    }

    fn write_pcm(&mut self, pcm: PcmSlice<'_>, pts: Duration) -> Result<usize, SinkError> {
        if self.suspended {
            return Err(SinkError::Unavailable);
        }
        if self.needs_reopen {
            self.needs_reopen = false;
            return Err(SinkError::Fatal("AAudio stream disconnected on start".into()));
        }
        let (stream, playing) = {
            let state = self.clock.inner.lock();
            (state.stream.clone().ok_or(SinkError::Unavailable)?, state.tracker.playing)
        };
        let total_frames = pcm.frames();
        if total_frames == 0 {
            return Ok(0);
        }
        let f32_fallback;
        let (ptr, frames): (*const std::ffi::c_void, usize) = if let Some(mix) = &self.mix {
            let n = mix.mix_pcm(pcm, &mut self.stereo);
            (self.stereo.as_ptr().cast(), n)
        } else {
            let (data, width): (&[u8], usize) = if pcm.format == self.output_format {
                (pcm.data, self.output_format.bytes_per_sample())
            } else {
                f32_fallback = pcm.to_f32_vec();
                let bytes = unsafe {
                    std::slice::from_raw_parts(f32_fallback.as_ptr().cast::<u8>(), f32_fallback.len() * 4)
                };
                (bytes, 4)
            };
            if let Some(order) = &self.order {
                self.reorder_buf.clear();
                self.reorder_buf.extend_from_slice(data);
                reorder_interleaved(&mut self.reorder_buf, width, &order[..usize::from(self.channels)]);
                (self.reorder_buf.as_ptr().cast(), total_frames)
            } else {
                (data.as_ptr().cast(), total_frames)
            }
        };
        if frames == 0 {
            return Ok(0);
        }
        let before = stream.0.frames_written();
        let timeout = if playing { 20_000_000 } else { 0 };
        let result = unsafe {
            stream
                .0
                .write(ptr, frames.min(i32::MAX as usize) as i32, timeout)
        };
        let written = match result {
            Ok(n) => n as usize,
            Err(ndk::audio::AudioError::__Unknown(n)) if n > 0 => n as usize,
            Err(e) => return Err(SinkError::Fatal(format!("AAudio write: {e:?}"))),
        };
        let mut state = self.clock.inner.lock();
        let now_ns = current_monotonic_ns();
        if written > 0 && state.tracker.base.is_none() {
            state.tracker.base = Some(pts);
            state.base_frame = before;
            state.base_read_frame = stream.0.frames_read();
            state.tracker.started_ns = now_ns;
        }
        state.tracker.written += written as u64;
        if written > 0
            && state.tracker.playing
            && state.tracker.written > state.tracker.resume_written
            && now_ns - state.tracker.started_ns >= 100_000_000
        {
            let buf_frames = stream.0.buffer_size_in_frames().max(0) as f64;
            let est = (state.tracker.written as f64 - buf_frames).max(state.tracker.held_frames);
            state.tracker.write_anchor = Some((est, now_ns));
        }
        #[cfg(debug_assertions)]
        if super::clock::tracing() {
            if let Ok(ts) = stream.0.timestamp(ndk::audio::Clockid::Monotonic) {
                eprintln!(
                    "ENGINE_SYNC audio base_pts_ns={} base_frame={} written={} frame={} mono_ns={} rate={}",
                    state.tracker.base.unwrap_or_default().as_nanos(),
                    state.base_frame,
                    state.tracker.written,
                    ts.frame_position,
                    ts.time_nanoseconds,
                    state.tracker.rate
                );
            }
        }
        Ok(written)
    }

    fn open_compressed_with_mode(
        &mut self,
        params: &oxideav_core::CodecParameters,
        _first_packet: &[u8],
        mode: AudioOutputMode,
    ) -> Result<bool, SinkError> {
        let auto = mode == AudioOutputMode::Auto;
        if !auto && mode != AudioOutputMode::Passthrough {
            return Ok(false);
        }
        let source_rate = params.sample_rate.unwrap_or(48_000);
        let Some(codec) = Iec61937Codec::from_codec_id(params.codec_id.as_str(), true) else {
            return Ok(false);
        };
        if self.suspended {
            return Ok(false);
        }
        // Auto sends a bitstream only to a route that reports playing it; otherwise the decoder's PCM takes over.
        if auto
            && !direct_playback_supported(
                java_bitstream_encoding(codec),
                source_rate,
                java_channel_mask(params.channels.unwrap_or(2)),
            )
        {
            return Ok(false);
        }
        if !self.open_iec_stream(codec, source_rate)? {
            // Explicit Passthrough may drop DTS-HD to its lossy core; Auto decodes the lossless stream instead.
            if !auto
                && matches!(codec, Iec61937Codec::DtsHd { .. })
                && self.open_iec_stream(Iec61937Codec::DtsCore, source_rate)?
            {
                self.sample_rate = source_rate;
                self.iec = Some(Iec61937Packetizer::new(Iec61937Codec::DtsCore));
                self.iec_buf.clear();
                return Ok(true);
            }
            return Ok(false);
        }
        self.sample_rate = source_rate;
        self.iec = Some(Iec61937Packetizer::new(codec));
        self.iec_buf.clear();
        self.needs_reopen = false;
        Ok(true)
    }

    fn write_packet(&mut self, packet: &[u8], pts: Duration, _frames: u32) -> Result<bool, SinkError> {
        if self.suspended {
            return Err(SinkError::Unavailable);
        }
        if self.needs_reopen {
            self.needs_reopen = false;
            return Err(SinkError::Fatal("AAudio IEC61937 stream disconnected on start".into()));
        }
        if !self.iec_buf.is_empty() && !self.flush_iec_bytes(pts)? {
            return Ok(false);
        }
        let Some(pktzr) = &mut self.iec else {
            return Err(SinkError::Fatal("AAudio IEC61937 sink not open".into()));
        };
        pktzr
            .push_packet(packet, &mut self.iec_buf)
            .map_err(|e| SinkError::Fatal(e.to_string()))?;
        let _ = self.flush_iec_bytes(pts)?;
        Ok(true)
    }

    fn drain(&mut self) -> Result<bool, SinkError> {
        if let Some(pktzr) = &mut self.iec {
            pktzr
                .drain(&mut self.iec_buf)
                .map_err(|e| SinkError::Fatal(e.to_string()))?;
        }
        if !self.iec_buf.is_empty() {
            return self.flush_iec_bytes(Duration::ZERO);
        }
        Ok(true)
    }

    fn play(&mut self) {
        // Every master-clock reader takes the clock state lock: update the
        // state under it, make the platform call after releasing it.
        let stream = {
            let mut state = self.clock.inner.lock();
            if state.tracker.playing { return; }
            let cur_read = state.stream.as_ref().map_or(state.tracker.held_frames, |s| {
                (s.0.frames_read() - state.base_read_frame) as f64
            });
            state.tracker.on_play(current_monotonic_ns(), cur_read);
            state.stream.clone()
        };
        if let Some(stream) = stream {
            let mut res = stream.0.request_start();
            if matches!(res, Err(ndk::audio::AudioError::InvalidState))
                && stream.0.state() == AudioStreamState::Pausing
            {
                let _ = stream.0.wait_for_state_change(AudioStreamState::Pausing, 50_000_000);
                res = stream.0.request_start();
            }
            if let Err(e) = res {
                let st = stream.0.state();
                let already_started = matches!(
                    st,
                    AudioStreamState::Starting | AudioStreamState::Started
                );
                if !already_started {
                    route_log(&format!("play request_start failed: {e:?} (state={st:?})"));
                    let mut state = self.clock.inner.lock();
                    state.tracker.playing = false;
                    state.tracker.resume_anchor = None;
                    self.needs_reopen = true;
                }
            }
        }
    }

    fn pause(&mut self) {
        let stream = {
            let mut state = self.clock.inner.lock();
            if !state.tracker.playing { return; }
            state.observe();
            state.stream.clone()
        };
        // Wait briefly for AAudio's async Pausing -> Paused transition so the
        // hardware drain finishes before we snapshot `held_frames`.
        if let Some(stream) = &stream {
            let _ = stream.0.request_pause();
            if stream.0.state() == AudioStreamState::Pausing {
                let _ = stream.0.wait_for_state_change(AudioStreamState::Pausing, 50_000_000);
            }
        }
        let mut state = self.clock.inner.lock();
        if !state.tracker.playing { return; }
        state.observe();
        if state.tracker.base.is_some() {
            if let Some(stream) = &state.stream {
                let drained = (stream.0.frames_read() - state.base_read_frame) as f64;
                if drained > state.tracker.held_frames {
                    state.tracker.held_frames = drained.min(state.tracker.written as f64);
                }
            }
        }
        state.tracker.on_pause();
    }

    fn flush(&mut self) {
        self.iec_buf.clear();
        self.needs_reopen = false;
        if let Some(pktzr) = &mut self.iec {
            pktzr.reset();
        }
        // Recreating makes seek atomic with respect to AAudio's async state
        // transitions; an old timestamp can never anchor the new samples.
        if self.sample_rate != 0 && !self.suspended {
            let playing = self.clock.inner.lock().tracker.playing;
            // Keep direct HDMI IEC61937 streams open across seeks by flushing in place:
            // closing `[hdmi_raw]` on MediaTek Android TV triggers Dolby MS12 to seize
            // `card 0, device 0` with `[hdmi_raw_tunnel]` before the replacement starts.
            if self.iec.is_some() && self.flush_iec_in_place() {
                if playing {
                    self.play();
                }
                return;
            }
            self.close_stream();
            let reopened = if let Some(pktzr) = &self.iec {
                let codec = pktzr.codec();
                self.open_iec_stream(codec, self.sample_rate).unwrap_or(false)
            } else {
                self.create_pcm_stream(self.sample_rate, self.layout, self.output_format, self.mode)
                    .is_ok()
            };
            if reopened && playing {
                self.play();
            }
        }
    }

    fn clock(&self) -> Arc<dyn Clock> { Arc::new(self.clock.clone()) }

    fn output_channels(&self) -> Option<u16> {
        (self.output_channels > 0).then_some(self.output_channels)
    }
}
