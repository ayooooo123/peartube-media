//! Turns one demuxed packet into the bytes of one MediaCodec input buffer.

use std::borrow::Cow;

use crate::annexb::convert_packet_to_annex_b;
use crate::headers::codec::{Framing, strip_hdr10_plus};
use crate::headers::dovi_rpu::rewrite_p7_packet_to_p81;

/// How the decoder in use wants its pictures.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InputPlan {
    /// Framing of the packets. Codecs without NAL units count as Annex B.
    pub framing: Framing,
    /// The stream is Dolby Vision profile 7, the decoder gets profile 8.1.
    pub convert_p7_to_81: bool,
    /// The decoder applies Dolby Vision metadata. HDR10+ in the same stream
    /// disturbs some of them (androidx/media#1895, #3085), so it is removed.
    /// Every other decoder reads HDR10+ from the bitstream, and only there.
    pub strip_hdr10_plus: bool,
}

impl InputPlan {
    /// The bytes to queue for `packet`, in one buffer, as the packet is one picture.
    pub(crate) fn prepare<'a>(&self, packet: &'a [u8]) -> Cow<'a, [u8]> {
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
            let plan = InputPlan { framing, convert_p7_to_81: true, strip_hdr10_plus: true };
            assert_eq!(&*plan.prepare(&bytes), annex_b(&base));
        }
    }

    #[test]
    fn a_packet_that_needs_no_change_is_not_copied() {
        let bytes = annex_b(&[nal(1, 0, &[7; 9])]);
        let plan = InputPlan {
            framing: Framing::AnnexB,
            convert_p7_to_81: false,
            strip_hdr10_plus: true,
        };
        assert!(matches!(plan.prepare(&bytes), Cow::Borrowed(_)));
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
            let plan = InputPlan { framing, convert_p7_to_81: false, strip_hdr10_plus: true };
            assert_eq!(&*plan.prepare(&bytes), annex_b(&without), "{framing:?}");
        }
    }

    #[test]
    fn another_decoder_gets_hdr10_plus_in_the_bitstream() {
        let (with, _) = hdr10_plus_packet();
        let plan = InputPlan {
            framing: Framing::LengthPrefixed(4),
            convert_p7_to_81: false,
            strip_hdr10_plus: false,
        };
        assert_eq!(&*plan.prepare(&length_prefixed(&with)), annex_b(&with));
    }

    /// A damaged size must not lose the bytes behind it.
    #[test]
    fn an_sei_message_with_a_wrong_size_stays() {
        let broken = nal(39, 0, &[4, 200, 0xB5, 0x01, 0x80]);
        let bytes = annex_b(&[broken]);
        let plan = InputPlan {
            framing: Framing::AnnexB,
            convert_p7_to_81: false,
            strip_hdr10_plus: true,
        };
        assert_eq!(&*plan.prepare(&bytes), bytes);
    }
}
