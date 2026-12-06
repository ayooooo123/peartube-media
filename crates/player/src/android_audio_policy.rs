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
#[cfg(test)]
pub(crate) const ENCODING_DOLBY_MAT: i32 = 19;
pub(crate) const ENCODING_PCM_24BIT_PACKED: i32 = 21;
pub(crate) const ENCODING_PCM_32BIT: i32 = 22;
pub(crate) const ENCODING_DTS_HD_MA: i32 = 29;

// android.media.AudioDeviceInfo.TYPE_* constants (verified with javap against API 36 android.jar).
#[cfg(test)]
pub(crate) const DEVICE_TYPE_BUILTIN_SPEAKER: i32 = 2;
#[cfg(test)]
pub(crate) const DEVICE_TYPE_WIRED_HEADSET: i32 = 3;
#[cfg(test)]
pub(crate) const DEVICE_TYPE_WIRED_HEADPHONES: i32 = 4;
pub(crate) const DEVICE_TYPE_LINE_DIGITAL: i32 = 6;
#[cfg(test)]
pub(crate) const DEVICE_TYPE_BLUETOOTH_A2DP: i32 = 8;
pub(crate) const DEVICE_TYPE_HDMI: i32 = 9;
pub(crate) const DEVICE_TYPE_HDMI_ARC: i32 = 10;
pub(crate) const DEVICE_TYPE_HDMI_EARC: i32 = 29;

// android.media.AudioProfile.AUDIO_ENCAPSULATION_TYPE_* constants.
#[cfg(test)]
pub(crate) const ENCAPSULATION_NONE: i32 = 0;
pub(crate) const ENCAPSULATION_IEC61937: i32 = 1;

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

/// Sink `AudioFormat.ENCODING_*` values that prove physical sink support for `codec`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn sink_encodings_for_codec(codec: Iec61937Codec) -> &'static [i32] {
    match codec {
        Iec61937Codec::Ac3 => &[ENCODING_AC3],
        Iec61937Codec::Eac3 => &[ENCODING_E_AC3, ENCODING_E_AC3_JOC],
        Iec61937Codec::DtsCore => &[ENCODING_DTS],
        Iec61937Codec::DtsHd { .. } => &[ENCODING_DTS_HD, ENCODING_DTS_HD_MA],
        Iec61937Codec::TrueHd => &[ENCODING_DOLBY_TRUEHD],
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
    SinkLacksCodecEncoding,
    SinkLacksIec61937Support,
}

/// Outcome of the Android IEC 61937 passthrough policy check.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassthroughDecision {
    UseIec61937(Iec61937Codec),
    FallbackToPcm(PassthroughDeclineReason),
}

/// Returns `true` if `device` advertises `codec` at `source_rate`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn sink_supports_codec(
    device: &OutputDeviceSnapshot,
    codec: Iec61937Codec,
    source_rate: u32,
) -> bool {
    let want = sink_encodings_for_codec(codec);
    let mut saw_matching_profile = false;
    for profile in &device.profiles {
        if want.contains(&profile.format) {
            saw_matching_profile = true;
            if profile.sample_rates.is_empty() || profile.sample_rates.contains(&source_rate) {
                return true;
            }
        }
    }
    if saw_matching_profile {
        // The sink advertised this codec in AudioProfiles, but not at `source_rate`.
        return false;
    }
    // API 29-30 (empty `profiles`) or HALs that populate `getEncodings()` only.
    device.encodings.iter().any(|enc| want.contains(enc))
}

/// Returns `true` if `device`'s profiles are compatible with IEC 61937 framing at `carrier_rate`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn sink_supports_iec61937_carrier(
    device: &OutputDeviceSnapshot,
    codec: Iec61937Codec,
    carrier_rate: u32,
) -> bool {
    let want = sink_encodings_for_codec(codec);
    if device.profiles.iter().any(|p| {
        want.contains(&p.format) && p.encapsulation_type == ENCAPSULATION_IEC61937
    }) {
        return true;
    }
    let mut saw_iec_profile = false;
    for profile in &device.profiles {
        if profile.format == ENCODING_IEC61937 {
            saw_iec_profile = true;
            if profile.sample_rates.is_empty() || profile.sample_rates.contains(&carrier_rate) {
                return true;
            }
        }
    }
    if saw_iec_profile {
        return false;
    }
    // No explicit ENCODING_IEC61937 profile restrictions on this device; rely on
    // `probe.direct_iec61937_supported`, which already checked `(ENCODING_IEC61937, carrier_rate, carrier_mask)`.
    true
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
    let Some((_source, devices)) = &probe.route_devices else {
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
    let mut saw_passthrough_sink = false;
    let mut saw_codec_support = false;
    let (carrier_rate, _carrier_ch) = codec.carrier_shape(source_rate);
    for device in devices {
        if !is_passthrough_output_device_type(device.device_type) {
            continue;
        }
        saw_passthrough_sink = true;
        if sink_supports_codec(device, codec, source_rate) {
            saw_codec_support = true;
            if sink_supports_iec61937_carrier(device, codec, carrier_rate) {
                return PassthroughDecision::UseIec61937(codec);
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn lg_tv_hdmi_sink_without_eac3() -> OutputDeviceSnapshot {
        // Real HDMI sink profile: advertises PCM, MAT, IEC61937, AC3, but NO E-AC-3, DTS, or TrueHD.
        OutputDeviceSnapshot {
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

    #[test]
    fn ms12_direct_eac3_true_but_hdmi_sink_lacks_eac3_must_fallback_to_pcm() {
        // Exact Google TV Streamer (Dolby MS12) + LG TV scenario:
        // MS12 answers true to isDirectPlaybackSupported(ENCODING_E_AC3),
        // and hdmi_raw answers true to isDirectPlaybackSupported(ENCODING_IEC61937, 192k),
        // yet HDMI_Sink only advertises PCM, MAT, IEC61937, AC3 (no E-AC-3).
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
    fn lg_tv_still_allows_ac3_passthrough_and_declines_dts_and_truehd() {
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![lg_tv_hdmi_sink_without_eac3()],
            )),
        };

        // AC-3 is genuinely supported by the HDMI sink + IEC61937.
        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Ac3, 48_000, &probe),
            PassthroughDecision::UseIec61937(Iec61937Codec::Ac3),
        );
        // TrueHD must not be inferred from ENCODING_DOLBY_MAT alone.
        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::TrueHd, 48_000, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );
        // DTS / DTS-HD are not in EDID.
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                48_000,
                &probe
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
                PassthroughDecision::UseIec61937(codec),
                "Auto must preserve IEC 61937 passthrough for {codec:?} on capable eARC AVR"
            );
            assert_eq!(
                decide_iec61937_passthrough(AudioOutputMode::Passthrough, codec, 48_000, &probe),
                PassthroughDecision::UseIec61937(codec),
                "Passthrough must work for {codec:?} on capable eARC AVR"
            );
        }
    }

    #[test]
    fn atmos_eac3_joc_and_dts_hd_ma_encodings_are_recognized() {
        let sink = OutputDeviceSnapshot {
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
            PassthroughDecision::UseIec61937(Iec61937Codec::Eac3),
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Auto,
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                48_000,
                &probe
            ),
            PassthroughDecision::UseIec61937(Iec61937Codec::DtsHd { dtshd_rate: 768_000 }),
        );
    }

    #[test]
    fn api29_hdmi_avr_with_encodings_only_and_direct_iec61937_works() {
        // Older Android 10-11 TV boxes populate getEncodings() from EDID without AudioProfiles
        // and sometimes omit ENCODING_IEC61937 from device.getEncodings() while supporting it via
        // AudioTrack.isDirectPlaybackSupported(ENCODING_IEC61937, ...).
        let sink = OutputDeviceSnapshot {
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
                        device_type: DEVICE_TYPE_BUILTIN_SPEAKER,
                        encodings: vec![ENCODING_PCM_16BIT],
                        profiles: vec![],
                    },
                    sink,
                ],
            )),
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::UseIec61937(Iec61937Codec::Eac3),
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
    fn sink_with_iec61937_only_at_48k_declines_192k_eac3_but_allows_48k_ac3() {
        let sink = OutputDeviceSnapshot {
            device_type: DEVICE_TYPE_LINE_DIGITAL,
            encodings: vec![
                ENCODING_PCM_16BIT,
                ENCODING_IEC61937,
                ENCODING_AC3,
                ENCODING_E_AC3,
            ],
            profiles: vec![
                SinkAudioProfile {
                    format: ENCODING_IEC61937,
                    encapsulation_type: ENCAPSULATION_NONE,
                    sample_rates: vec![48_000],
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
            ],
        };
        let probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![sink])),
        };

        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Ac3, 48_000, &probe),
            PassthroughDecision::UseIec61937(Iec61937Codec::Ac3),
        );
        assert_eq!(
            decide_iec61937_passthrough(AudioOutputMode::Auto, Iec61937Codec::Eac3, 48_000, &probe),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksIec61937Support),
        );
    }

    #[test]
    fn sink_query_unavailable_fails_closed_to_pcm() {
        // If AudioManager cannot be queried (no Context / JVM), we must never infer
        // IEC 61937 support from isDirectPlaybackSupported(ENCODING_E_AC3) alone.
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
    fn bluetooth_and_builtin_speakers_never_open_iec61937() {
        for dev_type in [
            DEVICE_TYPE_BUILTIN_SPEAKER,
            DEVICE_TYPE_BLUETOOTH_A2DP,
            DEVICE_TYPE_WIRED_HEADSET,
            DEVICE_TYPE_WIRED_HEADPHONES,
        ] {
            let probe = PassthroughProbe {
                direct_codec_supported: true,
                direct_iec61937_supported: true,
                route_devices: Some((
                    RouteQuerySource::ActiveRoute,
                    vec![OutputDeviceSnapshot {
                        device_type: dev_type,
                        encodings: vec![ENCODING_PCM_16BIT, ENCODING_E_AC3],
                        profiles: vec![],
                    }],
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
                    PassthroughDeclineReason::NoPassthroughCapableSink
                ),
            );
        }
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
        }
    }

    #[test]
    fn explicit_passthrough_allows_verified_hdmi_sink_when_direct_codec_probe_false() {
        // Some Android TV HALs report ENCODING_DOLBY_TRUEHD on the HDMI AudioDeviceInfo
        // and support IEC 61937 HBR, while returning false for isDirectPlaybackSupported(TRUEHD).
        // Auto stays conservative (PCM); explicit Passthrough uses the verified HDMI sink.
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
            PassthroughDecision::UseIec61937(Iec61937Codec::TrueHd),
        );
    }

    #[test]
    fn codec_profile_with_explicit_iec61937_encapsulation_is_accepted() {
        let sink = OutputDeviceSnapshot {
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
            PassthroughDecision::UseIec61937(Iec61937Codec::Eac3),
        );
    }

    #[test]
    fn codec_profile_sample_rate_mismatch_falls_back_to_pcm() {
        let sink = OutputDeviceSnapshot {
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

    #[test]
    fn dts_hd_to_dts_core_fallback_requires_sink_dts_support() {
        // Optical S/PDIF sink supports DTS Core (48 kHz) but not DTS-HD (192 kHz HBR).
        let spdif_dts_core = OutputDeviceSnapshot {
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
        let dts_hd_probe = PassthroughProbe {
            direct_codec_supported: false,
            direct_iec61937_supported: false,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![spdif_dts_core.clone()])),
        };
        let dts_core_probe = PassthroughProbe {
            direct_codec_supported: true,
            direct_iec61937_supported: true,
            route_devices: Some((RouteQuerySource::ActiveRoute, vec![spdif_dts_core])),
        };

        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Passthrough,
                Iec61937Codec::DtsHd { dtshd_rate: 768_000 },
                48_000,
                &dts_hd_probe,
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::DirectIec61937Unsupported),
        );
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Passthrough,
                Iec61937Codec::DtsCore,
                48_000,
                &dts_core_probe,
            ),
            PassthroughDecision::UseIec61937(Iec61937Codec::DtsCore),
        );

        // By contrast, on an HDMI sink without DTS, DTS Core fallback must also be declined.
        let lg_dts_core_probe = PassthroughProbe {
            direct_codec_supported: false,
            direct_iec61937_supported: true,
            route_devices: Some((
                RouteQuerySource::ActiveRoute,
                vec![lg_tv_hdmi_sink_without_eac3()],
            )),
        };
        assert_eq!(
            decide_iec61937_passthrough(
                AudioOutputMode::Passthrough,
                Iec61937Codec::DtsCore,
                48_000,
                &lg_dts_core_probe,
            ),
            PassthroughDecision::FallbackToPcm(PassthroughDeclineReason::SinkLacksCodecEncoding),
        );
    }
}
