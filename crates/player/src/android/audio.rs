use super::clock::{AudioClock, AudioClockState, SendAudioStream};
use crate::android_audio_policy::{
    check_live_iec_stream, decide_iec61937_passthrough, decide_iec61937_reopen,
    iec61937_candidates, java_bitstream_encoding, java_channel_mask, java_pcm_encoding,
    next_stream_generation, stream_reopened, verify_opened_iec_stream_device, IecReopenAction,
    LiveIecCheck, OutputDeviceSnapshot, PassthroughDecision, PassthroughProbe, RouteQuerySource,
    SinkAudioDescriptor, SinkAudioProfile, ENCODING_IEC61937,
};
use crate::audio_mix::{StereoMix, android_surround_order};
use crate::channel_order::reorder_interleaved;
use crate::backend::{AudioOutputMode, AudioSink, Clock, PcmFormat, PcmSlice, SinkError};
use crate::clock::current_monotonic_ns;
use crate::declick::PcmCallbackShared;
use crate::iec61937::{Iec61937Codec, Iec61937Packetizer};
use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioFormat, AudioPerformanceMode, AudioStreamBuilder,
    AudioStreamState,
};
use oxideav_core::ChannelLayout;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
const JAVA_GET_DEVICES_OUTPUTS: i32 = 2;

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

/// The value of a system property; empty when it is not set.
pub(super) fn system_property(name: &std::ffi::CStr) -> Vec<u8> {
    let mut value = [0; libc::PROP_VALUE_MAX as usize];
    // The call writes at most PROP_VALUE_MAX bytes, with the closing zero.
    unsafe { libc::__system_property_get(name.as_ptr(), value.as_mut_ptr()) };
    value.iter().map(|&byte| byte as u8).take_while(|&byte| byte != 0).collect()
}

/// Output-route decisions go to logcat under `peartube-audio`, so a device's choice can be read back.
fn route_log(msg: &str) {
    log_info(c"peartube-audio", msg);
}

fn clear_jni_exception(env: &mut jni::JNIEnv<'_>) {
    if env.exception_check().unwrap_or(false) {
        // Prints the Java exception to logcat (System.err) before clearing it.
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
}

fn build_media_audio_attributes<'a>(
    env: &mut jni::JNIEnv<'a>,
) -> jni::errors::Result<jni::objects::JObject<'a>> {
    use jni::objects::JValue;
    let ab = env.new_object("android/media/AudioAttributes$Builder", "()V", &[])?;
    let set = "(I)Landroid/media/AudioAttributes$Builder;";
    env.call_method(&ab, "setUsage", set, &[JValue::Int(JAVA_USAGE_MEDIA)])?;
    env.call_method(&ab, "setContentType", set, &[JValue::Int(JAVA_CONTENT_TYPE_MOVIE)])?;
    env.call_method(&ab, "build", "()Landroid/media/AudioAttributes;", &[])?.l()
}

fn read_jint_array(
    env: &mut jni::JNIEnv<'_>,
    obj: jni::objects::JObject<'_>,
) -> jni::errors::Result<Vec<i32>> {
    if obj.is_null() {
        return Ok(Vec::new());
    }
    let arr = jni::objects::JIntArray::from(obj);
    let len = env.get_array_length(&arr)?;
    if len <= 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0i32; len as usize];
    env.get_int_array_region(&arr, 0, &mut buf)?;
    Ok(buf)
}

fn read_output_device_snapshot(
    env: &mut jni::JNIEnv<'_>,
    device: &jni::objects::JObject<'_>,
    sdk_int: i32,
) -> jni::errors::Result<Option<OutputDeviceSnapshot>> {
    use jni::objects::JValue;
    if device.is_null() {
        return Ok(None);
    }
    if !env.call_method(device, "isSink", "()Z", &[])?.z()? {
        return Ok(None);
    }
    let device_id = env.call_method(device, "getId", "()I", &[])?.i()?;
    let device_type = env.call_method(device, "getType", "()I", &[])?.i()?;
    let enc_obj = env.call_method(device, "getEncodings", "()[I", &[])?.l()?;
    let encodings = read_jint_array(env, enc_obj)?;

    let mut profiles = Vec::new();
    let mut descriptors = Vec::new();
    if sdk_int >= 31 {
        let prof_list = env
            .call_method(device, "getAudioProfiles", "()Ljava/util/List;", &[])?
            .l()?;
        if !prof_list.is_null() {
            let prof_len = env.call_method(&prof_list, "size", "()I", &[])?.i()?;
            for j in 0..prof_len {
                let profile = env.with_local_frame(8, |env| -> jni::errors::Result<Option<SinkAudioProfile>> {
                    let p = env
                        .call_method(&prof_list, "get", "(I)Ljava/lang/Object;", &[JValue::Int(j)])?
                        .l()?;
                    if p.is_null() {
                        return Ok(None);
                    }
                    let format = env.call_method(&p, "getFormat", "()I", &[])?.i()?;
                    let encapsulation_type = env
                        .call_method(&p, "getEncapsulationType", "()I", &[])?
                        .i()?;
                    let rates_obj = env.call_method(&p, "getSampleRates", "()[I", &[])?.l()?;
                    let sample_rates = read_jint_array(env, rates_obj)?
                        .into_iter()
                        .filter_map(|r| u32::try_from(r).ok().filter(|&v| v > 0))
                        .collect();
                    Ok(Some(SinkAudioProfile {
                        format,
                        encapsulation_type,
                        sample_rates,
                    }))
                })?;
                if let Some(profile) = profile {
                    profiles.push(profile);
                }
            }
        }
        let desc_list = env
            .call_method(device, "getAudioDescriptors", "()Ljava/util/List;", &[])?
            .l()?;
        if !desc_list.is_null() {
            let desc_len = env.call_method(&desc_list, "size", "()I", &[])?.i()?;
            for j in 0..desc_len {
                let desc = env.with_local_frame(8, |env| -> jni::errors::Result<Option<SinkAudioDescriptor>> {
                    let d = env
                        .call_method(&desc_list, "get", "(I)Ljava/lang/Object;", &[JValue::Int(j)])?
                        .l()?;
                    if d.is_null() {
                        return Ok(None);
                    }
                    let standard = env.call_method(&d, "getStandard", "()I", &[])?.i()?;
                    let bytes_obj = env.call_method(&d, "getDescriptor", "()[B", &[])?.l()?;
                    let descriptor = if bytes_obj.is_null() {
                        Vec::new()
                    } else {
                        env.convert_byte_array(&jni::objects::JByteArray::from(bytes_obj))?
                    };
                    Ok(Some(SinkAudioDescriptor {
                        standard,
                        descriptor,
                    }))
                })?;
                if let Some(desc) = desc {
                    descriptors.push(desc);
                }
            }
        }
    }

    Ok(Some(OutputDeviceSnapshot {
        device_id,
        device_type,
        encodings,
        profiles,
        descriptors,
    }))
}

/// Queries physical output `AudioDeviceInfo` sink capabilities via `AudioManager`.
///
/// Uses `getAudioDevicesForAttributes` on API 33+ (exact active media route) and
/// falls back to `getDevices(GET_DEVICES_OUTPUTS)` on API 29-32. Returns `None`
/// if no `JavaVM` or `AudioManager` is reachable so callers fail closed to PCM.
fn query_output_devices() -> Option<(RouteQuerySource, Vec<OutputDeviceSnapshot>)> {
    use jni::objects::{JObjectArray, JValue};
    let registry = super::surface::SurfaceRegistry::global();
    let Some(vm) = registry.java_vm() else {
        route_log("output devices: no JavaVM yet");
        return None;
    };
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(e) => {
            route_log(&format!("output devices: attach failed: {e}"));
            return None;
        }
    };
    let result = env.with_local_frame(16, |env| -> jni::errors::Result<Option<(RouteQuerySource, Vec<OutputDeviceSnapshot>)>> {
        let current = env.call_static_method(
            "android/app/ActivityThread",
            "currentApplication",
            "()Landroid/app/Application;",
            &[],
        );
        let app_ctx = match current {
            Ok(val) => val.l()?,
            Err(e) => {
                clear_jni_exception(env);
                route_log(&format!("output devices: ActivityThread.currentApplication failed: {e}"));
                return Ok(None);
            }
        };
        if app_ctx.is_null() {
            route_log("output devices: no Android Context available");
            return Ok(None);
        }

        let service_name = env.new_string("audio")?;
        let am = env
            .call_method(
                &app_ctx,
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::Object(&service_name)],
            )?
            .l()?;
        if am.is_null() {
            route_log("output devices: AudioManager service is null");
            return Ok(None);
        }

        let sdk_int = env
            .get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?
            .i()?;

        let mut snapshots = Vec::new();
        if sdk_int >= 33 {
            let attrs = build_media_audio_attributes(env)?;
            let dev_list = env
                .call_method(
                    &am,
                    "getAudioDevicesForAttributes",
                    "(Landroid/media/AudioAttributes;)Ljava/util/List;",
                    &[JValue::Object(&attrs)],
                )?
                .l()?;
            if !dev_list.is_null() {
                let len = env.call_method(&dev_list, "size", "()I", &[])?.i()?;
                for i in 0..len {
                    let snap = env.with_local_frame(12, |env| -> jni::errors::Result<Option<OutputDeviceSnapshot>> {
                        let dev = env
                            .call_method(&dev_list, "get", "(I)Ljava/lang/Object;", &[JValue::Int(i)])?
                            .l()?;
                        read_output_device_snapshot(env, &dev, sdk_int)
                    })?;
                    if let Some(snap) = snap {
                        snapshots.push(snap);
                    }
                }
            }
            Ok(Some((RouteQuerySource::ActiveRoute, snapshots)))
        } else {
            let devs_obj = env
                .call_method(
                    &am,
                    "getDevices",
                    "(I)[Landroid/media/AudioDeviceInfo;",
                    &[JValue::Int(JAVA_GET_DEVICES_OUTPUTS)],
                )?
                .l()?;
            if !devs_obj.is_null() {
                let devs = JObjectArray::from(devs_obj);
                let len = env.get_array_length(&devs)?;
                for i in 0..len {
                    let snap = env.with_local_frame(12, |env| -> jni::errors::Result<Option<OutputDeviceSnapshot>> {
                        let dev = env.get_object_array_element(&devs, i)?;
                        read_output_device_snapshot(env, &dev, sdk_int)
                    })?;
                    if let Some(snap) = snap {
                        snapshots.push(snap);
                    }
                }
            }
            Ok(Some((RouteQuerySource::AllConnectedOutputs, snapshots)))
        }
    });
    clear_jni_exception(&mut env);
    match result {
        Ok(Some((source, snapshots))) => {
            let summary: Vec<String> = snapshots
                .iter()
                .map(|d| {
                    format!(
                        "id={} type={} encs={:?} profiles={} descs={}",
                        d.device_id,
                        d.device_type,
                        d.encodings,
                        d.profiles.len(),
                        d.descriptors.len()
                    )
                })
                .collect();
            route_log(&format!("output devices {source:?}: [{}]", summary.join(", ")));
            Some((source, snapshots))
        }
        Ok(None) => None,
        Err(e) => {
            route_log(&format!("output devices: JNI error: {e}"));
            None
        }
    }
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
        let attrs = build_media_audio_attributes(env)?;
        env.call_static_method(
            "android/media/AudioTrack",
            "isDirectPlaybackSupported",
            "(Landroid/media/AudioFormat;Landroid/media/AudioAttributes;)Z",
            &[JValue::Object(&format), JValue::Object(&attrs)],
        )?
        .z()
    });
    clear_jni_exception(&mut env);
    match &supported {
        Ok(yes) => route_log(&format!("{what}: {yes}")),
        Err(e) => route_log(&format!("{what}: JNI error: {e}")),
    }
    supported.unwrap_or(false)
}

#[derive(Clone, Copy, Debug)]
enum IecRevalidateMode {
    FlushSeek,
    ReopenStream,
    LiveKeepPlaying,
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
    pcm_callback: Option<Arc<PcmCallbackShared>>,
    iec: Option<Iec61937Packetizer>,
    iec_buf: Vec<u8>,
    iec_carrier_rate: u32,
    iec_carrier_channels: u16,
    iec_first_pts: Option<Duration>,
    iec_authorized_device_ids: Vec<i32>,
    iec_last_verified_ns: i64,
    suspended: bool,
    /// Set when `request_start()` fails with `Disconnected` / `InvalidState` so
    /// the next write triggers an immediate revalidated reopen or PCM fallback.
    needs_reopen: bool,
    /// Set when route revalidation on resume/seek/reopen declines IEC 61937 so
    /// the next `write_packet` returns `SinkError::Fallback` for clean PCM recovery.
    iec_fallback_to_pcm: bool,
}
pub(super) fn log_resume_error(err: &SinkError) {
    route_log(&format!("audio resume failed: {err}"));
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
                pcm_callback: None,
                iec: None,
                iec_buf: Vec::new(),
                iec_carrier_rate: 0,
                iec_carrier_channels: 0,
                iec_first_pts: None,
                iec_authorized_device_ids: Vec::new(),
                iec_last_verified_ns: 0,
                suspended: false,
                needs_reopen: false,
                iec_fallback_to_pcm: false,
            },
            clock_dyn,
        )
    }

    pub fn suspend(&mut self) {
        let (old, old_cb) = {
            let mut state = self.clock.inner.lock();
            if state.tracker.playing {
                state.observe();
            }
            state.tracker.clear_anchors();
            state.stream_generation = None;
            let old = state.stream.take();
            let old_cb = state.pcm_callback.take();
            (old, old_cb)
        };
        self.pcm_callback = None;
        self.suspended = true;
        self.needs_reopen = false;
        if let Some(stream) = old {
            close_stream_gracefully(&stream.0, old_cb.as_deref());
        }
    }

    pub fn resume(&mut self) -> Result<(), SinkError> {
        self.suspended = false;
        self.needs_reopen = false;
        if self.iec.is_some() {
            // Revalidate the active route before reopening IEC 61937; if the output
            // changed (e.g. AVR -> TV without E-AC-3 or Bluetooth), mark fallback so
            // the next write_packet cleanly transitions the engine to software PCM.
            let _ = self.reopen_iec_if_authorized(IecRevalidateMode::ReopenStream)?;
            return Ok(());
        }
        if self.sample_rate != 0 {
            if let Err(e) = self.create_pcm_stream(
                self.sample_rate,
                self.layout,
                self.output_format,
                self.mode,
            ) {
                route_log(&format!("pcm resume reopen failed: {e}"));
                self.needs_reopen = true;
                return Err(e);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// Stops and drops the active `AAudioStream` so exclusive HDMI IEC61937
    /// ALSA outputs (`card 0, device 0`) are released before opening a replacement.
    /// Snapshots `held_frames` before clearing the stream so fallback callers can
    /// read the exact last heard position from `clock().now()`.
    fn close_stream(&mut self) {
        let (old, old_cb) = {
            let mut state = self.clock.inner.lock();
            if state.tracker.playing {
                state.observe();
            }
            let old = state.stream.take();
            let old_cb = state.pcm_callback.take();
            state.stream_generation = None;
            state.tracker.clear_anchors();
            (old, old_cb)
        };
        self.pcm_callback = None;
        if let Some(stream) = old {
            close_stream_gracefully(&stream.0, old_cb.as_deref());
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
            let keep_gen = state.stream_generation;
            let keep_rate = state.tracker.rate;
            *state = AudioClockState::new();
            state.tracker.rate = keep_rate;
            state.stream = keep_stream;
            state.stream_generation = keep_gen;
            route_log(&format!("iec flush in-place ok (prev_state={st:?})"));
        } else {
            route_log(&format!("iec flush in-place fell back (state={st:?})"));
        }
        ok
    }

    fn install_stream(
        &mut self,
        stream: ndk::audio::AudioStream,
        clock_rate: u32,
        pcm_callback: Option<Arc<PcmCallbackShared>>,
    ) {
        let (old, old_cb) = {
            let mut state = self.clock.inner.lock();
            let old = state.stream.take();
            let old_cb = state.pcm_callback.take();
            *state = AudioClockState::new();
            state.tracker.rate = clock_rate;
            state.stream = Some(Arc::new(SendAudioStream(stream)));
            state.stream_generation = Some(next_stream_generation());
            state.pcm_callback = pcm_callback.clone();
            (old, old_cb)
        };
        self.pcm_callback = pcm_callback;
        if let Some(stream) = old {
            close_stream_gracefully(&stream.0, old_cb.as_deref());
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

        let bit_perfect = mode == AudioOutputMode::BitPerfectPcm;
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
                let cb_shared = Arc::new(PcmCallbackShared::new(target_fmt, out_ch, rate, bit_perfect));
                b = attach_pcm_callbacks(b, &cb_shared, target_fmt, out_ch);
                // A stream AAudio opened in another shape would be fed bytes it reads differently.
                let opened = b.open_stream();
                match &opened {
                    Ok(s) => route_log(&format!(
                        "pcm cb open rate={rate} channels={out_ch} format={aaudio_fmt:?}: got format={:?} channels={} burst={} cap={}",
                        s.format(),
                        s.channel_count(),
                        s.frames_per_burst(),
                        s.buffer_capacity_in_frames()
                    )),
                    Err(e) => route_log(&format!("pcm cb open rate={rate} channels={out_ch} format={aaudio_fmt:?}: {e:?}")),
                }
                if let Ok(stream) = opened
                    && stream.format() == aaudio_fmt
                    && stream.channel_count() == i32::from(out_ch)
                {
                    tune_callback_buffer(&stream);
                    self.output_channels = out_ch;
                    self.output_format = target_fmt;
                    self.mix = if out_ch < channels {
                        Some(StereoMix::new(layout).map_err(|e| SinkError::Fatal(e.into()))?)
                    } else {
                        // Identity orders (5.1) need no copy.
                        self.order = order.filter(|o| o.iter().take(usize::from(channels)).enumerate().any(|(i, &c)| usize::from(c) != i));
                        None
                    };
                    self.install_stream(stream, rate, Some(cb_shared));
                    return Ok(());
                }
            }
        }

        let out_ch = channels.min(2);
        let cb_shared = Arc::new(PcmCallbackShared::new(PcmFormat::F32, out_ch, rate, bit_perfect));
        let b = AudioStreamBuilder::new()
            .map_err(|e| SinkError::Fatal(format!("AAudio builder: {e:?}")))?
            .channel_count(i32::from(out_ch))
            .sample_rate(rate as i32)
            .format(AudioFormat::PCM_Float)
            .direction(AudioDirection::Output)
            .performance_mode(MEDIA_PERFORMANCE_MODE);
        let stream = attach_pcm_callbacks(b, &cb_shared, PcmFormat::F32, out_ch)
            .open_stream()
            .map_err(|e| SinkError::Fatal(format!("AAudio open: {e:?}")))?;
        tune_callback_buffer(&stream);
        route_log(&format!(
            "pcm cb fallback open rate={rate} channels={out_ch} burst={} buf={} cap={}",
            stream.frames_per_burst(),
            stream.buffer_size_in_frames(),
            stream.buffer_capacity_in_frames()
        ));
        self.output_channels = out_ch;
        self.output_format = PcmFormat::F32;
        self.mix = if out_ch < channels {
            Some(StereoMix::new(layout).map_err(|e| SinkError::Fatal(e.into()))?)
        } else {
            None
        };
        self.install_stream(stream, rate, Some(cb_shared));
        Ok(())
    }

    fn build_iec_probe(
        mode: AudioOutputMode,
        codec: Iec61937Codec,
        source_rate: u32,
        source_channels: u16,
        route_devices: Option<&(RouteQuerySource, Vec<OutputDeviceSnapshot>)>,
    ) -> PassthroughProbe {
        let (carrier_rate, carrier_ch) = codec.carrier_shape(source_rate);
        let direct_codec_supported = if mode == AudioOutputMode::Auto && route_devices.is_some() {
            direct_playback_supported(
                java_bitstream_encoding(codec),
                source_rate,
                java_channel_mask(source_channels),
            )
        } else {
            false
        };
        let direct_iec61937_supported = if route_devices.is_some() {
            direct_playback_supported(
                ENCODING_IEC61937,
                carrier_rate,
                java_channel_mask(carrier_ch),
            )
        } else {
            false
        };
        PassthroughProbe {
            direct_codec_supported,
            direct_iec61937_supported,
            route_devices: route_devices.cloned(),
        }
    }

    fn evaluate_iec_passthrough(
        mode: AudioOutputMode,
        codec: Iec61937Codec,
        source_rate: u32,
        source_channels: u16,
        route_devices: Option<&(RouteQuerySource, Vec<OutputDeviceSnapshot>)>,
    ) -> PassthroughDecision {
        let probe = Self::build_iec_probe(mode, codec, source_rate, source_channels, route_devices);
        let decision = decide_iec61937_passthrough(mode, codec, source_rate, &probe);
        route_log(&format!(
            "iec policy {codec:?} rate={source_rate} ch={source_channels} mode={mode:?} direct_codec={} direct_iec={} => {decision:?}",
            probe.direct_codec_supported,
            probe.direct_iec61937_supported
        ));
        decision
    }

    fn mark_iec_fallback_to_pcm(&mut self, reason: &str) {
        route_log(&format!("iec fallback to pcm: {reason}"));
        self.close_stream();
        self.iec = None;
        self.iec_buf.clear();
        self.iec_first_pts = None;
        self.iec_authorized_device_ids.clear();
        self.iec_last_verified_ns = 0;
        self.sample_rate = 0;
        self.needs_reopen = false;
        self.iec_fallback_to_pcm = true;
    }

    fn reopen_iec_if_authorized(&mut self, revalidate: IecRevalidateMode) -> Result<bool, SinkError> {
        let Some(codec) = self.iec.as_ref().map(|p| p.codec()) else {
            return Ok(false);
        };
        let existing_device_id = match revalidate {
            IecRevalidateMode::FlushSeek | IecRevalidateMode::LiveKeepPlaying => self
                .clock
                .inner
                .lock()
                .stream
                .as_ref()
                .map(|s| s.0.device_id()),
            IecRevalidateMode::ReopenStream => None,
        };
        let route_devices = query_output_devices();
        let probe = Self::build_iec_probe(
            self.mode,
            codec,
            self.sample_rate,
            self.channels.max(2),
            route_devices.as_ref(),
        );
        let action = decide_iec61937_reopen(
            self.mode,
            codec,
            self.sample_rate,
            existing_device_id,
            &probe,
        );
        route_log(&format!(
            "iec revalidate {revalidate:?} {codec:?} rate={} ch={} mode={:?} existing_dev={existing_device_id:?} => {action:?}",
            self.sample_rate,
            self.channels,
            self.mode
        ));
        match action {
            IecReopenAction::KeepExisting {
                authorized_device_ids,
            } => {
                self.iec_authorized_device_ids = authorized_device_ids.clone();
                self.iec_last_verified_ns = current_monotonic_ns();
                if matches!(revalidate, IecRevalidateMode::LiveKeepPlaying) {
                    return Ok(true);
                }
                // Keep direct HDMI IEC61937 streams open across seeks by flushing in place:
                // closing `[hdmi_raw]` on MediaTek Android TV triggers Dolby MS12 to seize
                // `card 0, device 0` with `[hdmi_raw_tunnel]` before the replacement starts.
                if self.flush_iec_in_place() {
                    return Ok(true);
                }
                if self.open_iec_stream(codec, self.sample_rate, &authorized_device_ids)? {
                    return Ok(true);
                }
                self.mark_iec_fallback_to_pcm("reopen after in-place flush fallback failed");
                Ok(false)
            }
            IecReopenAction::Reopen {
                codec,
                authorized_device_ids,
            } => {
                if self.open_iec_stream(codec, self.sample_rate, &authorized_device_ids)? {
                    return Ok(true);
                }
                self.mark_iec_fallback_to_pcm("iec stream reopen failed or device mismatch");
                Ok(false)
            }
            IecReopenAction::FallbackToPcm(reason) => {
                self.mark_iec_fallback_to_pcm(&format!("route declined: {reason:?}"));
                Ok(false)
            }
        }
    }

    fn open_iec_stream(
        &mut self,
        codec: Iec61937Codec,
        source_rate: u32,
        authorized_device_ids: &[i32],
    ) -> Result<bool, SinkError> {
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
        let opened_device_id = stream.device_id();
        route_log(&format!(
            "iec open {codec:?} rate={carrier_rate} channels={carrier_ch}: got format={:?} channels={} device_id={opened_device_id}",
            stream.format(),
            stream.channel_count()
        ));
        // A stream opened as anything but IEC 61937 would play the bitstream as PCM noise.
        if stream.format() != iec || stream.channel_count() != i32::from(carrier_ch) {
            return Ok(false);
        }
        // Verify the opened stream actually routed to one of the policy-authorized sinks.
        if !verify_opened_iec_stream_device(opened_device_id, authorized_device_ids) {
            route_log(&format!(
                "iec open {codec:?} rejected: opened device_id={opened_device_id} not in authorized {authorized_device_ids:?}"
            ));
            drop(stream);
            return Ok(false);
        }
        self.iec_carrier_rate = carrier_rate;
        self.iec_carrier_channels = carrier_ch;
        self.iec_first_pts = None;
        self.iec_authorized_device_ids = authorized_device_ids.to_vec();
        self.iec_last_verified_ns = current_monotonic_ns();
        self.install_stream(stream, carrier_rate, None);
        Ok(true)
    }

    fn ensure_live_iec_stream_verified(&mut self) -> Result<(), SinkError> {
        if self.iec_fallback_to_pcm {
            self.iec_fallback_to_pcm = false;
            return Err(SinkError::Fallback(
                "AAudio IEC61937 route no longer authorized".into(),
            ));
        }
        let (stream_device_id, stream_disconnected) = {
            let state = self.clock.inner.lock();
            match state.stream.as_ref() {
                None => (None, false),
                Some(s) => (
                    Some(s.0.device_id()),
                    s.0.state() == AudioStreamState::Disconnected,
                ),
            }
        };
        let check = check_live_iec_stream(
            self.needs_reopen,
            stream_device_id,
            stream_disconnected,
            &self.iec_authorized_device_ids,
            current_monotonic_ns(),
            self.iec_last_verified_ns,
        );
        match check {
            LiveIecCheck::Ok => Ok(()),
            LiveIecCheck::RefreshCapabilities => {
                let prev_gen = self.clock.inner.lock().stream_generation;
                if !self.reopen_iec_if_authorized(IecRevalidateMode::LiveKeepPlaying)? {
                    self.iec_fallback_to_pcm = false;
                    return Err(SinkError::Fallback(
                        "AAudio IEC61937 live capability refresh declined".into(),
                    ));
                }
                let next_gen = self.clock.inner.lock().stream_generation;
                if stream_reopened(prev_gen, next_gen) {
                    self.play();
                    if self.needs_reopen {
                        self.mark_iec_fallback_to_pcm("reopened IEC61937 stream failed to start");
                        self.iec_fallback_to_pcm = false;
                        return Err(SinkError::Fallback(
                            "AAudio IEC61937 reopened stream failed to start".into(),
                        ));
                    }
                }
                Ok(())
            }
            LiveIecCheck::ReopenRequired(issue) => {
                route_log(&format!("iec live check triggering revalidation: {issue}"));
                self.needs_reopen = false;
                if !self.reopen_iec_if_authorized(IecRevalidateMode::ReopenStream)? {
                    self.iec_fallback_to_pcm = false;
                    return Err(SinkError::Fallback(format!(
                        "AAudio IEC61937 revalidation declined ({issue})"
                    )));
                }
                self.play();
                if self.needs_reopen {
                    self.mark_iec_fallback_to_pcm("reopened IEC61937 stream failed to start");
                    self.iec_fallback_to_pcm = false;
                    return Err(SinkError::Fallback(
                        "AAudio IEC61937 reopened stream failed to start".into(),
                    ));
                }
                Ok(())
            }
        }
    }

    fn flush_iec_bytes(&mut self, pts: Duration) -> Result<bool, SinkError> {
        if self.iec_fallback_to_pcm {
            self.iec_fallback_to_pcm = false;
            return Err(SinkError::Fallback(
                "AAudio IEC61937 route no longer authorized".into(),
            ));
        }
        if self.iec_buf.is_empty() {
            return Ok(true);
        }
        self.ensure_live_iec_stream_verified()?;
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
            Err(e) => {
                self.mark_iec_fallback_to_pcm(&format!("AAudio IEC61937 write failed: {e:?}"));
                self.iec_fallback_to_pcm = false;
                return Err(SinkError::Fallback(format!("AAudio IEC61937 write: {e:?}")));
            }
        };
        if written == 0 {
            return Ok(false);
        }
        self.iec_buf.drain(..written * frame_bytes);
        let mut state = self.clock.inner.lock();
        let now_ns = current_monotonic_ns();
        if state.tracker.base.is_none() {
            state.tracker.base = Some(self.iec_first_pts.take().unwrap_or(pts));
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
        self.iec_first_pts = None;
        self.iec_authorized_device_ids.clear();
        self.iec_last_verified_ns = 0;
        self.needs_reopen = false;
        self.iec_fallback_to_pcm = false;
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
        let (stream, cb, playing) = {
            let state = self.clock.inner.lock();
            let err = || crate::android_audio_policy::missing_pcm_stream_error(self.suspended);
            (
                state.stream.clone().ok_or_else(err)?,
                state.pcm_callback.clone().ok_or_else(err)?,
                state.tracker.playing,
            )
        };
        if cb.is_disconnected() || stream.0.state() == AudioStreamState::Disconnected {
            return Err(SinkError::Fatal("AAudio stream disconnected".into()));
        }
        let total_frames = pcm.frames();
        if total_frames == 0 {
            return Ok(0);
        }
        let f32_fallback;
        let bytes_slice: &[u8] = if let Some(mix) = &self.mix {
            let n = mix.mix_pcm(pcm, &mut self.stereo);
            let byte_len = n * usize::from(self.output_channels.max(1)) * 4;
            unsafe { std::slice::from_raw_parts(self.stereo.as_ptr().cast::<u8>(), byte_len) }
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
                &self.reorder_buf
            } else {
                data
            }
        };
        if bytes_slice.is_empty() {
            return Ok(0);
        }
        let wait_timeout = if playing { Duration::from_millis(20) } else { Duration::ZERO };
        let written = cb.push_bytes(bytes_slice, wait_timeout);
        if cb.is_disconnected() || stream.0.state() == AudioStreamState::Disconnected {
            return Err(SinkError::Fatal("AAudio stream disconnected".into()));
        }
        let mut state = self.clock.inner.lock();
        let now_ns = current_monotonic_ns();
        if written > 0 && state.tracker.base.is_none() {
            state.tracker.base = Some(pts);
            state.tracker.started_ns = now_ns;
        }
        state.tracker.written += written as u64;
        if written > 0
            && state.tracker.playing
            && state.tracker.written > state.tracker.resume_written
            && now_ns - state.tracker.started_ns >= 100_000_000
        {
            let buf_frames = stream.0.buffer_size_in_frames().max(0) as f64 + cb.queued_frames() as f64;
            let est = (state.tracker.written as f64 - buf_frames).max(state.tracker.held_frames);
            state.tracker.write_anchor = Some((est, now_ns));
        }
        #[cfg(debug_assertions)]
        if super::clock::tracing() {
            if let Ok(ts) = stream.0.timestamp(ndk::audio::Clockid::Monotonic) {
                eprintln!(
                    "ENGINE_SYNC audio base_pts_ns={} eff_base={:?} written={} frame={} mono_ns={} rate={}",
                    state.tracker.base.unwrap_or_default().as_nanos(),
                    cb.effective_base_frame(),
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
        first_packet: &[u8],
        mode: AudioOutputMode,
    ) -> Result<bool, SinkError> {
        let candidates = iec61937_candidates(params.codec_id.as_str(), first_packet, mode);
        if candidates.is_empty() || self.suspended {
            return Ok(false);
        }
        let source_rate = params.sample_rate.unwrap_or(48_000);
        let source_channels = params.channels.unwrap_or(2);
        // Verify the physical output sink (HDMI/S/PDIF AudioDeviceInfo) supports this codec
        // and IEC 61937 framing before opening AAUDIO_FORMAT_IEC61937, then verify the opened
        // AAudioStream's actual device ID against the authorized sink IDs.
        let route_devices = query_output_devices();
        let mut chosen = None;
        for candidate in candidates {
            let decision = Self::evaluate_iec_passthrough(
                mode,
                candidate,
                source_rate,
                source_channels,
                route_devices.as_ref(),
            );
            if let PassthroughDecision::UseIec61937 {
                codec,
                authorized_device_ids,
            } = decision
            {
                if self.open_iec_stream(codec, source_rate, &authorized_device_ids)? {
                    chosen = Some(codec);
                    break;
                }
            }
        }
        let Some(chosen) = chosen else {
            return Ok(false);
        };
        self.sample_rate = source_rate;
        self.channels = source_channels;
        self.mode = mode;
        self.iec = Some(Iec61937Packetizer::new(chosen));
        self.iec_buf.clear();
        self.iec_first_pts = None;
        self.needs_reopen = false;
        self.iec_fallback_to_pcm = false;
        Ok(true)
    }

    fn write_packet(&mut self, packet: &[u8], pts: Duration, _frames: u32) -> Result<bool, SinkError> {
        if self.suspended {
            return Err(SinkError::Unavailable);
        }
        self.ensure_live_iec_stream_verified()?;
        if !self.iec_buf.is_empty() && !self.flush_iec_bytes(pts)? {
            return Ok(false);
        }
        let Some(pktzr) = &mut self.iec else {
            return Err(SinkError::Fallback("AAudio IEC61937 sink not open".into()));
        };
        if self.iec_first_pts.is_none() {
            self.iec_first_pts = Some(pts);
        }
        pktzr
            .push_packet(packet, &mut self.iec_buf)
            .map_err(|e| SinkError::Fatal(e.to_string()))?;
        let _ = self.flush_iec_bytes(pts)?;
        Ok(true)
    }

    fn drain(&mut self) -> Result<bool, SinkError> {
        if self.iec_fallback_to_pcm {
            self.iec_fallback_to_pcm = false;
            return Err(SinkError::Fallback(
                "AAudio IEC61937 route no longer authorized on drain".into(),
            ));
        }
        if self.iec.is_some() {
            self.ensure_live_iec_stream_verified()?;
        }
        if let Some(pktzr) = &mut self.iec {
            pktzr
                .drain(&mut self.iec_buf)
                .map_err(|e| SinkError::Fatal(e.to_string()))?;
        }
        if !self.iec_buf.is_empty() {
            return self.flush_iec_bytes(Duration::ZERO);
        }
        if let Some(cb) = &self.pcm_callback {
            cb.set_draining(true);
        }
        Ok(true)
    }

    fn play(&mut self) {
        // Every master-clock reader takes the clock state lock: update the
        // state under it, make the platform call after releasing it.
        let (stream, cb) = {
            let mut state = self.clock.inner.lock();
            if state.tracker.playing { return; }
            let cur_read = match (&state.stream, &state.pcm_callback) {
                (Some(s), Some(cb)) => cb
                    .effective_base_frame()
                    .map_or(state.tracker.held_frames, |eff| (s.0.frames_read() - eff).max(0) as f64),
                (Some(s), None) => (s.0.frames_read() - state.base_read_frame) as f64,
                (None, _) => state.tracker.held_frames,
            };
            state.tracker.on_play(current_monotonic_ns(), cur_read);
            (state.stream.clone(), state.pcm_callback.clone())
        };
        if let Some(cb) = &cb {
            cb.set_playing(true);
        }
        if let Some(stream) = stream {
            let st = stream.0.state();
            if matches!(st, AudioStreamState::Starting | AudioStreamState::Started) {
                return;
            }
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
        let (stream, cb) = {
            let mut state = self.clock.inner.lock();
            if !state.tracker.playing { return; }
            state.observe();
            (state.stream.clone(), state.pcm_callback.clone())
        };
        if let Some(cb) = &cb {
            let running = stream.as_ref().is_some_and(|s| {
                matches!(s.0.state(), AudioStreamState::Starting | AudioStreamState::Started)
            });
            cb.pause_and_wait(running, Duration::from_millis(60));
            if running && let Some(stream) = &stream {
                wait_hardware_fifo_drain(&stream.0, cb, Duration::from_millis(220));
            }
        }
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
                let drained = match &state.pcm_callback {
                    Some(cb) => cb
                        .effective_base_frame()
                        .map_or(state.tracker.held_frames, |eff| (stream.0.frames_read() - eff).max(0) as f64),
                    None => (stream.0.frames_read() - state.base_read_frame) as f64,
                };
                if drained > state.tracker.held_frames {
                    state.tracker.held_frames = drained.min(state.tracker.written as f64);
                }
            }
        }
        state.tracker.on_pause();
    }

    fn flush(&mut self) {
        self.iec_buf.clear();
        self.iec_first_pts = None;
        self.needs_reopen = false;
        if let Some(pktzr) = &mut self.iec {
            pktzr.reset();
        }
        if self.sample_rate != 0 && !self.suspended {
            let playing = self.clock.inner.lock().tracker.playing;
            if self.iec.is_some() {
                // Revalidate the active route on seek before keeping or reopening IEC 61937;
                // if passthrough is no longer authorized, fall back cleanly to software PCM.
                let reopened = self
                    .reopen_iec_if_authorized(IecRevalidateMode::FlushSeek)
                    .unwrap_or(false);
                if reopened && playing {
                    self.play();
                }
                return;
            }
            if let Some(cb) = &self.pcm_callback {
                let live = {
                    let state = self.clock.inner.lock();
                    state.stream.as_ref().is_some_and(|s| {
                        !cb.is_disconnected()
                            && !matches!(
                                s.0.state(),
                                AudioStreamState::Disconnected
                                    | AudioStreamState::Closing
                                    | AudioStreamState::Closed
                                    | AudioStreamState::Uninitialized
                            )
                    })
                };
                if live {
                    // Keep the AAudioStream open across seeks: the callback fades
                    // out pre-seek audio over 12 ms while the producer immediately
                    // feeds post-seek audio into the active ring.
                    cb.flush_seek();
                    let mut state = self.clock.inner.lock();
                    let keep_stream = state.stream.take();
                    let keep_gen = state.stream_generation;
                    let keep_cb = state.pcm_callback.take();
                    let keep_rate = state.tracker.rate;
                    let keep_playing = state.tracker.playing;
                    *state = AudioClockState::new();
                    state.tracker.rate = keep_rate;
                    state.tracker.playing = keep_playing;
                    state.tracker.started_ns = current_monotonic_ns();
                    state.stream = keep_stream;
                    state.stream_generation = keep_gen;
                    state.pcm_callback = keep_cb;
                    route_log(&format!(
                        "pcm flush in-place ok (playing={keep_playing}, underruns={})",
                        cb.underrun_count()
                    ));
                    return;
                }
            }
            self.close_stream();
            match self.create_pcm_stream(
                self.sample_rate,
                self.layout,
                self.output_format,
                self.mode,
            ) {
                Ok(()) => {
                    if playing {
                        self.play();
                    }
                }
                Err(e) => {
                    route_log(&format!("pcm flush reopen failed: {e}"));
                    self.needs_reopen = true;
                }
            }
        }
    }

    fn clock(&self) -> Arc<dyn Clock> { Arc::new(self.clock.clone()) }

    fn confirmed_presentation(&mut self) -> Option<Duration> {
        self.clock.inner.lock().confirmed_presented()
    }

    fn output_channels(&self) -> Option<u16> {
        (self.output_channels > 0).then_some(self.output_channels)
    }
}

fn attach_pcm_callbacks(
    b: AudioStreamBuilder,
    cb_shared: &Arc<PcmCallbackShared>,
    format: PcmFormat,
    channels: u16,
) -> AudioStreamBuilder {
    let frame_bytes = usize::from(channels.max(1)).saturating_mul(format.bytes_per_sample());
    let data_cb = Arc::clone(cb_shared);
    let err_cb = Arc::clone(cb_shared);
    b.data_callback(Box::new(move |_stream, data, num_frames| {
        if num_frames > 0 && !data.is_null() && frame_bytes > 0 {
            let byte_len = (num_frames as usize).saturating_mul(frame_bytes);
            let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<u8>(), byte_len) };
            data_cb.render_callback(out);
        }
        AudioCallbackResult::Continue
    }))
    .error_callback(Box::new(move |_stream, err| {
        route_log(&format!("pcm callback error: {err:?}"));
        err_cb.mark_disconnected();
    }))
}

fn tune_callback_buffer(stream: &ndk::audio::AudioStream) {
    let burst = stream.frames_per_burst();
    let cap = stream.buffer_capacity_in_frames();
    if burst > 0 && cap > 0 {
        let target = burst.saturating_mul(2).min(cap);
        if let Err(e) = stream.set_buffer_size_in_frames(target) {
            route_log(&format!("pcm set_buffer_size({target}) failed: {e:?}"));
        }
    }
}

/// Waits for AAudio's AudioFlinger/hardware FIFO to play past the burst where
/// `data_callback` finished ramping to digital zero. Without draining this FIFO
/// (`frames_read >= frames_written + burst`), `request_pause()` / `request_stop()`
/// halts AudioFlinger while pre-fade audio is still at the DAC, producing a click.
fn wait_hardware_fifo_drain(
    stream: &ndk::audio::AudioStream,
    cb: &PcmCallbackShared,
    max_wait: Duration,
) {
    if !matches!(stream.state(), AudioStreamState::Starting | AudioStreamState::Started) {
        return;
    }
    let burst = i64::from(stream.frames_per_burst().max(1));
    // `pause_and_wait` / `close_and_wait` wakes from inside `data_callback` before
    // AAudio advances `frames_written()` for the burst that just rendered the
    // fade-out + zero tail. Add 1.5 bursts so `target` lies inside the subsequent
    // all-zero region even if `frames_written()` has not yet stepped.
    let target = stream.frames_written().saturating_add(burst + burst / 2);
    let start = Instant::now();
    let deadline = start + max_wait;
    while stream.frames_read() < target {
        if cb.is_disconnected()
            || !matches!(stream.state(), AudioStreamState::Starting | AudioStreamState::Started)
            || Instant::now() >= deadline
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    route_log(&format!(
        "pcm fifo drain {}ms (read={} target={} written={} burst={})",
        start.elapsed().as_millis(),
        stream.frames_read(),
        target,
        stream.frames_written(),
        burst,
    ));
}

/// Ramps any callback PCM stream to silence + emits pure zero bursts and drains
/// the AAudio FIFO before pausing and stopping the `AAudioStream`, preventing
/// step-discontinuity clicks on track skip, suspend, or route switch.
fn close_stream_gracefully(
    stream: &ndk::audio::AudioStream,
    cb: Option<&PcmCallbackShared>,
) {
    let st = stream.state();
    let running = matches!(st, AudioStreamState::Starting | AudioStreamState::Started);
    if let Some(cb) = cb {
        cb.close_and_wait(running, Duration::from_millis(80));
        if running {
            wait_hardware_fifo_drain(stream, cb, Duration::from_millis(220));
        }
    }
    let st = stream.state();
    if matches!(st, AudioStreamState::Starting | AudioStreamState::Started) {
        if let Err(e) = stream.request_pause() {
            route_log(&format!("close_stream request_pause failed: {e:?}"));
        }
        if stream.state() == AudioStreamState::Pausing
            && let Err(e) = stream.wait_for_state_change(AudioStreamState::Pausing, 50_000_000)
        {
            route_log(&format!("close_stream wait Pausing failed: {e:?}"));
        }
    } else if st == AudioStreamState::Pausing
        && let Err(e) = stream.wait_for_state_change(AudioStreamState::Pausing, 50_000_000)
    {
        route_log(&format!("close_stream wait Pausing failed: {e:?}"));
    }
    if let Err(e) = stream.request_stop() {
        route_log(&format!("close_stream request_stop failed: {e:?}"));
    }
}
