//! Turns one demuxed packet into the bytes of one MediaCodec input buffer.

use std::borrow::Cow;

use crate::annexb::convert_packet_to_annex_b;
use crate::headers::codec::Framing;
use crate::headers::dovi_rpu::rewrite_p7_packet_to_p81;

/// How the decoder in use wants its pictures.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InputPlan {
    /// Framing of the packets. Codecs without NAL units count as Annex B.
    pub framing: Framing,
    /// The stream is Dolby Vision profile 7, the decoder gets profile 8.1.
    pub convert_p7_to_81: bool,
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
            let plan = InputPlan { framing, convert_p7_to_81: true };
            assert_eq!(&*plan.prepare(&bytes), annex_b(&base));
        }
    }

    #[test]
    fn a_packet_that_needs_no_change_is_not_copied() {
        let bytes = annex_b(&[nal(1, 0, &[7; 9])]);
        let plan = InputPlan { framing: Framing::AnnexB, convert_p7_to_81: false };
        assert!(matches!(plan.prepare(&bytes), Cow::Borrowed(_)));
    }
}
