//! Turns one demuxed packet into the bytes of one MediaCodec input buffer.

use std::borrow::Cow;
use std::time::Duration;

use super::stamps::InputStamps;
use crate::annexb::convert_packet_to_annex_b;
pub use crate::headers::codec::Framing;
use crate::headers::codec::{extract_nals, push_nal, strip_hdr10_plus};
use crate::headers::dovi_rpu::rewrite_p7_packet_to_p81;

/// How the decoder in use wants its pictures.
#[derive(Clone, Copy, Debug)]
pub struct InputPlan {
    /// Framing of the packets. Codecs without NAL units count as Annex B.
    pub framing: Framing,
    /// The stream is Dolby Vision profile 7, the decoder gets profile 8.1.
    pub convert_p7_to_81: bool,
    /// The decoder applies Dolby Vision metadata. HDR10+ in the same stream
    /// disturbs some of them (androidx/media#1895, #3085), so it is removed.
    /// Every other decoder reads HDR10+ from the bitstream, and only there.
    pub strip_hdr10_plus: bool,
    pub rpu: RpuRule,
}

/// What happens to Dolby Vision metadata (RPU). A stream shows it on every
/// picture or on none: some chips apply it in their plain HEVC decoder too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpuRule {
    /// Not HEVC.
    Ignore,
    /// Every picture has one. A single picture without gets the last one again.
    EveryPicture,
    /// No picture has one, nor an enhancement layer: the base layer plays alone.
    Remove,
}

/// The Dolby Vision metadata (RPU NAL unit) of the last picture. Empty: it had
/// none of its own.
#[derive(Debug, Default)]
pub struct LastRpu {
    nal: Vec<u8>,
    /// The picture just prepared had none and got this one.
    pub repeated: bool,
}

impl LastRpu {
    /// Keeps the RPU of `data`, or adds the last one: after a picture without
    /// an RPU the TV leaves Dolby Vision, with a black screen both ways. It adds
    /// one only once: more pictures without an RPU are the end of Dolby Vision.
    fn fill(&mut self, data: &mut Cow<'_, [u8]>, framing: Framing) {
        let nals = extract_nals(data, framing);
        let kind = |nal: &[u8]| (nal[0] >> 1) & 0x3F;
        if let Some(rpu) = nals.iter().rfind(|nal| kind(nal) == 62) {
            self.nal.clear();
            self.nal.extend_from_slice(rpu);
        } else if !self.nal.is_empty() && nals.iter().any(|nal| kind(nal) < 32) {
            push_nal(data.to_mut(), &self.nal, framing);
            self.nal.clear();
            self.repeated = true;
        }
    }
}

/// What the pictures before mean for the next one.
#[derive(Debug, Default)]
pub struct PictureInput {
    stamps: InputStamps,
    rpu: LastRpu,
}

impl PictureInput {
    /// The bytes to queue for `packet`.
    pub fn prepare<'a>(&mut self, plan: InputPlan, packet: &'a [u8]) -> Cow<'a, [u8]> {
        plan.prepare(packet, &mut self.rpu)
    }

    /// The picture just prepared got the RPU of the one before.
    pub fn repeated_rpu(&self) -> bool {
        self.rpu.repeated
    }

    /// The time to queue a picture shown at `pts` with.
    pub fn stamp(&mut self, pts: Duration) -> u64 {
        self.stamps.next(pts)
    }

    /// A flush, a seek or another film: the pictures before are gone.
    pub fn restart(&mut self) {
        *self = Self::default();
    }
}

/// The packet without RPU and enhancement layer. `None`: it has neither.
fn base_layer(packet: &[u8], framing: Framing) -> Option<Vec<u8>> {
    let is_base = |nal: &&[u8]| !matches!((nal[0] >> 1) & 0x3F, 62 | 63);
    let nals = extract_nals(packet, framing);
    if nals.iter().all(is_base) {
        return None;
    }
    let mut out = Vec::with_capacity(packet.len());
    for nal in nals.into_iter().filter(is_base) {
        push_nal(&mut out, nal, framing);
    }
    Some(out)
}

impl InputPlan {
    /// The bytes to queue for `packet`, in one buffer, as the packet is one picture.
    pub fn prepare<'a>(&self, packet: &'a [u8], rpu: &mut LastRpu) -> Cow<'a, [u8]> {
        let mut data = Cow::Borrowed(packet);
        if self.convert_p7_to_81
            && let Some(rewritten) = rewrite_p7_packet_to_p81(&data, self.framing)
        {
            data = Cow::Owned(rewritten);
        }
        if self.strip_hdr10_plus
            && let Some(stripped) = strip_hdr10_plus(&data, self.framing)
        {
            data = Cow::Owned(stripped);
        }
        rpu.repeated = false;
        match self.rpu {
            RpuRule::Ignore => {}
            RpuRule::EveryPicture => rpu.fill(&mut data, self.framing),
            RpuRule::Remove => {
                if let Some(base) = base_layer(&data, self.framing) {
                    data = Cow::Owned(base);
                }
            }
        }
        match self.framing {
            Framing::LengthPrefixed(size) => {
                Cow::Owned(convert_packet_to_annex_b(&data, usize::from(size)))
            }
            Framing::AnnexB => data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A NAL unit of `kind` in `layer` with a neutral payload.
    fn nal(kind: u8, layer: u8, payload: &[u8]) -> Vec<u8> {
        let mut nal = vec![kind << 1, (layer << 3) | 1];
        nal.extend_from_slice(payload);
        nal
    }

    /// The plan for a Dolby Vision decoder.
    fn dolby_vision(framing: Framing) -> InputPlan {
        InputPlan {
            framing,
            convert_p7_to_81: false,
            strip_hdr10_plus: true,
            rpu: RpuRule::EveryPicture,
        }
    }

    fn length_prefixed(nals: &[Vec<u8>]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| (n.len() as u32).to_be_bytes().into_iter().chain(n.iter().copied()))
            .collect()
    }

    fn annex_b(nals: &[Vec<u8>]) -> Vec<u8> {
        nals.iter().flat_map(|n| [0, 0, 0, 1].into_iter().chain(n.iter().copied())).collect()
    }

    /// Parameter sets, the picture and the enhancement layer of a profile 7
    /// packet stay one buffer, without the enhancement layer.
    #[test]
    fn a_profile_7_packet_becomes_one_buffer_without_its_enhancement_layer() {
        let base = [nal(32, 0, &[1; 4]), nal(33, 0, &[2; 4]), nal(34, 0, &[3; 4]), nal(20, 0, &[4; 9])];
        let mut packet = base.to_vec();
        packet.push(nal(63, 0, &[5; 9]));
        packet.push(nal(1, 1, &[6; 9]));
        for (framing, bytes) in [
            (Framing::LengthPrefixed(4), length_prefixed(&packet)),
            (Framing::AnnexB, annex_b(&packet)),
        ] {
            let plan = InputPlan { convert_p7_to_81: true, ..dolby_vision(framing) };
            assert_eq!(&*plan.prepare(&bytes, &mut LastRpu::default()), annex_b(&base));
        }
    }

    #[test]
    fn a_packet_that_needs_no_change_is_not_copied() {
        let bytes = annex_b(&[nal(1, 0, &[7; 9])]);
        let plan = dolby_vision(Framing::AnnexB);
        assert!(matches!(plan.prepare(&bytes, &mut LastRpu::default()), Cow::Borrowed(_)));
    }

    #[test]
    fn a_picture_without_an_rpu_gets_the_last_one() {
        let rpu = |n: u8| nal(62, 0, &[0x19, n, 0x80]);
        let picture = |n: u8| nal(1, 0, &[n; 9]);
        let first = [picture(1), rpu(1)];
        let second = [picture(1), rpu(2)];
        let bare = [picture(2)];
        let filled = [picture(2), rpu(2)];
        for (framing, pack) in [
            (Framing::LengthPrefixed(4), length_prefixed as fn(&[Vec<u8>]) -> Vec<u8>),
            (Framing::AnnexB, annex_b),
        ] {
            let plan = dolby_vision(framing);
            let mut last = LastRpu::default();
            // Before the first RPU there is nothing to repeat.
            assert_eq!(&*plan.prepare(&pack(&bare), &mut last), annex_b(&bare));
            assert!(!last.repeated);
            for own in [&first, &second] {
                assert_eq!(&*plan.prepare(&pack(own), &mut last), annex_b(own));
                assert!(!last.repeated);
            }
            assert_eq!(&*plan.prepare(&pack(&bare), &mut last), annex_b(&filled));
            assert!(last.repeated);
            // A longer gap is the end of Dolby Vision.
            assert_eq!(&*plan.prepare(&pack(&bare), &mut last), annex_b(&bare));
            assert!(!last.repeated);
            assert_eq!(&*plan.prepare(&pack(&first), &mut last), annex_b(&first));
            assert!(!last.repeated);

            let other = InputPlan { rpu: RpuRule::Ignore, ..plan };
            assert_eq!(&*other.prepare(&pack(&bare), &mut last), annex_b(&bare));
            assert!(!last.repeated);
        }
    }

    /// A repaired profile 7 picture (base layer, enhancement layer, RPU) and a
    /// later one without any RPU: the decoder gets a profile 8.1 RPU with both.
    #[test]
    fn a_profile_7_stream_gives_the_decoder_a_profile_8_rpu_with_every_picture() {
        use crate::headers::dovi_rpu::{parse_rpu_rbsp, tests::synthetic_p7_fel_rpu, unescape_rbsp};
        let framing = Framing::LengthPrefixed(4);
        let plan = InputPlan { convert_p7_to_81: true, ..dolby_vision(framing) };
        let rpu = synthetic_p7_fel_rpu().encode_hevc_unspec62_nal();
        let repaired = [nal(1, 0, &[1; 9]), nal(63, 0, &[2; 9]), rpu];
        let bare = [nal(1, 0, &[3; 9]), nal(63, 0, &[4; 9])];
        let mut last = LastRpu::default();
        for (packet, repeated) in [(&repaired[..], false), (&bare[..], true)] {
            let bytes = length_prefixed(packet);
            let data = plan.prepare(&bytes, &mut last);
            let nals = extract_nals(&data, Framing::AnnexB);
            assert_eq!(nals.len(), 2, "the base layer and an RPU");
            assert_eq!(nals[0], packet[0]);
            let rpu = parse_rpu_rbsp(&unescape_rbsp(&nals[1][2..])).expect("a valid RPU");
            assert_eq!(rpu.profile, 8);
            assert_eq!(last.repeated, repeated);
        }
    }

    /// With Dolby Vision off, no picture may carry a trace of it, whether the
    /// container says profile 8 or 7.
    #[test]
    fn the_base_layer_alone_has_no_rpu_and_no_enhancement_layer() {
        let base = [nal(39, 0, &[5, 1, 1, 0x80]), nal(1, 0, &[1; 9])];
        let mut full = base.to_vec();
        full.push(nal(63, 0, &[2; 9]));
        full.push(nal(62, 0, &[0x19, 3, 0x80]));
        for convert_p7_to_81 in [false, true] {
            for (framing, pack) in [
                (Framing::LengthPrefixed(4), length_prefixed as fn(&[Vec<u8>]) -> Vec<u8>),
                (Framing::AnnexB, annex_b),
            ] {
                let plan = InputPlan {
                    framing,
                    convert_p7_to_81,
                    strip_hdr10_plus: false,
                    rpu: RpuRule::Remove,
                };
                let mut last = LastRpu::default();
                for packet in [&full[..], &base[..]] {
                    assert_eq!(&*plan.prepare(&pack(packet), &mut last), annex_b(&base));
                    assert!(!last.repeated);
                }
            }
        }
    }

    /// An SEI message of `kind`.
    fn sei(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut message = vec![kind];
        message.extend(std::iter::repeat_n(0xFF, body.len() / 255));
        message.push((body.len() % 255) as u8);
        message.extend_from_slice(body);
        message
    }

    /// An SEI NAL unit (39 before the picture, 40 behind it), escaped.
    fn sei_nal(kind: u8, messages: &[Vec<u8>]) -> Vec<u8> {
        let mut rbsp = messages.concat();
        rbsp.push(0x80);
        nal(kind, 0, &crate::headers::dovi_rpu::escape_rbsp(&rbsp))
    }

    /// T.35 user data of `len` bytes. Zero runs make the NAL unit need escaping.
    fn t35(head: &[u8], len: usize) -> Vec<u8> {
        let mut body = head.to_vec();
        body.resize(len, 0);
        sei(4, &body)
    }

    const HDR10_PLUS: [u8; 7] = [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01];
    const CAPTIONS: [u8; 7] = [0xB5, 0x00, 0x31, 0x47, 0x41, 0x39, 0x34];

    /// A packet with HDR10+ in every place it can sit, and the same packet without it.
    fn hdr10_plus_packet() -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let mastering = sei(137, &[9; 24]);
        // Type 128 looks like the end of the SEI data to a careless parser.
        let after = sei(128, &[1, 0, 0, 0, 2]);
        let picture = nal(20, 0, &[4, 0, 0, 3, 0, 39 << 1, 1, 4, 7]);
        let rpu = nal(62, 0, &[0x19, 8, 9]);
        let with = vec![
            nal(35, 0, &[0x50]),
            sei_nal(39, &[mastering.clone(), t35(&HDR10_PLUS, 64), after.clone()]),
            sei_nal(39, &[t35(&HDR10_PLUS, 300)]),
            sei_nal(39, &[t35(&CAPTIONS, 40)]),
            picture.clone(),
            sei_nal(40, &[t35(&HDR10_PLUS, 64)]),
            rpu.clone(),
        ];
        let without = vec![
            nal(35, 0, &[0x50]),
            sei_nal(39, &[mastering, after]),
            sei_nal(39, &[t35(&CAPTIONS, 40)]),
            picture,
            rpu,
        ];
        (with, without)
    }

    #[test]
    fn a_dolby_vision_decoder_gets_no_hdr10_plus_and_everything_else() {
        let (with, without) = hdr10_plus_packet();
        for (framing, bytes) in [
            (Framing::LengthPrefixed(4), length_prefixed(&with)),
            (Framing::AnnexB, annex_b(&with)),
        ] {
            let plan = dolby_vision(framing);
            assert_eq!(
                &*plan.prepare(&bytes, &mut LastRpu::default()),
                annex_b(&without),
                "{framing:?}"
            );
        }
    }

    #[test]
    fn another_decoder_gets_hdr10_plus_in_the_bitstream() {
        let (with, _) = hdr10_plus_packet();
        let plan = InputPlan {
            framing: Framing::LengthPrefixed(4),
            convert_p7_to_81: false,
            strip_hdr10_plus: false,
            rpu: RpuRule::EveryPicture,
        };
        assert_eq!(
            &*plan.prepare(&length_prefixed(&with), &mut LastRpu::default()),
            annex_b(&with)
        );
    }

    /// A damaged size must not lose the bytes behind it.
    #[test]
    fn an_sei_message_with_a_wrong_size_stays() {
        let broken = nal(39, 0, &[4, 200, 0xB5, 0x01, 0x80]);
        let bytes = annex_b(&[broken]);
        let plan = dolby_vision(Framing::AnnexB);
        assert_eq!(&*plan.prepare(&bytes, &mut LastRpu::default()), bytes);
    }
}
