//! Pure Android IEC 61937 passthrough capability decision policy.
//!
//! Kept outside `#[cfg(target_os = "android")]` so host `cargo test` and CI
//! always compile and exercise the HDMI sink / Dolby MS12 routing invariants.

#![forbid(unsafe_code)]

use crate::backend::{AudioOutputMode, PcmFormat};
use crate::iec61937::Iec61937Codec;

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

/// Sink `AudioFormat.ENCODING_*` values that prove physical sink support for `codec`.
///
/// TrueHD is transported inside Dolby MAT 2.0 (8ch 192 kHz HBR), and Android TV HDMI
/// sinks commonly report `ENCODING_DOLBY_MAT` alongside EDID `DOLBY TRUEHD(Y)` without
/// emitting a separate `ENCODING_DOLBY_TRUEHD` entry. In `Auto` mode, `direct_codec_supported`
/// (`ENCODING_DOLBY_TRUEHD`) and 8ch 192 kHz `direct_iec61937_supported` still verify TrueHD
/// capability before accepting a MAT-only sink.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn sink_encodings_for_codec(codec: Iec61937Codec) -> &'static [i32] {
    match codec {
        Iec61937Codec::Ac3 => &[ENCODING_AC3],
        Iec61937Codec::Eac3 => &[ENCODING_E_AC3, ENCODING_E_AC3_JOC],
        Iec61937Codec::DtsCore => &[ENCODING_DTS],
        Iec61937Codec::DtsHd { .. } => &[ENCODING_DTS_HD, ENCODING_DTS_HD_MA],
        Iec61937Codec::TrueHd => &[ENCODING_DOLBY_TRUEHD, ENCODING_DOLBY_MAT],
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
/// Native DTS Core streams go straight to `DtsCore` without forcing an HBR `DtsHd` probe.
/// DTS-HD (or unknown-packet DTS) streams try `DtsHd` first and fall back to verified `DtsCore`
/// in both `Auto` and `Passthrough` modes when the sink supports DTS Core but not DTS-HD.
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
            Some(true) | None => vec![
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                Iec61937Codec::DtsCore,
            ],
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

/// Snapshot of one Android output `AudioDeviceInfo` sink.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutputDeviceSnapshot {
    /// `AudioDeviceInfo.getId()` (0 if unavailable).
    pub device_id: i32,
    pub device_type: i32,
    /// `AudioDeviceInfo.getEncodings()` (API 23+).
    pub encodings: Vec<i32>,
    /// `AudioDeviceInfo.getAudioProfiles()` (API 31+); empty on API 29-30.
    pub profiles: Vec<SinkAudioProfile>,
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
    SinkLacksCodecEncoding,
    SinkLacksIec61937Support,
}

/// Outcome of the Android IEC 61937 passthrough policy check.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PassthroughDecision {
    UseIec61937 {
        codec: Iec61937Codec,
        /// Verified `AudioDeviceInfo.getId()` values that authorized IEC 61937.
        authorized_device_ids: Vec<i32>,
    },
    FallbackToPcm(PassthroughDeclineReason),
}

/// Action to take when revalidating an open/suspended IEC 61937 stream on resume, seek, or disconnect.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IecReopenAction {
    /// Current stream's device ID is still authorized; an in-place flush may keep it open,
    /// or reopen using `authorized_device_ids` if in-place flush fails.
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

/// Returns `true` if the `AAudioStream_getDeviceId()` of an opened IEC 61937 stream belongs
/// to the set of sink device IDs authorized by [`decide_iec61937_passthrough`].
///
/// When both `opened_device_id` and `authorized_device_ids` carry non-zero IDs, an exact
/// match is required; otherwise (`opened_device_id <= 0` unspecified by HAL, or no non-zero
/// authorized IDs), mismatch cannot be proven and the stream is accepted.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn verify_opened_iec_stream_device(
    opened_device_id: i32,
    authorized_device_ids: &[i32],
) -> bool {
    if opened_device_id <= 0 {
        return true;
    }
    let has_known_authorized = authorized_device_ids.iter().any(|&id| id > 0);
    if !has_known_authorized {
        return true;
    }
    authorized_device_ids.contains(&opened_device_id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SinkCodecSupport {
    Supported,
    LacksCodec,
    LacksIec61937Carrier,
}

/// Checks whether any explicit `ENCODING_IEC61937` `AudioProfile` on `device` restricts
/// the carrier sample rate. Returns `true` if no `ENCODING_IEC61937` profile is present
/// (relying on `direct_iec61937_supported`) or if at least one accepts `carrier_rate`.
fn iec61937_container_supports_carrier(device: &OutputDeviceSnapshot, carrier_rate: u32) -> bool {
    let mut saw_iec_profile = false;
    for profile in &device.profiles {
        if profile.format == ENCODING_IEC61937 {
            saw_iec_profile = true;
            if profile.sample_rates.is_empty() || profile.sample_rates.contains(&carrier_rate) {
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
    let want = sink_encodings_for_codec(codec);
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
        // encapsulation), and respect any explicit ENCODING_IEC61937 carrier rate constraint.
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
/// Never infers IEC 61937 passthrough support from `isDirectPlaybackSupported(ENCODING_E_AC3)`
/// alone: Dolby MS12 mixports answer `true` for raw `ENCODING_E_AC3` transcoding while rejecting
/// `AAUDIO_FORMAT_IEC61937` and bypassing to an HDMI sink whose EDID lacks E-AC-3.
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
                authorized_device_ids.push(device.device_id);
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

/// Revalidates an active or suspended IEC 61937 passthrough stream on resume, seek, or disconnect.
///
/// If the active route no longer authorizes `codec`, returns `FallbackToPcm` so the sink clears
/// IEC 61937 state and the engine transitions cleanly to software PCM decoding. If `existing_device_id`
/// is `Some(id)` and still authorized, returns `KeepExisting` so an in-place flush can avoid tearing
/// down the hardware stream; otherwise returns `Reopen` with the fresh `authorized_device_ids`.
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

    fn lg_tv_hdmi_sink_without_eac3() -> OutputDeviceSnapshot {
        // Real HDMI sink profile: advertises PCM, MAT, IEC61937, AC3, but NO E-AC-3 or DTS.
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
        }
    }

    fn make_dts_core_be_packet(core_size: usize) -> Vec<u8> {
        let mut pkt = vec![0u8; core_size.max(16)];
        pkt[0..4].copy_from_slice(&DCA_SYNCWORD_CORE_BE.to_be_bytes());
        let fsize = (core_size - 1) as u32;
        // fsize sits in bits [4..18) of the 24-bit big-endian field across bytes 5..8.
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
            "must never open IEC 61937 E-AC-3 when HDMI sink lacks E-AC-3 even if MS12 claims direct E-AC-3"
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Passthrough,
                Iec61937Codec::Eac3,
                48_000,
                &probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
            "explicit Passthrough must also decline E-AC-3 IEC 61937 when HDMI sink lacks E-AC-3"
        );
    }

    #[test]
    fn truehd_mat_only_sink_accepted_when_verified_and_declined_when_unverified() {
        // Real HDMI sink that advertises MAT (Dolby MAT Profile 1) + IEC61937 + AC3 without
        // a separate ENCODING_DOLBY_TRUEHD entry.
        let verified_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![lg_tv_hdmi_sink_without_eac3()],
            )),
        };
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::TrueHd,
                48_000,
                &verified_probe
            ),
            PassthroughDecision::UseIec61937 {
                codec: Iec61937Codec::TrueHd,
                authorized_device_ids: vec![LG_HDMI_ID],
            },
            "verified TrueHD-capable MAT-only sink must be accepted"
        );
        // MAT must never authorize E-AC-3 or DTS on the same sink.
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::Eac3,
                48_000,
                &verified_probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                48_000,
                &verified_probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );

        // If the TV's MAT support is PCM-only (direct ENCODING_DOLBY_TRUEHD is false),
        // Auto mode still rejects TrueHD and decodes losslessly to PCM.
        let mat_pcm_only_probe = PassthroughProbe {
            direct_codec_supported: false,
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![lg_tv_hdmi_sink_without_eac3()],
            )),
        };
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::TrueHd,
                48_000,
                &mat_pcm_only_probe
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::DirectCodecUnsupported),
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
                "Auto must preserve IEC 61937 passthrough for {codec:?} on capable eARC AVR"
            );
            assert_eq!(
                decide_iec61937_passthrough(AudioOutputMode::Passthrough, codec, 48_000, &probe),
                PassthroughDecision::UseIec61937 {
                    codec,
                    authorized_device_ids: vec![AVR_EARC_ID],
                },
                "Passthrough must work for {codec:?} on capable eARC AVR"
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
            },
            OutputDeviceSnapshot {
                device_id: SPEAKER_ID,
                device_type: DEVICE_TYPE_BUILTIN_SPEAKER,
                encodings: vec![ENCODING_PCM_16BIT],
                profiles: vec![],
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
                "mixed active route including non-passthrough device must never authorize IEC 61937"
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
        // If AAudio actually routes to the built-in speaker ID instead of the AVR ID, reject it.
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
            assert!(verify_opened_iec_stream_device(0, &authorized_device_ids));
        }
    }

    #[test]
    fn separate_profiles_cannot_combine_to_bypass_carrier_or_encapsulation_restrictions() {
        // Profile 1 has 48 kHz E-AC-3 with PCM-only encapsulation;
        // Profile 2 has IEC61937 encapsulation but only at 44.1 kHz (not 48 kHz).
        // Neither single profile satisfies 48 kHz IEC 61937, so passthrough must be declined.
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

        // Profile 1 has E-AC-3 (NONE) at 48 kHz; Profile 2 has E-AC-3 (IEC61937) at 44.1 kHz;
        // Profile 3 restricts ENCODING_IEC61937 container to 48 kHz (no 192 kHz carrier).
        // Profile 2 must NOT bypass Profile 3's 48 kHz carrier restriction for 48 kHz E-AC-3.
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
    fn dts_core_in_auto_mode_works_without_forcing_dts_hd_probe() {
        // Native DTS Core packet (no extension substream) goes straight to DtsCore in Auto.
        let native_core_pkt = make_dts_core_be_packet(1024);
        assert_eq!(dts_packet_has_hd_extension(&native_core_pkt), Some(false));
        assert_eq!(
            iec61937_candidates("dts", &native_core_pkt, AudioOutputMode::Auto),
            vec![Iec61937Codec::DtsCore],
            "native DTS Core must not be forced through DTS-HD probe"
        );

        // DTS-HD packet (core + extension substream) tries DtsHd first, then falls back to
        // verified DtsCore in Auto mode when the sink supports DTS Core but not DTS-HD.
        let mut dtshd_pkt = make_dts_core_be_packet(1024);
        dtshd_pkt.extend_from_slice(&DCA_SYNCWORD_SUBSTREAM_BYTES);
        dtshd_pkt.extend_from_slice(&[0u8; 64]);
        assert_eq!(dts_packet_has_hd_extension(&dtshd_pkt), Some(true));
        assert_eq!(
            iec61937_candidates("dts", &dtshd_pkt, AudioOutputMode::Auto),
            vec![
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                Iec61937Codec::DtsCore,
            ],
        );

        // Verify a DTS-Core-only sink (optical/ARC) declines DtsHd and accepts DtsCore in Auto.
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
        // 1. Existing stream on capable eARC AVR remains authorized -> KeepExisting (for in-place flush).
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
        // After suspend (no existing stream), reopen on the still-authorized AVR.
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

        // 2. Output switched from AVR to LG TV (no E-AC-3) -> must fall back to PCM, never reopen IEC61937.
        let lg_probe = PassthroughProbe {
            direct_codec_supported: true, // MS12 still answers true!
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
                Some(AVR_EARC_ID),
                &lg_probe,
            ),
            IecReopenAction::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );

        // 3. Output switched to Bluetooth headphones -> must fall back to PCM.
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

        // 4. Existing stream bound to stale device ID (e.g. hot-swapped to a different capable AVR)
        // must reopen on the new device ID rather than keeping the old stream in place.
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
    fn explicit_passthrough_allows_verified_hdmi_sink_when_direct_codec_probe_false() {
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
}
