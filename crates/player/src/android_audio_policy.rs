//! Pure Android IEC 61937 passthrough capability decision policy.
//!
//! Kept outside `#[cfg(target_os = "android")]` so host `cargo test` and CI
//! always compile and exercise the HDMI sink / Dolby MS12 routing invariants.

use crate::backend::{AudioOutputMode, PcmFormat, SinkError};
use crate::iec61937::Iec61937Codec;
use std::sync::atomic::{AtomicU64, Ordering};

/// Error reported by Android AAudio PCM writes when no open stream is present.
///
/// While suspended, `Unavailable` tells the engine to wait for platform resume.
/// When active (`!suspended`), a missing stream means `flush()` or `resume()`
/// failed to reopen AAudio (e.g. during a Bluetooth/HDMI route transition) and
/// must route into the engine's reopen-with-retry path instead of spinning in
/// `wait_resumed`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn missing_pcm_stream_error(suspended: bool) -> SinkError {
    if suspended {
        SinkError::Unavailable
    } else {
        SinkError::Fatal("AAudio PCM stream missing while active; reopen required".into())
    }
}

// android.media.AudioFormat.ENCODING_* constants (verified with javap against API 36 android.jar).
pub(crate) const ENCODING_PCM_16BIT: i32 = 2;
pub(crate) const ENCODING_PCM_FLOAT: i32 = 4;
pub(crate) const ENCODING_AC3: i32 = 5;
pub(crate) const ENCODING_E_AC3: i32 = 6;
pub(crate) const ENCODING_DTS: i32 = 7;
pub(crate) const ENCODING_DTS_HD: i32 = 8;
pub(crate) const ENCODING_IEC61937: i32 = 13;
pub(crate) const ENCODING_DOLBY_TRUEHD: i32 = 14;
pub(crate) const ENCODING_E_AC3_JOC: i32 = 18;
pub(crate) const ENCODING_DOLBY_MAT: i32 = 19;
pub(crate) const ENCODING_PCM_24BIT_PACKED: i32 = 21;
pub(crate) const ENCODING_PCM_32BIT: i32 = 22;
pub(crate) const ENCODING_DTS_HD_MA: i32 = 29;

// android.media.AudioDeviceInfo.TYPE_* constants (verified with javap against API 36 android.jar).
#[cfg(test)]
pub(crate) const DEVICE_TYPE_BUILTIN_SPEAKER: i32 = 2;
pub(crate) const DEVICE_TYPE_WIRED_HEADSET: i32 = 3;
pub(crate) const DEVICE_TYPE_WIRED_HEADPHONES: i32 = 4;
pub(crate) const DEVICE_TYPE_LINE_DIGITAL: i32 = 6;
pub(crate) const DEVICE_TYPE_BLUETOOTH_SCO: i32 = 7;
pub(crate) const DEVICE_TYPE_BLUETOOTH_A2DP: i32 = 8;
pub(crate) const DEVICE_TYPE_HDMI: i32 = 9;
pub(crate) const DEVICE_TYPE_HDMI_ARC: i32 = 10;
pub(crate) const DEVICE_TYPE_USB_DEVICE: i32 = 11;
pub(crate) const DEVICE_TYPE_USB_HEADSET: i32 = 22;
pub(crate) const DEVICE_TYPE_HEARING_AID: i32 = 23;
pub(crate) const DEVICE_TYPE_BLE_HEADSET: i32 = 26;
pub(crate) const DEVICE_TYPE_BLE_SPEAKER: i32 = 27;
pub(crate) const DEVICE_TYPE_HDMI_EARC: i32 = 29;

// android.media.AudioProfile.AUDIO_ENCAPSULATION_TYPE_* constants.
pub(crate) const ENCAPSULATION_NONE: i32 = 0;
pub(crate) const ENCAPSULATION_IEC61937: i32 = 1;
#[cfg(test)]
pub(crate) const ENCAPSULATION_PCM: i32 = 2;

// android.media.AudioDescriptor.STANDARD_* constants (verified with javap against API 36 android.jar).
pub(crate) const AUDIO_DESCRIPTOR_STANDARD_EDID: i32 = 1;

/// Interval between periodic live route/EDID capability refreshes while an IEC 61937
/// stream stays open on the same device ID (1 second).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) const IEC_LIVE_RECHECK_INTERVAL_NS: i64 = 1_000_000_000;

const DCA_SYNCWORD_CORE_BE: u32 = 0x7FFE_8001;
const DCA_SYNCWORD_CORE_LE: u32 = 0xFE7F_0180;
const DCA_SYNCWORD_CORE_14B_BE: u32 = 0x1FFF_E800;
const DCA_SYNCWORD_CORE_14B_LE: u32 = 0xFF1F_00E8;
const DCA_SYNCWORD_SUBSTREAM_BYTES: [u8; 4] = [0x64, 0x58, 0x20, 0x25];

/// Maps an [`Iec61937Codec`] to the Android `AudioFormat.ENCODING_*` constant
/// passed to `AudioTrack.isDirectPlaybackSupported`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn java_bitstream_encoding(codec: Iec61937Codec) -> i32 {
    match codec {
        Iec61937Codec::Ac3 => ENCODING_AC3,
        Iec61937Codec::Eac3 => ENCODING_E_AC3,
        Iec61937Codec::DtsCore => ENCODING_DTS,
        Iec61937Codec::DtsHd { .. } => ENCODING_DTS_HD,
        Iec61937Codec::TrueHd => ENCODING_DOLBY_TRUEHD,
    }
}

/// Maps a [`PcmFormat`] to its Android `AudioFormat.ENCODING_PCM_*` constant.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn java_pcm_encoding(format: PcmFormat) -> i32 {
    match format {
        PcmFormat::S16 => ENCODING_PCM_16BIT,
        PcmFormat::S24 => ENCODING_PCM_24BIT_PACKED,
        PcmFormat::S32 => ENCODING_PCM_32BIT,
        _ => ENCODING_PCM_FLOAT,
    }
}

/// Java's `CHANNEL_OUT_*` mask for `channels` (AAudio's channel bits shifted up by two).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn java_channel_mask(channels: u16) -> i32 {
    match channels {
        0..=2 => 12,  // CHANNEL_OUT_STEREO
        3..=6 => 252, // CHANNEL_OUT_5POINT1
        _ => 6396,    // CHANNEL_OUT_7POINT1_SURROUND
    }
}

/// Returns `true` if an `AudioDeviceInfo.getType()` can physically carry IEC 61937 bitstreams.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn is_passthrough_output_device_type(device_type: i32) -> bool {
    matches!(
        device_type,
        DEVICE_TYPE_HDMI | DEVICE_TYPE_HDMI_ARC | DEVICE_TYPE_HDMI_EARC | DEVICE_TYPE_LINE_DIGITAL
    )
}

/// External personal output device types that preempt HDMI media routing on API 29-32
/// where `AudioManager.getDevices(GET_DEVICES_OUTPUTS)` returns all connected sinks.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn is_competing_personal_output_device_type(device_type: i32) -> bool {
    matches!(
        device_type,
        DEVICE_TYPE_WIRED_HEADSET
            | DEVICE_TYPE_WIRED_HEADPHONES
            | DEVICE_TYPE_BLUETOOTH_SCO
            | DEVICE_TYPE_BLUETOOTH_A2DP
            | DEVICE_TYPE_USB_DEVICE
            | DEVICE_TYPE_USB_HEADSET
            | DEVICE_TYPE_HEARING_AID
            | DEVICE_TYPE_BLE_HEADSET
            | DEVICE_TYPE_BLE_SPEAKER
    )
}

/// Returns `true` if `desc` is a CTA-861 EDID Short Audio Descriptor (`STANDARD_EDID`)
/// declaring Audio Format Code 12 (`MAT (MLP)` / Dolby TrueHD) at `source_rate`.
///
/// Per CTA-861, Format Code 12 (`(sad[0] >> 3) & 0x0F == 12`) always includes Dolby TrueHD
/// (MLP) support regardless of whether byte 2 also enables object/channel-based PCM MAT.
fn edid_sad_supports_truehd(desc: &SinkAudioDescriptor, source_rate: u32) -> bool {
    if desc.standard != AUDIO_DESCRIPTOR_STANDARD_EDID || desc.descriptor.len() < 3 {
        return false;
    }
    let format_code = (desc.descriptor[0] >> 3) & 0x0F;
    if format_code != 12 {
        return false;
    }
    let rate_bit = match source_rate {
        32_000 => 1u8 << 0,
        44_100 => 1u8 << 1,
        48_000 => 1u8 << 2,
        88_200 => 1u8 << 3,
        96_000 => 1u8 << 4,
        176_400 => 1u8 << 5,
        192_000 => 1u8 << 6,
        _ => return false,
    };
    (desc.descriptor[1] & rate_bit) != 0
}

/// Sink `AudioFormat.ENCODING_*` values that directly prove physical sink support for `codec`.
///
/// For `TrueHd`, `ENCODING_DOLBY_TRUEHD` directly proves downstream TrueHD support.
/// `ENCODING_DOLBY_MAT` is accepted ONLY when the sink's own CTA-861 EDID `AudioDescriptor`
/// proves Format Code 12 (`MAT (MLP)` / Dolby TrueHD) at `source_rate` — never inferred from
/// a mixport-level `AudioTrack.isDirectPlaybackSupported(ENCODING_DOLBY_TRUEHD)` response.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn sink_encodings_for_codec(
    codec: Iec61937Codec,
    sink_edid_proves_truehd: bool,
) -> &'static [i32] {
    match codec {
        Iec61937Codec::Ac3 => &[ENCODING_AC3],
        Iec61937Codec::Eac3 => &[ENCODING_E_AC3, ENCODING_E_AC3_JOC],
        Iec61937Codec::DtsCore => &[ENCODING_DTS],
        Iec61937Codec::DtsHd { .. } => &[ENCODING_DTS_HD, ENCODING_DTS_HD_MA],
        Iec61937Codec::TrueHd => {
            if sink_edid_proves_truehd {
                &[ENCODING_DOLBY_TRUEHD, ENCODING_DOLBY_MAT]
            } else {
                &[ENCODING_DOLBY_TRUEHD]
            }
        }
    }
}

/// Inspects a first DTS packet to determine whether it carries a DTS-HD extension substream.
///
/// Returns `Some(true)` if an extension substream syncword (`0x64582025`) follows the BE core,
/// `Some(false)` if the packet is native DTS Core only (or non-BE core unsupported by DTS-HD HBR),
/// and `None` if `pkt` is too short or unrecognized.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn dts_packet_has_hd_extension(pkt: &[u8]) -> Option<bool> {
    if pkt.len() < 9 {
        return None;
    }
    let sync = u32::from_be_bytes([pkt[0], pkt[1], pkt[2], pkt[3]]);
    match sync {
        DCA_SYNCWORD_CORE_BE => {
            let be24 = (u32::from(pkt[5]) << 16) | (u32::from(pkt[6]) << 8) | u32::from(pkt[7]);
            let core_size = (((be24 >> 4) & 0x3FFF) as usize) + 1;
            if core_size >= pkt.len() {
                return Some(false);
            }
            let tail = &pkt[core_size..];
            Some(tail.windows(4).any(|w| w == DCA_SYNCWORD_SUBSTREAM_BYTES))
        }
        DCA_SYNCWORD_CORE_LE | DCA_SYNCWORD_CORE_14B_BE | DCA_SYNCWORD_CORE_14B_LE => Some(false),
        _ => None,
    }
}

/// Returns the ordered IEC 61937 codec candidates to probe for `codec_id` under `mode`.
///
/// Native DTS Core streams go straight to `DtsCore` in both `Auto` and `Passthrough`.
/// Lossless DTS-HD (or unknown-packet DTS) streams try `DtsHd` only in `Auto` mode
/// (per `README.md`: `Auto` never drops DTS-HD to its lossy core; it decodes to lossless PCM
/// instead), while explicit `Passthrough` may fall back to verified `DtsCore`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn iec61937_candidates(
    codec_id: &str,
    first_packet: &[u8],
    mode: AudioOutputMode,
) -> Vec<Iec61937Codec> {
    if !matches!(mode, AudioOutputMode::Auto | AudioOutputMode::Passthrough) {
        return Vec::new();
    }
    match codec_id {
        "ac3" => vec![Iec61937Codec::Ac3],
        "eac3" => vec![Iec61937Codec::Eac3],
        "dts" => match dts_packet_has_hd_extension(first_packet) {
            Some(false) => vec![Iec61937Codec::DtsCore],
            Some(true) | None => {
                if mode == AudioOutputMode::Auto {
                    vec![Iec61937Codec::DtsHd { dtshd_rate: 768_000 }]
                } else {
                    vec![
                        Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                        Iec61937Codec::DtsCore,
                    ]
                }
            }
        },
        "truehd" | "mlp" => vec![Iec61937Codec::TrueHd],
        _ => Vec::new(),
    }
}

/// One `android.media.AudioProfile` read from an output `AudioDeviceInfo` (API 31+).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SinkAudioProfile {
    pub format: i32,
    pub encapsulation_type: i32,
    /// Empty means dynamic / any sample rate.
    pub sample_rates: Vec<u32>,
}

/// One `android.media.AudioDescriptor` read from an output `AudioDeviceInfo` (API 31+).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SinkAudioDescriptor {
    pub standard: i32,
    pub descriptor: Vec<u8>,
}

/// Snapshot of one Android output `AudioDeviceInfo` sink.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutputDeviceSnapshot {
    /// `AudioDeviceInfo.getId()` (must be `> 0` to verify opened stream routing).
    pub device_id: i32,
    pub device_type: i32,
    /// `AudioDeviceInfo.getEncodings()` (API 23+).
    pub encodings: Vec<i32>,
    /// `AudioDeviceInfo.getAudioProfiles()` (API 31+); empty on API 29-30.
    pub profiles: Vec<SinkAudioProfile>,
    /// `AudioDeviceInfo.getAudioDescriptors()` (API 31+); empty on API 29-30.
    pub descriptors: Vec<SinkAudioDescriptor>,
}

/// How the output device snapshot list was queried from `AudioManager`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RouteQuerySource {
    /// API 33+ `AudioManager.getAudioDevicesForAttributes(media_attrs)`: active routed sink(s) only.
    ActiveRoute,
    /// API 29-32 fallback `AudioManager.getDevices(GET_DEVICES_OUTPUTS)`: all connected output sinks.
    AllConnectedOutputs,
}

/// Observed Android audio routing probe for one compressed passthrough decision.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PassthroughProbe {
    /// `AudioTrack.isDirectPlaybackSupported(java_bitstream_encoding(codec), source_rate, source_mask)`.
    pub direct_codec_supported: bool,
    /// `AudioTrack.isDirectPlaybackSupported(ENCODING_IEC61937, carrier_rate, carrier_mask)`.
    pub direct_iec61937_supported: bool,
    /// Physical output device(s) from `AudioManager`, or `None` if unavailable.
    pub route_devices: Option<(RouteQuerySource, Vec<OutputDeviceSnapshot>)>,
}

/// Why IEC 61937 passthrough was declined in favor of software PCM decode.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassthroughDeclineReason {
    ModeDisallowsPassthrough,
    SinkQueryUnavailable,
    DirectIec61937Unsupported,
    DirectCodecUnsupported,
    NoPassthroughCapableSink,
    CompetingNonPassthroughRoute,
    SinkLacksVerifiedDeviceId,
    SinkLacksCodecEncoding,
    SinkLacksIec61937Support,
}

/// Outcome of the Android IEC 61937 passthrough policy check.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PassthroughDecision {
    UseIec61937 {
        codec: Iec61937Codec,
        /// Verified positive `AudioDeviceInfo.getId()` values that authorized IEC 61937.
        authorized_device_ids: Vec<i32>,
    },
    FallbackToPcm(PassthroughDeclineReason),
}

/// Action to take when revalidating an open/suspended IEC 61937 stream on resume, seek, or disconnect.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IecReopenAction {
    /// Current stream's device ID is still authorized under live route capabilities;
    /// an in-place flush (or steady playback) may keep it open, or reopen using
    /// `authorized_device_ids` if flush fails.
    KeepExisting {
        authorized_device_ids: Vec<i32>,
    },
    /// Must open (or reopen) an IEC 61937 stream and verify its device ID against `authorized_device_ids`.
    Reopen {
        codec: Iec61937Codec,
        authorized_device_ids: Vec<i32>,
    },
    /// Passthrough is no longer authorized on the active route; switch cleanly to software PCM decode.
    FallbackToPcm(PassthroughDeclineReason),
}

/// Result of checking an open IEC 61937 stream before writing bytes.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveIecCheck {
    /// Stream is healthy, device ID is verified, and live capability check is still fresh.
    Ok,
    /// Must immediately re-query live capabilities and reopen (or fall back to PCM).
    ReopenRequired(&'static str),
    /// Periodic live capability refresh is due even though the device ID is unchanged.
    RefreshCapabilities,
}

/// Evaluates whether an open IEC 61937 stream can write directly, must reopen immediately,
/// or must refresh live sink capabilities even if its `device_id` is unchanged (catching
/// HDMI EDID hot-swaps behind the same port ID).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn check_live_iec_stream(
    needs_reopen: bool,
    stream_device_id: Option<i32>,
    stream_disconnected: bool,
    authorized_device_ids: &[i32],
    now_ns: i64,
    last_verified_ns: i64,
) -> LiveIecCheck {
    if needs_reopen {
        return LiveIecCheck::ReopenRequired("start failed");
    }
    let Some(device_id) = stream_device_id else {
        return LiveIecCheck::ReopenRequired("no active stream");
    };
    if stream_disconnected {
        return LiveIecCheck::ReopenRequired("stream disconnected");
    }
    if !verify_opened_iec_stream_device(device_id, authorized_device_ids) {
        return LiveIecCheck::ReopenRequired("stream routed to unverified or unauthorized device");
    }
    if last_verified_ns <= 0 || now_ns.saturating_sub(last_verified_ns) >= IEC_LIVE_RECHECK_INTERVAL_NS {
        return LiveIecCheck::RefreshCapabilities;
    }
    LiveIecCheck::Ok
}

/// Monotonic stream generation counter so stream replacement detection never
/// relies on `Arc::as_ptr` pointer identity (which can suffer allocator ABA reuse
/// when the old `Arc` is dropped before allocating its replacement).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
static NEXT_STREAM_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Allocates a fresh, strictly monotonic non-zero generation ID for each
/// installed AAudio stream.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn next_stream_generation() -> u64 {
    NEXT_STREAM_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Returns `true` when a live capability refresh installed a new stream (even if
/// its backing allocation reused the old stream's memory address) so the caller
/// must call `play()` on the replacement stream.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn stream_reopened(prev_gen: Option<u64>, next_gen: Option<u64>) -> bool {
    next_gen.is_some() && next_gen != prev_gen
}

/// Returns `true` ONLY when `opened_device_id` is a valid positive `AudioDeviceInfo` ID
/// present in `authorized_device_ids`.
///
/// Missing, zero (`AAUDIO_UNSPECIFIED`), or negative IDs fail closed to PCM so an
/// unverifiable route can never authorize IEC 61937.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn verify_opened_iec_stream_device(
    opened_device_id: i32,
    authorized_device_ids: &[i32],
) -> bool {
    opened_device_id > 0 && authorized_device_ids.contains(&opened_device_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SinkCodecSupport {
    Supported,
    LacksCodec,
    LacksIec61937Carrier,
}

/// Checks whether any explicit `ENCODING_IEC61937` `AudioProfile` on `device` supports
/// IEC 61937 transport at `carrier_rate`.
///
/// Android HALs legitimately report raw `ENCODING_IEC61937` profiles with either
/// `ENCAPSULATION_NONE` (raw IEC 61937 frames) or `ENCAPSULATION_IEC61937`, whereas
/// PCM-encapsulated profiles (`ENCAPSULATION_PCM`) or carrier-rate-restricted profiles
/// are rejected. When no `ENCODING_IEC61937` profile is listed (e.g. API 29-30), returns
/// `true` and relies on `probe.direct_iec61937_supported`.
fn iec61937_container_supports_carrier(device: &OutputDeviceSnapshot, carrier_rate: u32) -> bool {
    let mut saw_iec_profile = false;
    for profile in &device.profiles {
        if profile.format == ENCODING_IEC61937 {
            saw_iec_profile = true;
            let encap_ok = matches!(
                profile.encapsulation_type,
                ENCAPSULATION_NONE | ENCAPSULATION_IEC61937
            );
            let rate_ok =
                profile.sample_rates.is_empty() || profile.sample_rates.contains(&carrier_rate);
            if encap_ok && rate_ok {
                return true;
            }
        }
    }
    !saw_iec_profile
}

/// Evaluates a single physical output sink's profiles/encodings per profile without allowing
/// separate `AudioProfile` entries to combine and bypass a sample-rate, encapsulation, or
/// carrier-rate restriction.
fn evaluate_sink_for_codec(
    device: &OutputDeviceSnapshot,
    codec: Iec61937Codec,
    source_rate: u32,
    carrier_rate: u32,
) -> SinkCodecSupport {
    let sink_edid_proves_truehd = codec == Iec61937Codec::TrueHd
        && device
            .descriptors
            .iter()
            .any(|d| edid_sad_supports_truehd(d, source_rate));
    let want = sink_encodings_for_codec(codec, sink_edid_proves_truehd);
    let container_ok = iec61937_container_supports_carrier(device, carrier_rate);

    let mut saw_codec_profile = false;
    let mut saw_rate_matching_codec = false;
    for profile in &device.profiles {
        if !want.contains(&profile.format) {
            continue;
        }
        saw_codec_profile = true;
        let rate_ok =
            profile.sample_rates.is_empty() || profile.sample_rates.contains(&source_rate);
        if !rate_ok {
            continue;
        }
        saw_rate_matching_codec = true;
        // Require this SAME profile to permit raw or IEC 61937 transport (reject PCM-only
        // encapsulation), and respect any explicit ENCODING_IEC61937 container encapsulation
        // and carrier-rate constraints.
        let encap_ok = matches!(
            profile.encapsulation_type,
            ENCAPSULATION_NONE | ENCAPSULATION_IEC61937
        );
        if encap_ok && container_ok {
            return SinkCodecSupport::Supported;
        }
    }
    if saw_codec_profile {
        return if saw_rate_matching_codec {
            SinkCodecSupport::LacksIec61937Carrier
        } else {
            SinkCodecSupport::LacksCodec
        };
    }

    // API 29-30 (empty `profiles`) or HALs that populate `getEncodings()` only.
    if device.encodings.iter().any(|enc| want.contains(enc)) {
        if container_ok {
            SinkCodecSupport::Supported
        } else {
            SinkCodecSupport::LacksIec61937Carrier
        }
    } else {
        SinkCodecSupport::LacksCodec
    }
}

/// Decides whether `AndroidAudioSink` may open `AAUDIO_FORMAT_IEC61937` for `codec`.
///
/// Never infers IEC 61937 passthrough support from `AudioTrack.isDirectPlaybackSupported`
/// alone (for E-AC-3, TrueHD, or any other codec): Dolby MS12 mixports can answer `true`
/// for raw compressed input while rejecting `AAUDIO_FORMAT_IEC61937` and bypassing to an
/// HDMI sink whose EDID lacks that codec.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn decide_iec61937_passthrough(
    mode: AudioOutputMode,
    codec: Iec61937Codec,
    source_rate: u32,
    probe: &PassthroughProbe,
) -> PassthroughDecision {
    if !matches!(mode, AudioOutputMode::Auto | AudioOutputMode::Passthrough) {
        return PassthroughDecision::FallbackToPcm(
            PassthroughDeclineReason::ModeDisallowsPassthrough,
        );
    }
    let Some((source, devices)) = &probe.route_devices else {
        return PassthroughDecision::FallbackToPcm(
            PassthroughDeclineReason::SinkQueryUnavailable,
        );
    };
    if !probe.direct_iec61937_supported {
        return PassthroughDecision::FallbackToPcm(
            PassthroughDeclineReason::DirectIec61937Unsupported,
        );
    }
    if mode == AudioOutputMode::Auto && !probe.direct_codec_supported {
        return PassthroughDecision::FallbackToPcm(
            PassthroughDeclineReason::DirectCodecUnsupported,
        );
    }

    // Route provenance guard: never let an idle or secondary HDMI device authorize IEC 61937
    // when a non-passthrough route (Bluetooth, speaker, headset) is active or competing.
    match source {
        RouteQuerySource::ActiveRoute => {
            if devices.is_empty() {
                return PassthroughDecision::FallbackToPcm(
                    PassthroughDeclineReason::NoPassthroughCapableSink,
                );
            }
            let any_passthrough = devices
                .iter()
                .any(|d| is_passthrough_output_device_type(d.device_type));
            if !any_passthrough {
                return PassthroughDecision::FallbackToPcm(
                    PassthroughDeclineReason::NoPassthroughCapableSink,
                );
            }
            if devices
                .iter()
                .any(|d| !is_passthrough_output_device_type(d.device_type))
            {
                return PassthroughDecision::FallbackToPcm(
                    PassthroughDeclineReason::CompetingNonPassthroughRoute,
                );
            }
        }
        RouteQuerySource::AllConnectedOutputs => {
            if devices
                .iter()
                .any(|d| is_competing_personal_output_device_type(d.device_type))
            {
                return PassthroughDecision::FallbackToPcm(
                    PassthroughDeclineReason::CompetingNonPassthroughRoute,
                );
            }
        }
    }

    let mut saw_passthrough_sink = false;
    let mut saw_codec_support = false;
    let mut saw_unverifiable_device_id = false;
    let mut authorized_device_ids = Vec::new();
    let (carrier_rate, _carrier_ch) = codec.carrier_shape(source_rate);

    for device in devices {
        if !is_passthrough_output_device_type(device.device_type) {
            continue;
        }
        saw_passthrough_sink = true;
        match evaluate_sink_for_codec(device, codec, source_rate, carrier_rate) {
            SinkCodecSupport::Supported => {
                saw_codec_support = true;
                if device.device_id > 0 {
                    authorized_device_ids.push(device.device_id);
                } else {
                    saw_unverifiable_device_id = true;
                }
            }
            SinkCodecSupport::LacksIec61937Carrier => {
                saw_codec_support = true;
            }
            SinkCodecSupport::LacksCodec => {}
        }
    }

    if !authorized_device_ids.is_empty() {
        return PassthroughDecision::UseIec61937 {
            codec,
            authorized_device_ids,
        };
    }
    if saw_unverifiable_device_id {
        return PassthroughDecision::FallbackToPcm(
            PassthroughDeclineReason::SinkLacksVerifiedDeviceId,
        );
    }
    if !saw_passthrough_sink {
        return PassthroughDecision::FallbackToPcm(
            PassthroughDeclineReason::NoPassthroughCapableSink,
        );
    }
    if !saw_codec_support {
        return PassthroughDecision::FallbackToPcm(
            PassthroughDeclineReason::SinkLacksCodecEncoding,
        );
    }
    PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksIec61937Support)
}

/// Revalidates an active or suspended IEC 61937 passthrough stream on resume, seek, disconnect,
/// or periodic live capability refresh.
///
/// Always re-evaluates live sink capabilities via [`decide_iec61937_passthrough`] first (never
/// trusting a cached device ID alone when EDID/capabilities may have changed behind the same
/// port ID). If `existing_device_id` is `Some(id)` and strictly verified positive in the live
/// `authorized_device_ids`, returns `KeepExisting`; otherwise returns `Reopen` or `FallbackToPcm`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn decide_iec61937_reopen(
    mode: AudioOutputMode,
    codec: Iec61937Codec,
    source_rate: u32,
    existing_device_id: Option<i32>,
    probe: &PassthroughProbe,
) -> IecReopenAction {
    match decide_iec61937_passthrough(mode, codec, source_rate, probe) {
        PassthroughDecision::UseIec61937 {
            codec,
            authorized_device_ids,
        } => {
            if let Some(id) = existing_device_id {
                if verify_opened_iec_stream_device(id, &authorized_device_ids) {
                    return IecReopenAction::KeepExisting {
                        authorized_device_ids,
                    };
                }
            }
            IecReopenAction::Reopen {
                codec,
                authorized_device_ids,
            }
        }
        PassthroughDecision::FallbackToPcm(reason) => IecReopenAction::FallbackToPcm(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LG_HDMI_ID: i32 = 223;
    const AVR_EARC_ID: i32 = 310;
    const SPEAKER_ID: i32 = 2;
    const BT_A2DP_ID: i32 = 44;

    /// CTA-861 Format Code 12 (`MAT (MLP)` / Dolby TrueHD), 8ch (`0x67`), 48 kHz (`0x04`),
    /// Dolby MAT Profile 1 (`0x01`).
    fn truehd_48k_edid_sad() -> SinkAudioDescriptor {
        SinkAudioDescriptor {
            standard: AUDIO_DESCRIPTOR_STANDARD_EDID,
            descriptor: vec![(12 << 3) | 7, 1 << 2, 0x01],
        }
    }

    fn lg_tv_hdmi_sink_without_eac3() -> OutputDeviceSnapshot {
        // Real HDMI sink profile: advertises PCM, MAT, IEC61937 (raw ENCAPSULATION_NONE), AC3,
        // and CTA-861 Format Code 12 EDID SAD for TrueHD @ 48 kHz, but NO E-AC-3 or DTS.
        OutputDeviceSnapshot {
            device_id: LG_HDMI_ID,
            device_type: DEVICE_TYPE_HDMI,
            encodings: vec![
                ENCODING_PCM_16BIT,
                ENCODING_DOLBY_MAT,
                ENCODING_IEC61937,
                ENCODING_AC3,
            ],
            profiles: vec![
                SinkAudioProfile {
                    format: ENCODING_PCM_16BIT,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_DOLBY_MAT,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_IEC61937,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000, 192_000],
                },
                SinkAudioProfile {
                    format: ENCODING_AC3,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
            ],
            descriptors: vec![truehd_48k_edid_sad()],
        }
    }

    fn full_earc_avr_sink() -> OutputDeviceSnapshot {
        OutputDeviceSnapshot {
            device_id: AVR_EARC_ID,
            device_type: DEVICE_TYPE_HDMI_EARC,
            encodings: vec![
                ENCODING_PCM_16BIT,
                ENCODING_IEC61937,
                ENCODING_AC3,
                ENCODING_E_AC3,
                ENCODING_E_AC3_JOC,
                ENCODING_DOLBY_TRUEHD,
                ENCODING_DTS,
                ENCODING_DTS_HD,
            ],
            profiles: vec![
                SinkAudioProfile {
                    format: ENCODING_IEC61937,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000, 192_000],
                },
                SinkAudioProfile {
                    format: ENCODING_AC3,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_E_AC3,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_E_AC3_JOC,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_DOLBY_TRUEHD,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000, 96_000, 192_000],
                },
                SinkAudioProfile {
                    format: ENCODING_DTS,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_DTS_HD,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000, 96_000, 192_000],
                },
            ],
            descriptors: vec![],
        }
    }

    fn make_dts_core_be_packet(core_size: usize) -> Vec<u8> {
        let mut pkt = vec![0u8; core_size.max(16)];
        pkt[0..4].copy_from_slice(&DCA_SYNCWORD_CORE_BE.to_be_bytes());
        let fsize = (core_size - 1) as u32;
        let be24 = (fsize & 0x3FFF) << 4;
        pkt[5] = ((be24 >> 16) & 0xFF) as u8;
        pkt[6] = ((be24 >> 8) & 0xFF) as u8;
        pkt[7] = (be24 & 0xFF) as u8;
        pkt
    }

    #[test]
    fn ms12_direct_eac3_true_but_hdmi_sink_lacks_eac3_must_fallback_to_pcm() {
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![lg_tv_hdmi_sink_without_eac3()],
            )),
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Passthrough,
                Iec61937Codec::Eac3,
                48_000,
                &probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );
    }

    #[test]
    fn missing_or_zero_opened_device_id_fails_closed_to_pcm() {
        assert!(!verify_opened_iec_stream_device(0, &[AVR_EARC_ID]));
        assert!(!verify_opened_iec_stream_device(-1, &[AVR_EARC_ID]));
        assert!(!verify_opened_iec_stream_device(0, &[0]));
        assert!(!verify_opened_iec_stream_device(AVR_EARC_ID, &[]));
        assert!(!verify_opened_iec_stream_device(AVR_EARC_ID, &[0]));
        assert!(verify_opened_iec_stream_device(AVR_EARC_ID, &[AVR_EARC_ID]));

        let mut zero_id_avr = full_earc_avr_sink();
        zero_id_avr.device_id = 0;
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![zero_id_avr])),
        };
        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksVerifiedDeviceId),
        );
    }

    #[test]
    fn live_same_id_capability_refresh_and_downgrade_triggers_pcm_fallback() {
        // 1. Fresh check on healthy unchanged device ID -> Ok.
        assert_eq!(
            check_live_iec_stream(false, Some(LG_HDMI_ID), false, &[LG_HDMI_ID], 500_000_000, 100_000_000),
            LiveIecCheck::Ok,
        );
        // 2. Once recheck interval elapses on the SAME unchanged device ID -> RefreshCapabilities
        //    (must NOT bypass live capability refresh just because device_id is unchanged).
        assert_eq!(
            check_live_iec_stream(
                false,
                Some(LG_HDMI_ID),
                false,
                &[LG_HDMI_ID],
                100_000_000 + IEC_LIVE_RECHECK_INTERVAL_NS,
                100_000_000
            ),
            LiveIecCheck::RefreshCapabilities,
        );
        // 3. Unverified device_id 0 or disconnected stream -> immediate ReopenRequired.
        assert!(matches!(
            check_live_iec_stream(false, Some(0), false, &[LG_HDMI_ID], 200_000_000, 100_000_000),
            LiveIecCheck::ReopenRequired(_)
        ));
        assert!(matches!(
            check_live_iec_stream(false, Some(LG_HDMI_ID), true, &[LG_HDMI_ID], 200_000_000, 100_000_000),
            LiveIecCheck::ReopenRequired(_)
        ));

        // 4. Live capability downgrade behind the SAME port ID 223 (AVR -> LG TV without E-AC-3,
        //    even while MS12 still reports direct_codec_supported = true) revokes IEC 61937.
        let mut same_id_avr = full_earc_avr_sink();
        same_id_avr.device_id = LG_HDMI_ID;
        let initial_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![same_id_avr])),
        };
        assert_eq!(
            decide_iec61937_reopen(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                Some(LG_HDMI_ID),
                &initial_probe,
            ),
            IecReopenAction::KeepExisting {
                authorized_device_ids: vec![LG_HDMI_ID],
            },
        );

        let downgraded_same_id_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![lg_tv_hdmi_sink_without_eac3()],
            )),
        };
        assert_eq!(
            decide_iec61937_reopen(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                Some(LG_HDMI_ID),
                &downgraded_same_id_probe,
            ),
            IecReopenAction::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );
    }

    #[test]
    fn raw_iec_container_profile_with_encapsulation_none_accepted_and_pcm_encap_rejected() {
        // Real Android HALs report raw ENCODING_IEC61937 profiles with ENCAPSULATION_NONE
        // or ENCAPSULATION_IEC61937; both must be accepted.
        for valid_encap in [ENCAPSULATION_NONE, ENCAPSULATION_IEC61937] {
            let sink = OutputDeviceSnapshot {
                device_id: 550,
                device_type: DEVICE_TYPE_HDMI_EARC,
                encodings: vec![ENCODING_PCM_16BIT, ENCODING_IEC61937, ENCODING_E_AC3],
                profiles: vec![
                    SinkAudioProfile {
                        format: ENCODING_IEC61937,
                        encapsulation_type: valid_encap,
                        sample_rates: vec![48_000, 192_000],
                    },
                    SinkAudioProfile {
                        format: ENCODING_E_AC3,
                        encapsulation_type: ENCAPSULATION_NONE,
                        sample_rates: vec![48_000],
                    },
                ],
                descriptors: vec![],
            };
            let probe = PassthroughProbe {
                direct_codec_supported: true,
                direct_iec61937_supported: true,
                route_devices: Some((RouteQuerySource::ActiveRoute, vec![sink])),
            };
            assert_eq!(
                decide_iec61937_passthrough(
                    AudioOutputMode::Auto,
                    Iec61937Codec::Eac3,
                    48_000,
                    &probe
                ),
                PassthroughDecision::UseIec61937 {
                    codec: Iec61937Codec::Eac3,
                    authorized_device_ids: vec![550],
                },
                "ENCODING_IEC61937 profile with encapsulation_type={valid_encap} must be accepted"
            );
        }

        // PCM-encapsulated IEC61937 profile must be rejected.
        let pcm_encap_sink = OutputDeviceSnapshot {
            device_id: 550,
            device_type: DEVICE_TYPE_HDMI_EARC,
            encodings: vec![ENCODING_PCM_16BIT, ENCODING_IEC61937, ENCODING_E_AC3],
            profiles: vec![
                SinkAudioProfile {
                    format: ENCODING_IEC61937,
                    encapsulation_type: ENCAPSULATION_PCM,
                    sample_rates: vec![48_000, 192_000],
                },
                SinkAudioProfile {
                    format: ENCODING_E_AC3,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
            ],
            descriptors: vec![],
        };
        let pcm_encap_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![pcm_encap_sink])),
        };
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                &pcm_encap_probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksIec61937Support),
        );
    }

    #[test]
    fn truehd_requires_downstream_sink_proof_not_generic_direct_playback_supported() {
        // 1. MAT-only sink WITHOUT ENCODING_DOLBY_TRUEHD and WITHOUT CTA-861 Format Code 12 EDID SAD:
        //    Even if AudioTrack.isDirectPlaybackSupported(ENCODING_DOLBY_TRUEHD) answers true
        //    (e.g. mixport/MS12), downstream HDMI sink TrueHD is NOT proven -> MUST decline to PCM
        //    in BOTH Auto and Passthrough!
        let mut mat_without_truehd_proof = lg_tv_hdmi_sink_without_eac3();
        mat_without_truehd_proof.descriptors.clear();
        let unverified_probe = PassthroughProbe {
            direct_codec_supported: true, // mixport claims true, NOT downstream sink proof!
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![mat_without_truehd_proof],
            )),
        };
        for mode in [AudioOutputMode::Auto, AudioOutputMode::Passthrough] {
            assert_eq!(
                decide_iec61937_passthrough(
                    mode,
                    Iec61937Codec::TrueHd,
                    48_000,
                    &unverified_probe
                ),
                PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
                "generic isDirectPlaybackSupported(TRUEHD)=true must NOT substitute for downstream sink TrueHD proof in {mode:?}"
            );
        }

        // 2. MAT-only sink WITH downstream CTA-861 Format Code 12 EDID SAD at 48 kHz:
        //    Accepted at 48 kHz, rejected at 96 kHz (where SAD rate bit is unset).
        let edid_verified_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![lg_tv_hdmi_sink_without_eac3()],
            )),
        };
        for mode in [AudioOutputMode::Auto, AudioOutputMode::Passthrough] {
            assert_eq!(
                decide_iec61937_passthrough(
                    mode,
                    Iec61937Codec::TrueHd,
                    48_000,
                    &edid_verified_probe
                ),
                PassthroughDecision::UseIec61937 {
                    codec: Iec61937Codec::TrueHd,
                    authorized_device_ids: vec![LG_HDMI_ID],
                },
            );
        }
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::TrueHd,
                96_000,
                &edid_verified_probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );
    }

    #[test]
    fn earc_avr_with_full_encodings_supports_all_codecs_in_auto_and_passthrough() {
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![full_earc_avr_sink()])),
        };

        for codec in [
            Iec61937Codec::Ac3,
            Iec61937Codec::Eac3,
            Iec61937Codec::DtsCore,
            Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
            Iec61937Codec::TrueHd,
        ] {
            assert_eq!(
                decide_iec61937_passthrough(AudioOutputMode::Auto, codec, 48_000, &probe),
                PassthroughDecision::UseIec61937 {
                    codec,
                    authorized_device_ids: vec![AVR_EARC_ID],
                },
            );
            assert_eq!(
                decide_iec61937_passthrough(AudioOutputMode::Passthrough, codec, 48_000, &probe),
                PassthroughDecision::UseIec61937 {
                    codec,
                    authorized_device_ids: vec![AVR_EARC_ID],
                },
            );
        }
    }

    #[test]
    fn mixed_active_route_with_bt_or_speaker_and_capable_avr_declines_iec61937() {
        for other_device in [
            OutputDeviceSnapshot {
                device_id: BT_A2DP_ID,
                device_type: DEVICE_TYPE_BLUETOOTH_A2DP,
                encodings: vec![ENCODING_PCM_16BIT],
                profiles: vec![],
                descriptors: vec![],
            },
            OutputDeviceSnapshot {
                device_id: SPEAKER_ID,
                device_type: DEVICE_TYPE_BUILTIN_SPEAKER,
                encodings: vec![ENCODING_PCM_16BIT],
                profiles: vec![],
                descriptors: vec![],
            },
        ] {
            let probe = PassthroughProbe {
                direct_codec_supported: true,
                direct_iec61937_supported: true,
                route_devices: Some((
                    RouteQuerySource::ActiveRoute,
                    vec![other_device, full_earc_avr_sink()],
                )),
            };
            assert_eq!(
                decide_iec61937_passthrough(
                    AudioOutputMode::Auto,
                    Iec61937Codec::Eac3,
                    48_000,
                    &probe
                ),
                PassthroughDecision::FallbackToPcm(
                    PassthroughDeclineReason::CompetingNonPassthroughRoute
                ),
            );
        }
    }

    #[test]
    fn api29_connected_outputs_with_bt_or_wired_headset_declines_even_with_capable_avr() {
        for competing_type in [
            DEVICE_TYPE_BLUETOOTH_A2DP,
            DEVICE_TYPE_WIRED_HEADPHONES,
            DEVICE_TYPE_WIRED_HEADSET,
            DEVICE_TYPE_USB_HEADSET,
            DEVICE_TYPE_BLE_HEADSET,
        ] {
            let probe = PassthroughProbe {
                direct_codec_supported: true,
                direct_iec61937_supported: true,
                route_devices: Some((
                    RouteQuerySource::AllConnectedOutputs,
                    vec![
                        full_earc_avr_sink(),
                        OutputDeviceSnapshot {
                            device_id: 99,
                            device_type: competing_type,
                            encodings: vec![ENCODING_PCM_16BIT],
                            profiles: vec![],
                            descriptors: vec![],
                        },
                    ],
                )),
            };
            assert_eq!(
                decide_iec61937_passthrough(
                    AudioOutputMode::Auto,
                    Iec61937Codec::Eac3,
                    48_000,
                    &probe
                ),
                PassthroughDecision::FallbackToPcm(
                    PassthroughDeclineReason::CompetingNonPassthroughRoute
                ),
            );
        }
    }

    #[test]
    fn api29_hdmi_avr_with_builtin_speaker_authorizes_only_hdmi_device_id() {
        let avr = OutputDeviceSnapshot {
            device_id: AVR_EARC_ID,
            device_type: DEVICE_TYPE_HDMI,
            encodings: vec![
                ENCODING_PCM_16BIT,
                ENCODING_AC3,
                ENCODING_E_AC3,
                ENCODING_DOLBY_TRUEHD,
                ENCODING_DTS,
            ],
            profiles: vec![],
            descriptors: vec![],
        };
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::AllConnectedOutputs,
                vec![
                    OutputDeviceSnapshot {
                        device_id: SPEAKER_ID,
                        device_type: DEVICE_TYPE_BUILTIN_SPEAKER,
                        encodings: vec![ENCODING_PCM_16BIT],
                        profiles: vec![],
                        descriptors: vec![],
                    },
                    avr,
                ],
            )),
        };

        let decision =
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe);
        assert_eq!(
            decision,
            PassthroughDecision::UseIec61937 {
                codec: Iec61937Codec::Eac3,
                authorized_device_ids: vec![AVR_EARC_ID],
            },
        );
        if let PassthroughDecision::UseIec61937 {
            authorized_device_ids,
            ..
        } = decision
        {
            assert!(verify_opened_iec_stream_device(
                AVR_EARC_ID,
                &authorized_device_ids
            ));
            assert!(!verify_opened_iec_stream_device(
                SPEAKER_ID,
                &authorized_device_ids
            ));
            assert!(!verify_opened_iec_stream_device(
                BT_A2DP_ID,
                &authorized_device_ids
            ));
            assert!(!verify_opened_iec_stream_device(
                LG_HDMI_ID,
                &authorized_device_ids
            ));
            assert!(!verify_opened_iec_stream_device(0, &authorized_device_ids));
        }
    }

    #[test]
    fn separate_profiles_cannot_combine_to_bypass_carrier_or_encapsulation_restrictions() {
        let split_encap_sink = OutputDeviceSnapshot {
            device_id: 501,
            device_type: DEVICE_TYPE_HDMI,
            encodings: vec![ENCODING_PCM_16BIT, ENCODING_E_AC3],
            profiles: vec![
                SinkAudioProfile {
                    format: ENCODING_E_AC3,
                    encapsulation_type: ENCAPSULATION_PCM,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_E_AC3,
                    encapsulation_type: ENCAPSULATION_IEC61937,
                    sample_rates: vec![44_100],
                },
            ],
            descriptors: vec![],
        };
        let split_encap_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![split_encap_sink])),
        };
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                &split_encap_probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksIec61937Support),
        );

        let split_carrier_sink = OutputDeviceSnapshot {
            device_id: 502,
            device_type: DEVICE_TYPE_HDMI,
            encodings: vec![ENCODING_PCM_16BIT, ENCODING_IEC61937, ENCODING_E_AC3],
            profiles: vec![
                SinkAudioProfile {
                    format: ENCODING_E_AC3,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_E_AC3,
                    encapsulation_type: ENCAPSULATION_IEC61937,
                    sample_rates: vec![44_100],
                },
                SinkAudioProfile {
                    format: ENCODING_IEC61937,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
            ],
            descriptors: vec![],
        };
        let split_carrier_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![split_carrier_sink])),
        };
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                &split_carrier_probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksIec61937Support),
        );
    }

    #[test]
    fn auto_preserves_lossless_dts_hd_contract_while_allowing_native_dts_core() {
        let native_core_pkt = make_dts_core_be_packet(1024);
        assert_eq!(dts_packet_has_hd_extension(&native_core_pkt), Some(false));
        assert_eq!(
            iec61937_candidates("dts", &native_core_pkt, AudioOutputMode::Auto),
            vec![Iec61937Codec::DtsCore],
        );

        let mut dtshd_pkt = make_dts_core_be_packet(1024);
        dtshd_pkt.extend_from_slice(&DCA_SYNCWORD_SUBSTREAM_BYTES);
        dtshd_pkt.extend_from_slice(&[0u8; 64]);
        assert_eq!(dts_packet_has_hd_extension(&dtshd_pkt), Some(true));
        assert_eq!(
            iec61937_candidates("dts", &dtshd_pkt, AudioOutputMode::Auto),
            vec![Iec61937Codec::DtsHd { dtshd_rate: 768_000 }],
        );
        assert_eq!(
            iec61937_candidates("dts", &dtshd_pkt, AudioOutputMode::Passthrough),
            vec![
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                Iec61937Codec::DtsCore,
            ],
        );

        let dts_core_only_sink = OutputDeviceSnapshot {
            device_id: 610,
            device_type: DEVICE_TYPE_LINE_DIGITAL,
            encodings: vec![ENCODING_PCM_16BIT, ENCODING_IEC61937, ENCODING_DTS],
            profiles: vec![
                SinkAudioProfile {
                    format: ENCODING_IEC61937,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
                SinkAudioProfile {
                    format: ENCODING_DTS,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
            ],
            descriptors: vec![],
        };
        let dtshd_probe = PassthroughProbe {
            direct_codec_supported: false,
            direct_iec61937_supported: false,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![dts_core_only_sink.clone()],
            )),
        };
        let dts_core_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![dts_core_only_sink])),
        };
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                48_000,
                &dtshd_probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::DirectIec61937Unsupported),
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::DtsCore,
                48_000,
                &dts_core_probe
            ),
            PassthroughDecision::UseIec61937 {
                codec: Iec61937Codec::DtsCore,
                authorized_device_ids: vec![610],
            },
        );
    }

    #[test]
    fn route_change_on_resume_or_seek_revalidates_and_falls_back_to_pcm() {
        let avr_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![full_earc_avr_sink()])),
        };
        assert_eq!(
            decide_iec61937_reopen(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                Some(AVR_EARC_ID),
                &avr_probe,
            ),
            IecReopenAction::KeepExisting {
                authorized_device_ids: vec![AVR_EARC_ID],
            },
        );
        assert_eq!(
            decide_iec61937_reopen(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                None,
                &avr_probe,
            ),
            IecReopenAction::Reopen {
                codec: Iec61937Codec::Eac3,
                authorized_device_ids: vec![AVR_EARC_ID],
            },
        );

        let bt_probe = PassthroughProbe {
            direct_codec_supported: false,
            direct_iec61937_supported: false,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![OutputDeviceSnapshot {
                    device_id: BT_A2DP_ID,
                    device_type: DEVICE_TYPE_BLUETOOTH_A2DP,
                    encodings: vec![ENCODING_PCM_16BIT],
                    profiles: vec![],
                    descriptors: vec![],
                }],
            )),
        };
        assert_eq!(
            decide_iec61937_reopen(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                Some(AVR_EARC_ID),
                &bt_probe,
            ),
            IecReopenAction::FallbackToPcm(PassthroughDeclineReason::DirectIec61937Unsupported),
        );

        assert_eq!(
            decide_iec61937_reopen(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                Some(999),
                &avr_probe,
            ),
            IecReopenAction::Reopen {
                codec: Iec61937Codec::Eac3,
                authorized_device_ids: vec![AVR_EARC_ID],
            },
        );
    }

    #[test]
    fn atmos_eac3_joc_and_dts_hd_ma_encodings_are_recognized() {
        let sink = OutputDeviceSnapshot {
            device_id: 700,
            device_type: DEVICE_TYPE_HDMI_EARC,
            encodings: vec![
                ENCODING_PCM_16BIT,
                ENCODING_IEC61937,
                ENCODING_E_AC3_JOC,
                ENCODING_DTS_HD_MA,
            ],
            profiles: vec![],
            descriptors: vec![],
        };
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![sink])),
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::UseIec61937 {
                codec: Iec61937Codec::Eac3,
                authorized_device_ids: vec![700],
            },
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                48_000,
                &probe
            ),
            PassthroughDecision::UseIec61937 {
                codec: Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                authorized_device_ids: vec![700],
            },
        );
    }

    #[test]
    fn direct_iec61937_false_declines_passthrough_even_if_direct_codec_true() {
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: false,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![full_earc_avr_sink()])),
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::DirectIec61937Unsupported),
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Passthrough,
                Iec61937Codec::Eac3,
                48_000,
                &probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::DirectIec61937Unsupported),
        );
    }

    #[test]
    fn sink_query_unavailable_fails_closed_to_pcm() {
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: None,
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkQueryUnavailable),
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Passthrough,
                Iec61937Codec::Eac3,
                48_000,
                &probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkQueryUnavailable),
        );
    }

    #[test]
    fn explicit_pcm_and_stereo_modes_always_decline_passthrough() {
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![full_earc_avr_sink()])),
        };

        for mode in [AudioOutputMode::BitPerfectPcm, AudioOutputMode::Stereo] {
            assert_eq!(
                decide_iec61937_passthrough(mode, Iec61937Codec::Eac3, 48_000, &probe),
                PassthroughDecision::FallbackToPcm(
                    PassthroughDeclineReason::ModeDisallowsPassthrough
                ),
            );
            assert!(iec61937_candidates("eac3", &[], mode).is_empty());
        }
    }

    #[test]
    fn explicit_passthrough_allows_verified_truehd_sink_when_direct_codec_probe_false() {
        let probe = PassthroughProbe {
            direct_codec_supported: false,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![full_earc_avr_sink()])),
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::TrueHd, 48_000, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::DirectCodecUnsupported),
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Passthrough,
                Iec61937Codec::TrueHd,
                48_000,
                &probe
            ),
            PassthroughDecision::UseIec61937 {
                codec: Iec61937Codec::TrueHd,
                authorized_device_ids: vec![AVR_EARC_ID],
            },
        );
    }

    #[test]
    fn codec_profile_with_explicit_iec61937_encapsulation_at_matching_rate_is_accepted() {
        let sink = OutputDeviceSnapshot {
            device_id: 800,
            device_type: DEVICE_TYPE_HDMI_ARC,
            encodings: vec![ENCODING_PCM_16BIT, ENCODING_E_AC3],
            profiles: vec![SinkAudioProfile {
                format: ENCODING_E_AC3,
                encapsulation_type: ENCAPSULATION_IEC61937,
                sample_rates: vec![48_000],
            }],
            descriptors: vec![],
        };
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![sink])),
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::UseIec61937 {
                codec: Iec61937Codec::Eac3,
                authorized_device_ids: vec![800],
            },
        );
    }

    #[test]
    fn codec_profile_sample_rate_mismatch_falls_back_to_pcm() {
        let sink = OutputDeviceSnapshot {
            device_id: 801,
            device_type: DEVICE_TYPE_HDMI,
            encodings: vec![ENCODING_PCM_16BIT, ENCODING_IEC61937, ENCODING_AC3],
            profiles: vec![
                SinkAudioProfile {
                    format: ENCODING_IEC61937,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![],
                },
                SinkAudioProfile {
                    format: ENCODING_AC3,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
                },
            ],
            descriptors: vec![],
        };
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![sink])),
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Ac3, 44_100, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );
    }

    #[test]
    fn active_route_empty_declines_passthrough() {
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![])),
        };
        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::NoPassthroughCapableSink),
        );
    }

    #[test]
    fn stream_generation_reopen_check_always_starts_newly_installed_stream() {
        let g1 = next_stream_generation();
        let g2 = next_stream_generation();
        let g3 = next_stream_generation();
        assert!(g1 > 0 && g1 < g2 && g2 < g3, "stream generations must be strictly monotonic");

        // Unchanged stream (LiveKeepPlaying kept existing stream): do not redundantly restart.
        assert!(!stream_reopened(Some(g1), Some(g1)));

        // Reopened stream (close + install): generation always advances, immune to Arc::as_ptr ABA reuse.
        assert!(stream_reopened(Some(g1), Some(g2)));

        // Stream installed when none was previously active: must start.
        assert!(stream_reopened(None, Some(g3)));

        // Stream closed with no replacement installed: nothing to start.
        assert!(!stream_reopened(Some(g2), None));
        assert!(!stream_reopened(None, None));
    }

    #[test]
    fn missing_pcm_stream_error_routes_active_failures_to_reopen_not_suspend_spin() {
        assert!(matches!(missing_pcm_stream_error(true), SinkError::Unavailable));
        assert!(matches!(missing_pcm_stream_error(false), SinkError::Fatal(_)));
    }
}
