//! Dolby Vision keys of the decoder's `MediaFormat`.

use crate::headers::types::DoviConfig;

/// A Dolby Vision profile as `MediaCodecInfo.CodecProfileLevel` names it, for
/// the profiles over HEVC.
pub(crate) fn android_profile(profile: u8) -> Option<i32> {
    match profile {
        4 => Some(0x10),  // DolbyVisionProfileDvheDtr
        5 => Some(0x20),  // DolbyVisionProfileDvheStn
        7 => Some(0x80),  // DolbyVisionProfileDvheDtb
        8 => Some(0x100), // DolbyVisionProfileDvheSt
        _ => None,
    }
}

/// A Dolby Vision level as `MediaCodecInfo.CodecProfileLevel` names it: 1
/// (`DolbyVisionLevelHd24`) to 12 (`DolbyVisionLevel8k60`), one bit each.
/// Android has no name for level 13.
fn android_level(level: u8) -> Option<i32> {
    (1..=12).contains(&level).then(|| 1 << (level - 1))
}

/// `profile` and `level` for a decoder that offers up to `max_level` (0: it
/// does not say).
pub(crate) fn profile_level_keys(dovi: &DoviConfig, max_level: i32) -> Vec<(&'static str, i32)> {
    let level = android_level(dovi.level)
        .map(|level| if max_level > 0 { level.min(max_level) } else { level });
    android_profile(dovi.profile)
        .map(|profile| ("profile", profile))
        .into_iter()
        .chain(level.map(|level| ("level", level)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::codec::{Framing, apply_dovi, build_dovi_record, parse_dovi_record};
    use crate::headers::types::{VideoCodec, VideoConfig, VideoRange};

    /// What a decoder gets for a stream whose container has this record.
    fn stream(profile: u8, level: u8, compat: u8) -> DoviConfig {
        let mut config = VideoConfig {
            codec: VideoCodec::Hevc,
            width: 3840,
            height: 1600,
            record: Vec::new(),
            nal_length_size: 4,
            range: VideoRange::Pq,
            colour: None,
            mastering_display: None,
            content_light: None,
            pixel_aspect: None,
            frame_rate: Some(24_000.0 / 1_001.0),
            reorder_depth: 2,
            dovi: None,
        };
        let record = build_dovi_record(profile, level, true, profile == 7, true, compat);
        apply_dovi(&mut config, Some(&record), &[], Framing::LengthPrefixed(4));
        config.dovi.expect("a Dolby Vision stream")
    }

    #[test]
    fn profiles_5_7_and_8_get_the_keys_of_the_stream_the_decoder_sees() {
        const DVHE_STN: i32 = 0x20;
        const DVHE_ST: i32 = 0x100;
        const UHD24: i32 = 0x20;
        for (container, profile, sent, compat) in [
            ((5, 6, 0), DVHE_STN, 5, 0),
            // The enhancement layer is removed and the RPU rewritten to 8.1.
            ((7, 6, 6), DVHE_ST, 8, 1),
            ((8, 6, 1), DVHE_ST, 8, 1),
            ((8, 6, 4), DVHE_ST, 8, 4),
        ] {
            let dovi = stream(container.0, container.1, container.2);
            assert_eq!(
                profile_level_keys(&dovi, 0x100),
                [("profile", profile), ("level", UHD24)],
                "container {container:?}"
            );
            // csd-2, the dvcC or dvvC record, names the same stream.
            let (record_profile, record_level, record_compat, record) =
                parse_dovi_record(&dovi.record).unwrap();
            assert_eq!((record_profile, record_level, record_compat), (sent, 6, compat));
            assert_eq!(record[3] & 0b010, 0, "container {container:?}: no enhancement layer");
        }
    }

    #[test]
    fn the_level_stays_within_the_decoder_and_android() {
        let uhd60 = stream(8, 9, 1);
        assert_eq!(profile_level_keys(&uhd60, 0x40), [("profile", 0x100), ("level", 0x40)]);
        assert_eq!(profile_level_keys(&uhd60, 0), [("profile", 0x100), ("level", 0x100)]);
        assert_eq!(profile_level_keys(&stream(8, 13, 1), 0), [("profile", 0x100)]);
    }
}
