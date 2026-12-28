//! Dolby Vision Profile 5 colour: from the decoder's own codes to BT.2020 PQ.
//!
//! A Profile 5 picture has no HDR10 base layer. It holds reshaped IPT-PQ-c2 codes, and each frame's RPU says
//! how to undo that. [`P5Tracker`] turns the RPUs into [`P5Params`], which a GPU pass takes as uniforms.
//! [`P5Params::to_bt2020_pq`] is the same maths on the CPU, and the measure for that pass. The steps, constants
//! and clamps follow `pl_shader_dovi_reshape` and `pl_shader_decode_color` of libplacebo v7.349, which made the
//! test's reference colours. Later libplacebo versions changed them.

use super::codec::{Framing, extract_nals};
use super::dovi_rpu::{self, MappingCurvePiece, ParsedRpu, RpuHeader, RpuMapping};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// FFmpeg's `DOVI_MAX_DM_ID`: mapping ids run 0..=15.
const MAX_VDR_ID: usize = 15;

/// The colour part of an RPU's display metadata, in the bitstream's units.
#[derive(Clone, Copy)]
struct P5Colour {
    ycc_to_rgb_coef: [i16; 9],
    ycc_to_rgb_offset: [u32; 3],
    rgb_to_lms_coef: [i16; 9],
}

/// The values the specification gives a frame whose RPU has no display metadata (FFmpeg's
/// `ff_dovi_color_default`).
const DEFAULT_COLOUR: P5Colour = P5Colour {
    ycc_to_rgb_coef: [9575, 0, 14742, 9575, 1754, 4383, 9575, 17372, 0],
    ycc_to_rgb_offset: [1 << 26, 1 << 29, 1 << 29],
    rgb_to_lms_coef: [5845, 9702, 837, 2568, 12256, 1561, 0, 679, 15705],
};

/// libplacebo v7.349's `dovi_lms2rgb`: Dolby's LMS to linear BT.2020.
const LMS_TO_RGB: [f32; 9] = [
    3.064_418_8,
    -2.165_976_8,
    0.101_558_18,
    -0.656_121_1,
    1.785_541_2,
    -0.129_437_49,
    0.017_363_21,
    -0.047_251_54,
    1.030_042_5,
];

/// One piece of a component's reshaping curve, on codes normalized to 0..1.
#[derive(Clone, Debug, PartialEq)]
pub enum P5Piece {
    /// `c0 + c1 * s + c2 * s^2`.
    Polynomial([f32; 3]),
    /// A constant and, for each order, factors of the three components and of their four products.
    Mmr {
        constant: f32,
        orders: Vec<[f32; 7]>,
    },
}

/// `pivots` has one entry more than `pieces`.
#[derive(Clone, Debug, PartialEq)]
pub struct P5Curve {
    pub pivots: Vec<f32>,
    pub pieces: Vec<P5Piece>,
}

/// Hidden pictures in a row before the video is refused: one second of film.
const MAX_UNKNOWN: u32 = 24;

/// All that one frame's colour conversion needs. Matrices are row-major.
#[derive(Clone, Debug, PartialEq)]
pub struct P5Params {
    /// Codes are divided by this: 2^depth, as Dolby normalizes codes and pivots.
    pub code_range: f32,
    pub curves: [P5Curve; 3],
    pub offset: [f32; 3],
    pub ipt_to_lms: [f32; 9],
    pub lms_to_rgb: [f32; 9],
}

/// One frame's reshaping curves, laid out as the vec4 arrays of `dovi_p5.frag`.
pub struct P5Uniforms {
    pub inner: [f32; 24],
    pub piece: [f32; 96],
    pub mmr: [f32; 576],
    pub range: [f32; 12],
    pub scale: f32,
}

/// Pictures inside a decoder at once, more than any holds. Older ones never came out.
const MAX_QUEUED: usize = 256;

/// Pictures released and not yet drawn, more than an image reader and a codec hold. Older ones were dropped.
const MAX_RELEASED: usize = 64;

/// An image may carry its picture's id with this much error.
const MATCH_NS: i64 = 1_000_000;

/// How long the end of a film waits for the images still to come, and for the first one of all.
const LAST_IMAGES: Duration = Duration::from_millis(100);
const FIRST_IMAGE: Duration = Duration::from_secs(1);

/// Where the converted pictures go.
pub trait P5Screen {
    type Image;

    /// The next image the codec gave and its id time. None when there is none yet.
    fn next_image(&mut self) -> Result<Option<(i64, Self::Image)>, String>;

    /// Converts the image, unseen.
    fn draw(&mut self, image: &Self::Image, params: &P5Params) -> Result<(), String>;

    /// Puts the drawn picture on the window at `present_ns`.
    fn swap(&mut self, present_ns: i64) -> Result<(), String>;
}

/// The pictures a codec released to the GPU whose image has not come yet. Two pictures may be due at the same
/// time, and the codec may drop one, so each image is known by an id time of its own.
#[derive(Default)]
pub struct P5Images {
    /// The id, the time to show the picture and its colours, in release order.
    released: VecDeque<(i64, i64, Arc<P5Params>)>,
    last_id: i64,
    /// Whether the codec released a picture since the start or the last flush.
    due: bool,
    /// Whether a picture reached the window since the start or the last flush.
    shown: bool,
}

impl P5Images {
    /// A picture to be shown at `present_ns`. Gives the time to release it with.
    pub fn expect(&mut self, present_ns: i64, params: Arc<P5Params>) -> i64 {
        self.due = true;
        self.last_id = present_ns.max(self.last_id + 3 * MATCH_NS);
        if self.released.len() == MAX_RELEASED {
            self.released.pop_front();
        }
        self.released.push_back((self.last_id, present_ns, params));
        self.last_id
    }

    pub fn waiting(&self) -> bool {
        !self.released.is_empty()
    }

    /// Drops the pictures of an old request. Ids go on from the last one, so a late image matches nothing.
    pub fn forget(&mut self) {
        self.released.clear();
        self.due = false;
        self.shown = false;
    }

    /// Shows the images that have come, while the request is `current`. A seek can come during a draw, so each
    /// swap asks again.
    pub fn show<S: P5Screen>(
        &mut self,
        current: &dyn Fn() -> bool,
        screen: &mut S,
    ) -> Result<(), String> {
        while self.waiting() && current() {
            let Some((id, image)) = screen.next_image()? else {
                break;
            };
            // An image from before a flush has no entry.
            let Some((present_ns, params)) = self.take(id) else {
                continue;
            };
            screen.draw(&image, &params)?;
            if !current() {
                break;
            }
            screen.swap(present_ns)?;
            self.shown = true;
        }
        Ok(())
    }

    /// Shows the last images before the end of the film is reported. An error when the film would end with none
    /// shown although the codec released some.
    pub fn finish<S: P5Screen>(
        &mut self,
        current: &dyn Fn() -> bool,
        screen: &mut S,
    ) -> Result<(), String> {
        let start = Instant::now();
        while self.waiting() && current() {
            self.show(current, screen)?;
            let limit = if self.shown { LAST_IMAGES } else { FIRST_IMAGE };
            if !self.waiting() || start.elapsed() >= limit {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // An image that matches no picture empties the queue too, so the queue does not tell.
        if self.due && !self.shown && current() {
            return Err("no picture came out of the decoder".into());
        }
        Ok(())
    }

    /// The show time and the colours of the image that came with time `id`. Images come in release order.
    pub fn take(&mut self, id: i64) -> Option<(i64, Arc<P5Params>)> {
        while self.released.front().is_some_and(|p| p.0 + MATCH_NS < id) {
            self.released.pop_front();
        }
        let front = self.released.front()?;
        if front.0 - MATCH_NS > id {
            return None;
        }
        self.released
            .pop_front()
            .map(|(_, present_ns, params)| (present_ns, params))
    }
}

/// The parameters of the pictures inside a decoder, by the time each was queued with. Pictures go in
/// in decode order and come out in display order.
#[derive(Default)]
pub struct P5Frames {
    tracker: P5Tracker,
    last: Option<Arc<P5Params>>,
    /// Each with its place in the input order.
    queued: BTreeMap<u64, (u64, Arc<P5Params>)>,
    inputs: u64,
    /// Pictures in a row that were due and stayed hidden.
    hidden: u32,
    /// Whether a picture that was due had a known colour.
    shown: bool,
}

impl P5Frames {
    /// Takes the packet queued at `stamp`. A picture without an RPU gets the one before it. After an RPU that
    /// cannot be used, the one before may belong to another scene: no picture has a colour until a good RPU.
    pub(crate) fn queue(&mut self, packet: &[u8], framing: Framing, stamp: u64) {
        let rpu = extract_nals(packet, framing)
            .into_iter()
            .find(|nal| nal.first().is_some_and(|b| (b >> 1) & 0x3F == 62));
        if let Some(nal) = rpu {
            self.last = self.tracker.frame_params(nal).map(Arc::new);
        }
        if let Some(params) = &self.last {
            self.inputs += 1;
            self.queued.insert(stamp, (self.inputs, params.clone()));
            // The oldest input goes, not the earliest time: a picture can be due before those queued ahead of it.
            if self.queued.len() > MAX_QUEUED
                && let Some(oldest) = self
                    .queued
                    .iter()
                    .min_by_key(|(_, (input, _))| *input)
                    .map(|(stamp, _)| *stamp)
            {
                self.queued.remove(&oldest);
            }
        }
    }

    /// Whether the picture that came out with `stamp`, and is due, must stay hidden: its colour is not known.
    /// Ask once for each picture. A hidden one must not be reported as ready.
    pub fn hides(&mut self, stamp: u64) -> bool {
        let known = self.queued.contains_key(&stamp);
        self.shown |= known;
        self.hidden = if known {
            0
        } else {
            self.hidden.saturating_add(1)
        };
        !known
    }

    /// Whether the video must be refused. Hidden pictures leave an old one on the screen while the time goes on,
    /// so that must end: after `MAX_UNKNOWN` in a row, or at the end of a stream that showed none since its start
    /// or the last seek.
    pub fn colour_lost(&self, ended: bool) -> bool {
        self.hidden >= MAX_UNKNOWN || (ended && self.hidden > 0 && !self.shown)
    }

    /// The parameters of the picture that came out with `stamp`. Earlier ones are gone: the decoder
    /// gives pictures in display order.
    pub fn take(&mut self, stamp: u64) -> Option<Arc<P5Params>> {
        let later = self.queued.split_off(&(stamp + 1));
        let mut done = std::mem::replace(&mut self.queued, later);
        done.remove(&stamp).map(|(_, params)| params)
    }
}

/// Decoder state across frames, as in FFmpeg's `ff_dovi_rpu_parse`: an RPU may reuse a stored mapping by id, or
/// send a compressed payload that keeps the matrices last sent. A seek starts with a new tracker.
#[derive(Default)]
pub struct P5Tracker {
    mappings: [Option<(RpuHeader, RpuMapping)>; MAX_VDR_ID + 1],
    current: usize,
    sent_colour: Option<P5Colour>,
}

impl P5Tracker {
    /// Takes the frame's HEVC `NAL_UNSPEC62` in decode order. None when the frame's colour is not known.
    /// An RPU that cannot be used also clears the state: what it was to store is not known, so no later RPU may
    /// refer to it.
    pub fn frame_params(&mut self, nal: &[u8]) -> Option<P5Params> {
        let params = (nal.len() >= 3 && (nal[0] >> 1) & 0x3F == 62)
            .then(|| dovi_rpu::parse_rpu_rbsp(&dovi_rpu::unescape_rbsp(&nal[2..])))
            .flatten()
            .and_then(|parsed| self.apply(parsed));
        if params.is_none() {
            *self = Self::default();
        }
        params
    }

    fn apply(&mut self, parsed: ParsedRpu) -> Option<P5Params> {
        let id = |id: u64| usize::try_from(id).ok().filter(|&id| id <= MAX_VDR_ID);
        if let Some(mapping) = parsed.mapping {
            self.current = id(mapping.vdr_rpu_id)?;
            self.mappings[self.current] = Some((parsed.header, mapping));
        } else {
            let prev = id(parsed.header.prev_vdr_rpu_id)?;
            self.current = if self.mappings[prev].is_some() {
                prev
            } else {
                0
            };
        }
        let colour = match parsed.dm_data {
            // For this frame only: a later compressed payload still refers to the values last sent.
            None => DEFAULT_COLOUR,
            Some(dm) if dm.compressed => self.sent_colour?,
            Some(dm) => *self.sent_colour.insert(P5Colour {
                ycc_to_rgb_coef: dm.ycc_to_rgb_coef,
                ycc_to_rgb_offset: dm.ycc_to_rgb_offset,
                rgb_to_lms_coef: dm.rgb_to_lms_coef,
            }),
        };
        let (header, mapping) = self.mappings[self.current].as_ref()?;
        P5Params::new(header, mapping, &colour)
    }
}

impl P5Params {
    fn new(header: &RpuHeader, mapping: &RpuMapping, colour: &P5Colour) -> Option<Self> {
        let code_range = (1u32 << (header.bl_bit_depth_minus8 + 8).min(16)) as f32;
        let coef = |int: i64, frac: u64| {
            if header.coefficient_data_type == 1 {
                f32::from_bits(frac as u32)
            } else {
                (int as f64 + frac as f64 / (1u64 << header.coefficient_log2_denom) as f64) as f32
            }
        };
        let curve = |c: usize| {
            let curve = &mapping.curves[c];
            if curve.pieces.is_empty() || curve.pivots.len() != curve.pieces.len() + 1 {
                return None;
            }
            // The bitstream codes pivots as deltas.
            let mut pivot = 0u32;
            let pivots = curve
                .pivots
                .iter()
                .map(|&delta| {
                    pivot += u32::from(delta);
                    pivot as f32 / code_range
                })
                .collect();
            let pieces: Vec<_> = curve
                .pieces
                .iter()
                .map(|piece| match piece {
                    MappingCurvePiece::Polynomial {
                        coefs_int,
                        coefs_frac,
                        ..
                    } => {
                        let mut out = [0.0; 3];
                        for (o, (&int, &frac)) in
                            out.iter_mut().zip(coefs_int.iter().zip(coefs_frac))
                        {
                            *o = coef(int, frac);
                        }
                        P5Piece::Polynomial(out)
                    }
                    MappingCurvePiece::Mmr {
                        const_int,
                        const_frac,
                        coefs_int,
                        coefs_frac,
                        ..
                    } => P5Piece::Mmr {
                        constant: coef(*const_int, *const_frac),
                        orders: coefs_int
                            .iter()
                            .zip(coefs_frac)
                            .map(|(int, frac)| std::array::from_fn(|k| coef(int[k], frac[k])))
                            .collect(),
                    },
                })
                .collect();
            // Coefficients sent as floats can be anything.
            let finite = pieces.iter().all(|piece| match piece {
                P5Piece::Polynomial(c) => c.iter().all(|c| c.is_finite()),
                P5Piece::Mmr { constant, orders } => {
                    constant.is_finite() && orders.iter().flatten().all(|c| c.is_finite())
                }
            });
            finite.then_some(P5Curve { pivots, pieces })
        };
        let rgb_to_lms: [f32; 9] =
            std::array::from_fn(|i| f32::from(colour.rgb_to_lms_coef[i]) / 16384.0);
        Some(Self {
            code_range,
            curves: [curve(0)?, curve(1)?, curve(2)?],
            offset: colour
                .ycc_to_rgb_offset
                .map(|o| (f64::from(o) / f64::from(1u32 << 28)) as f32),
            ipt_to_lms: colour.ycc_to_rgb_coef.map(|c| f32::from(c) / 8192.0),
            lms_to_rgb: std::array::from_fn(|i| {
                (0..3)
                    .map(|k| LMS_TO_RGB[i / 3 * 3 + k] * rgb_to_lms[k * 3 + i % 3])
                    .sum()
            }),
        })
    }

    /// The arrays of `dovi_p5.frag`. Pieces and orders beyond the format's 8 and 3 cannot occur.
    pub fn uniforms(&self) -> P5Uniforms {
        let mut u = P5Uniforms {
            inner: [1e9; 24],
            piece: [0.0; 96],
            mmr: [0.0; 576],
            range: [0.0; 12],
            // A texture gives code / (2^depth - 1).
            scale: (self.code_range - 1.0) / self.code_range,
        };
        for (c, curve) in self.curves.iter().enumerate() {
            let last = curve.pivots.len() - 1;
            u.range[c * 4] = curve.pivots[0];
            u.range[c * 4 + 1] = curve.pivots[last];
            for (k, &pivot) in curve.pivots[1..last].iter().take(7).enumerate() {
                u.inner[c * 8 + k] = pivot;
            }
            for (k, piece) in curve.pieces.iter().take(8).enumerate() {
                let index = c * 8 + k;
                let slot = &mut u.piece[index * 4..index * 4 + 4];
                match piece {
                    P5Piece::Polynomial(coefs) => slot[..3].copy_from_slice(coefs),
                    P5Piece::Mmr { constant, orders } => {
                        slot[0] = *constant;
                        slot[3] = orders.len().min(3) as f32;
                        for (o, factors) in orders.iter().take(3).enumerate() {
                            let at = index * 24 + o * 8;
                            u.mmr[at..at + 7].copy_from_slice(factors);
                        }
                    }
                }
            }
        }
        u
    }

    /// One pixel's decoder codes (full range, no matrix applied) to non-linear BT.2020 PQ, each 0..1.
    pub fn to_bt2020_pq(&self, codes: [u16; 3]) -> [f32; 3] {
        let sig = codes.map(|c| f32::from(c) / self.code_range);
        let ipt = std::array::from_fn(|c| self.curves[c].reshape(c, sig) - self.offset[c]);
        let lms = mul(&self.ipt_to_lms, ipt).map(pq_to_linear);
        mul(&self.lms_to_rgb, lms).map(|v| linear_to_pq(v.clamp(0.0, 1.0)))
    }
}

impl P5Curve {
    fn reshape(&self, component: usize, sig: [f32; 3]) -> f32 {
        let s = sig[component];
        let inner = &self.pivots[1..self.pivots.len() - 1];
        let v = match &self.pieces[inner.iter().filter(|&&p| s >= p).count()] {
            P5Piece::Polynomial([c0, c1, c2]) => (c2 * s + c1) * s + c0,
            P5Piece::Mmr { constant, orders } => {
                let [a, b, c] = sig;
                let terms = [a, b, c, a * b, a * c, b * c, a * b * c];
                orders
                    .iter()
                    .enumerate()
                    .fold(*constant, |sum, (o, factors)| {
                        sum + terms
                            .iter()
                            .zip(factors)
                            .map(|(t, f)| t.powi(o as i32 + 1) * f)
                            .sum::<f32>()
                    })
            }
        };
        v.clamp(self.pivots[0], self.pivots[self.pivots.len() - 1])
    }
}

fn mul(m: &[f32; 9], v: [f32; 3]) -> [f32; 3] {
    std::array::from_fn(|r| m[r * 3] * v[0] + m[r * 3 + 1] * v[1] + m[r * 3 + 2] * v[2])
}

const PQ_M1: f32 = 2610.0 / 16384.0;
const PQ_M2: f32 = 2523.0 / 32.0;
const PQ_C1: f32 = 3424.0 / 4096.0;
const PQ_C2: f32 = 2413.0 / 128.0;
const PQ_C3: f32 = 2392.0 / 128.0;

/// SMPTE ST 2084, with 1.0 for 10 000 nits.
fn pq_to_linear(x: f32) -> f32 {
    let p = x.max(0.0).powf(1.0 / PQ_M2);
    ((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p)).powf(1.0 / PQ_M1)
}

fn linear_to_pq(y: f32) -> f32 {
    let p = y.powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * p) / (1.0 + PQ_C3 * p)).powf(PQ_M2)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The RPU of an early keyframe of a Profile 5 sample. Its luma curve has eight pieces.
    fn fixture_nal() -> Vec<u8> {
        let hex: String = include_str!("../../tests/fixtures/dovi-p5-rpu.hex")
            .split_whitespace()
            .collect();
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn fixture() -> P5Params {
        P5Tracker::default()
            .frame_params(&fixture_nal())
            .expect("fixture parses")
    }

    fn limited_ycbcr([r, g, b]: [f32; 3]) -> [f32; 3] {
        let y = 0.2627 * r + 0.6780 * g + 0.0593 * b;
        [
            y * 876.0 + 64.0,
            (b - y) / 1.8814 * 896.0 + 512.0,
            (r - y) / 1.4746 * 896.0 + 512.0,
        ]
    }

    /// Flat patches of a synthetic lossless HEVC chart that carries the fixture's RPU: the decoder's codes,
    /// the BT.2020 PQ result of FFmpeg 7.1.6 and libplacebo 7.349 with the metadata, and their wrong result
    /// without. One patch for each luma piece but the first, which only gives colours outside BT.2020 here.
    #[test]
    fn colours_match_libplacebo_and_not_the_plain_hevc_picture() {
        let params = fixture();
        for (codes, right, wrong) in [
            ([74, 452, 433], [109, 539, 504], [166, 481, 496]),
            ([294, 672, 631], [189, 480, 611], [303, 591, 566]),
            ([502, 668, 666], [307, 452, 602], [412, 569, 558]),
            ([611, 355, 352], [321, 588, 414], [496, 452, 483]),
            ([955, 656, 672], [503, 446, 595], [565, 544, 538]),
            ([986, 363, 393], [495, 560, 442], [594, 475, 495]),
            ([1019, 648, 365], [466, 600, 593], [596, 534, 495]),
        ] {
            let got = limited_ycbcr(params.to_bt2020_pq(codes));
            let far = |want: [i32; 3]| {
                (0..3)
                    .map(|i| (got[i] - want[i] as f32).abs())
                    .fold(0.0, f32::max)
            };
            assert!(far(right) <= 2.5, "{codes:?}: got {got:?}, want {right:?}");
            assert!(
                far(wrong) > far(right) + 1.0,
                "{codes:?}: got {got:?}, too close to {wrong:?}"
            );
        }
    }

    /// Coefficients and pivots are FFmpeg's decode of the same RPU.
    #[test]
    fn luma_curve_uses_the_piece_that_holds_the_code() {
        let params = fixture();
        let denom = f64::from(1u32 << 23);
        let luma = |code: u16| params.curves[0].reshape(0, [f32::from(code) / 1024.0, 0.5, 0.5]);
        let first = |s: f64| (7741.0 + 15_043_411.0 * s - 191_078_784.0 * s * s) / denom;
        let below = 23.0 / 1024.0;
        assert!((f64::from(luma(23)) - first(below)).abs() < 1e-6);
        // Code 24 is the second pivot, so it belongs to the next piece.
        let P5Piece::Polynomial([c0, c1, c2]) = params.curves[0].pieces[1] else {
            panic!("polynomial piece")
        };
        assert!((f64::from(c1) - 7_635_237.0 / denom).abs() < 1e-6);
        let s = 24.0 / 1024.0;
        assert!((luma(24) - (c0 + c1 * s + c2 * s * s)).abs() < 1e-6);
        // Above the last pivot, 1021, the last piece goes on. This curve's output ends near code 558.
        let s = 1023.0 / 1024.0;
        let last = 4.623577117919922 - 8.874715805053711 * s + 4.796875 * s * s;
        assert!((f64::from(luma(1023)) - last).abs() < 1e-5);
    }

    #[test]
    fn mmr_piece_sums_every_order_and_product() {
        let mut second = [0.0; 7];
        second[1] = 2.0;
        second[6] = 64.0;
        let curve = P5Curve {
            pivots: vec![0.0, 1.0],
            pieces: vec![P5Piece::Mmr {
                constant: 0.125,
                orders: vec![[0.1, 0.0, 0.0, 0.2, 0.3, 0.0, 0.0], second],
            }],
        };
        // 0.125 + 0.1a + 0.2ab + 0.3ac + 2b^2 + 64(abc)^2 at a = 0.5, b = 0.25, c = 0.5.
        let want = 0.125 + 0.05 + 0.025 + 0.075 + 0.125 + 64.0 * 0.0625 * 0.0625;
        assert!((curve.reshape(1, [0.5, 0.25, 0.5]) - want).abs() < 1e-6);
    }

    /// The order of FFmpeg's `ff_dovi_rpu_parse`: no payload means the default for that frame, and a
    /// compressed payload means the values last sent, also after such a frame.
    #[test]
    fn a_frame_without_colour_metadata_uses_the_default_and_not_the_last_frame() {
        let sent = dovi_rpu::parse_rpu_rbsp(&dovi_rpu::unescape_rbsp(&fixture_nal()[2..]))
            .expect("fixture parses");
        let absent = ParsedRpu {
            dm_data: None,
            ..sent.clone()
        };
        let mut compressed = sent.clone();
        compressed
            .dm_data
            .as_mut()
            .expect("fixture has colour metadata")
            .compressed = true;

        let default = P5Tracker::default()
            .apply(absent.clone())
            .expect("a first frame without metadata plays");
        assert_eq!(default.offset, [0.25, 2.0, 2.0]);
        assert_eq!(default.ipt_to_lms[7], 17372.0 / 8192.0);

        let mut tracker = P5Tracker::default();
        let first = tracker.apply(sent).expect("metadata sent");
        assert_ne!(first, default);
        assert_eq!(tracker.apply(absent), Some(default));
        assert_eq!(tracker.apply(compressed.clone()), Some(first));
        assert_eq!(P5Tracker::default().apply(compressed), None);
    }

    /// The shader reads vec4 arrays by component, piece and order: a wrong index gives a wrong colour.
    #[test]
    fn uniforms_put_each_piece_where_the_shader_reads_it() {
        let mut params = fixture();
        params.curves[2] = P5Curve {
            pivots: vec![0.1, 0.4, 0.9],
            pieces: vec![
                P5Piece::Polynomial([1.0, 2.0, 3.0]),
                P5Piece::Mmr {
                    constant: 0.5,
                    orders: vec![[1.0; 7], [4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0]],
                },
            ],
        };
        let u = params.uniforms();
        assert_eq!(u.inner[16..18], [0.4, 1e9]);
        assert_eq!(u.range[8..10], [0.1, 0.9]);
        assert_eq!(u.piece[64..72], [1.0, 2.0, 3.0, 0.0, 0.5, 0.0, 0.0, 2.0]);
        // Piece 17, order 1: vec4s 17 * 6 + 2 and the next.
        assert_eq!(
            u.mmr[416..424],
            [4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 0.0]
        );
        assert_eq!(u.scale, 1023.0 / 1024.0);
    }

    #[test]
    fn each_picture_gets_its_own_parameters_in_display_order() {
        let mut rpu = vec![0, 0, 0, 1];
        rpu.extend(fixture_nal());
        let plain = [0, 0, 0, 1, 1 << 1, 1, 0x80];
        let mut frames = P5Frames::default();
        frames.queue(&plain, Framing::AnnexB, 0);
        assert!(frames.take(0).is_none(), "no RPU has come yet");
        // Decode order: 10, 40, 20 (without an RPU), 30.
        frames.queue(&rpu, Framing::AnnexB, 10);
        frames.queue(&rpu, Framing::AnnexB, 40);
        frames.queue(&plain, Framing::AnnexB, 20);
        frames.queue(&rpu, Framing::AnnexB, 30);
        assert_eq!(*frames.take(10).unwrap(), fixture());
        // 20 was dropped late: it must not stay queued.
        assert!(frames.take(30).is_some());
        assert_eq!(frames.queued.keys().copied().collect::<Vec<_>>(), [40]);
        assert!(frames.take(40).is_some() && frames.queued.is_empty());
    }

    fn fixture_rpu() -> ParsedRpu {
        dovi_rpu::parse_rpu_rbsp(&dovi_rpu::unescape_rbsp(&fixture_nal()[2..]))
            .expect("fixture parses")
    }

    fn packet(nal: &[u8]) -> Vec<u8> {
        [&[0, 0, 0, 1][..], nal].concat()
    }

    /// The RPU of the second half of a test clip that froze on a phone. Its curves and matrices can be read and
    /// its CRC is right, but the alignment bits before its extension blocks are not zero. FFmpeg 9 refuses it too.
    fn malformed_nal() -> Vec<u8> {
        let hex: String = include_str!("../../tests/fixtures/dovi-p5-bad-alignment-rpu.hex")
            .split_whitespace()
            .collect();
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    }

    fn malformed() -> Vec<u8> {
        packet(&malformed_nal())
    }

    /// A good RPU of another scene.
    fn other_scene() -> Vec<u8> {
        let mut rpu = fixture_rpu();
        let curve = dovi_rpu::ComponentCurve::identity_p81_for(&rpu.header);
        rpu.mapping.as_mut().expect("fixture has curves").curves =
            [curve.clone(), curve.clone(), curve];
        packet(&rpu.encode_hevc_unspec62_nal())
    }

    const NO_RPU: [u8; 7] = [0, 0, 0, 1, 1 << 1, 1, 0x80];

    /// Plays `count` pictures from `at` on. Gives how many were shown.
    fn play(frames: &mut P5Frames, packet: &[u8], at: u64, count: u32) -> u32 {
        (at..at + u64::from(count))
            .filter(|&stamp| {
                frames.queue(packet, Framing::AnnexB, stamp);
                let hidden = frames.hides(stamp);
                assert_eq!(frames.take(stamp).is_none(), hidden, "{stamp}");
                !hidden
            })
            .count() as u32
    }

    #[test]
    fn the_parser_refuses_only_the_alignment_of_the_malformed_rpu() {
        let rbsp = dovi_rpu::unescape_rbsp(&malformed_nal()[2..]);
        let crc = rbsp.len() - 5;
        assert_eq!(rbsp[crc + 4], 0x80);
        assert_eq!(
            dovi_rpu::dovi_crc32(&rbsp[1..crc]).to_be_bytes(),
            rbsp[crc..crc + 4]
        );
        assert!(dovi_rpu::parse_rpu_rbsp(&rbsp).is_none());
    }

    #[test]
    fn a_malformed_rpu_never_leaves_the_colour_of_the_scene_before() {
        let mut frames = P5Frames::default();
        frames.queue(&packet(&fixture_nal()), Framing::AnnexB, 0);
        frames.queue(&malformed(), Framing::AnnexB, 1);
        frames.queue(&NO_RPU, Framing::AnnexB, 2);
        assert_eq!(*frames.take(0).unwrap(), fixture());
        assert!(frames.take(1).is_none(), "malformed");
        assert!(
            frames.take(2).is_none(),
            "an absent RPU must not bring the old colour back"
        );

        frames.queue(&other_scene(), Framing::AnnexB, 3);
        frames.queue(&NO_RPU, Framing::AnnexB, 4);
        let shown = frames.take(3).expect("a good RPU ends the gap");
        assert_ne!(*shown, fixture());
        assert_eq!(
            frames.take(4).expect("an absent RPU repeats a good one"),
            shown
        );
    }

    #[test]
    fn a_malformed_rpu_clears_the_curves_that_a_later_rpu_would_reuse() {
        let mut reuse = fixture_rpu();
        reuse.mapping = None;
        reuse.header.use_prev_vdr_rpu_flag = true;
        reuse.header.prev_vdr_rpu_id = 0;
        let reuse = packet(&reuse.encode_hevc_unspec62_nal());
        let mut frames = P5Frames::default();
        frames.queue(&packet(&fixture_nal()), Framing::AnnexB, 0);
        frames.queue(&reuse, Framing::AnnexB, 1);
        assert_eq!(*frames.take(1).expect("a valid reuse"), fixture());
        frames.queue(&malformed(), Framing::AnnexB, 2);
        frames.queue(&reuse, Framing::AnnexB, 3);
        assert!(frames.take(3).is_none());
    }

    /// This one parses, but it stores its curves under an id that does not exist.
    #[test]
    fn an_rpu_that_parses_but_cannot_be_used_clears_the_state_too() {
        let mut wrong_id = fixture_rpu();
        wrong_id
            .mapping
            .as_mut()
            .expect("fixture has curves")
            .vdr_rpu_id = MAX_VDR_ID as u64 + 1;
        let wrong_id = wrong_id.encode_hevc_unspec62_nal();
        assert!(dovi_rpu::parse_rpu_rbsp(&dovi_rpu::unescape_rbsp(&wrong_id[2..])).is_some());
        let mut reuse = fixture_rpu();
        reuse.mapping = None;
        reuse.header.use_prev_vdr_rpu_flag = true;
        let mut frames = P5Frames::default();
        frames.queue(&packet(&fixture_nal()), Framing::AnnexB, 0);
        frames.queue(&packet(&wrong_id), Framing::AnnexB, 1);
        frames.queue(
            &packet(&reuse.encode_hevc_unspec62_nal()),
            Framing::AnnexB,
            2,
        );
        assert!(frames.take(0).is_some());
        assert!(frames.take(1).is_none());
        assert!(
            frames.take(2).is_none(),
            "the curves from before the bad RPU came back"
        );
    }

    #[test]
    fn a_coefficient_that_is_not_a_number_gives_no_colour() {
        for (bits, known) in [
            (1.0f32.to_bits(), true),
            (f32::INFINITY.to_bits(), false),
            (f32::NAN.to_bits(), false),
        ] {
            let mut rpu = fixture_rpu();
            rpu.header.coefficient_data_type = 1;
            for curve in &mut rpu.mapping.as_mut().expect("fixture has curves").curves {
                for piece in &mut curve.pieces {
                    match piece {
                        MappingCurvePiece::Polynomial { coefs_frac, .. } => {
                            coefs_frac.iter_mut().for_each(|c| *c = u64::from(bits));
                        }
                        MappingCurvePiece::Mmr {
                            const_frac,
                            coefs_frac,
                            ..
                        } => {
                            *const_frac = u64::from(bits);
                            coefs_frac
                                .iter_mut()
                                .flatten()
                                .for_each(|c| *c = u64::from(bits));
                        }
                    }
                }
            }
            assert_eq!(
                P5Tracker::default().apply(rpu).is_some(),
                known,
                "{bits:#x}"
            );
        }
    }

    fn two_scenes() -> (Arc<P5Params>, Arc<P5Params>) {
        let mut other = fixture();
        other.offset[0] += 1.0;
        (Arc::new(fixture()), Arc::new(other))
    }

    #[test]
    fn an_image_keeps_its_own_colours_when_its_twin_is_dropped() {
        let (a, b) = two_scenes();
        let mut images = P5Images::default();
        // A 60 fps film on a 30 Hz screen: both are due at the same refresh. The codec drops the first.
        images.expect(33_000_000, a);
        let second = images.expect(33_000_000, b.clone());
        assert_eq!(images.take(second), Some((33_000_000, b)));
        assert!(!images.waiting());
    }

    #[test]
    fn an_image_from_before_a_seek_is_not_drawn() {
        let (a, b) = two_scenes();
        let mut images = P5Images::default();
        let old = images.expect(50_000_000, a);
        images.forget();
        let new = images.expect(50_000_000, b.clone());
        assert_eq!(images.take(old), None);
        assert_eq!(images.take(new), Some((50_000_000, b)));
    }

    #[test]
    fn a_new_picture_that_is_due_first_keeps_its_colours_in_a_full_queue() {
        let mut frames = P5Frames::default();
        frames.queue(&packet(&fixture_nal()), Framing::AnnexB, 10_000);
        for stamp in 1..MAX_QUEUED as u64 {
            frames.queue(&NO_RPU, Framing::AnnexB, 10_000 + stamp);
        }
        frames.queue(&other_scene(), Framing::AnnexB, 5);
        assert_eq!(frames.queued.len(), MAX_QUEUED);
        assert!(!frames.queued.contains_key(&10_000), "the oldest input goes");
        let kept = frames.take(5).expect("the new picture lost its colours");
        assert_ne!(*kept, fixture());
    }

    /// Gives `ids` as images. A seek comes during draw number `seek_in_draw`.
    #[derive(Default)]
    struct TestScreen {
        ids: VecDeque<i64>,
        seek_in_draw: usize,
        draws: usize,
        swaps: Vec<i64>,
        seek: std::rc::Rc<std::cell::Cell<bool>>,
    }

    impl P5Screen for TestScreen {
        type Image = ();

        fn next_image(&mut self) -> Result<Option<(i64, ())>, String> {
            Ok(self.ids.pop_front().map(|id| (id, ())))
        }

        fn draw(&mut self, _: &(), _: &P5Params) -> Result<(), String> {
            self.draws += 1;
            if self.draws == self.seek_in_draw {
                self.seek.set(true);
            }
            Ok(())
        }

        fn swap(&mut self, present_ns: i64) -> Result<(), String> {
            self.swaps.push(present_ns);
            Ok(())
        }
    }

    #[test]
    fn a_seek_during_a_draw_keeps_that_picture_and_the_next_off_the_window() {
        for at_end in [false, true] {
            for (seek_in_draw, swaps) in [(0, 3), (1, 0), (2, 1)] {
                let mut images = P5Images::default();
                let mut screen = TestScreen {
                    seek_in_draw,
                    ..Default::default()
                };
                for frame in 1..=3 {
                    let id = images.expect(frame * 40_000_000, two_scenes().0);
                    screen.ids.push_back(id);
                }
                let seek = screen.seek.clone();
                let current = move || !seek.get();
                let result = if at_end {
                    images.finish(&current, &mut screen)
                } else {
                    images.show(&current, &mut screen)
                };
                assert_eq!(result, Ok(()), "a seek is no fault");
                assert_eq!(
                    screen.swaps.len(),
                    swaps,
                    "end {at_end}, seek in draw {seek_in_draw}"
                );
            }
        }
    }

    #[test]
    fn a_film_whose_only_picture_never_comes_does_not_end_as_good() {
        let mut screen = TestScreen::default();
        let mut images = P5Images::default();
        assert_eq!(images.finish(&|| true, &mut screen), Ok(()), "nothing was due");
        let id = images.expect(40_000_000, two_scenes().0);
        assert!(images.finish(&|| true, &mut screen).is_err());
        assert_eq!(images.finish(&|| false, &mut screen), Ok(()), "a seek is no fault");
        // One was shown and the codec dropped the last.
        screen.ids.push_back(id);
        images.expect(80_000_000, two_scenes().0);
        assert_eq!(images.finish(&|| true, &mut screen), Ok(()));
        assert_eq!(screen.swaps, [40_000_000]);
        // A seek starts anew.
        images.forget();
        images.expect(120_000_000, two_scenes().0);
        assert!(images.finish(&|| true, &mut screen).is_err());
    }

    #[test]
    fn an_image_that_matches_no_picture_does_not_count_as_shown() {
        let mut screen = TestScreen::default();
        let mut images = P5Images::default();
        let id = images.expect(40_000_000, two_scenes().0);
        screen.ids.push_back(id + MATCH_NS + 1);
        assert!(images.finish(&|| true, &mut screen).is_err());
        assert!(screen.swaps.is_empty());
    }

    #[test]
    fn pictures_that_never_come_out_do_not_pile_up() {
        let mut frames = P5Frames::default();
        let mut images = P5Images::default();
        let (params, _) = two_scenes();
        frames.queue(&packet(&fixture_nal()), Framing::AnnexB, 0);
        for stamp in 1..5_000 {
            frames.queue(&NO_RPU, Framing::AnnexB, stamp);
            images.expect(stamp as i64, params.clone());
        }
        assert_eq!(frames.queued.len(), MAX_QUEUED);
        assert_eq!(images.released.len(), MAX_RELEASED);
        assert!(frames.take(4_999).is_some(), "the newest stays");
    }

    /// Scene A is good and scene B is malformed. A seek or a reopen starts with new state.
    #[test]
    fn a_scene_without_known_colour_is_refused_after_each_seek_and_at_the_cut() {
        let (a, b) = (packet(&fixture_nal()), malformed());
        for (start, packet, shown, lost) in [
            ("early", &a, MAX_UNKNOWN, false),
            ("forward", &b, 0, true),
            ("backward", &a, MAX_UNKNOWN, false),
            ("reopen, then forward", &b, 0, true),
        ] {
            let mut frames = P5Frames::default();
            assert_eq!(play(&mut frames, packet, 0, MAX_UNKNOWN), shown, "{start}");
            assert_eq!(frames.colour_lost(false), lost, "{start}");
        }
        let mut cut = P5Frames::default();
        assert_eq!(play(&mut cut, &a, 0, 240), 240);
        assert_eq!(play(&mut cut, &b, 240, MAX_UNKNOWN - 1), 0);
        assert!(!cut.colour_lost(false), "too early");
        assert_eq!(play(&mut cut, &b, 263, 1), 0);
        assert!(cut.colour_lost(false), "across the cut");
    }

    #[test]
    fn a_seek_that_shows_nothing_before_the_end_is_refused() {
        let good = packet(&fixture_nal());
        let mut frames = P5Frames::default();
        play(&mut frames, &malformed(), 0, 3);
        assert!(!frames.colour_lost(false) && frames.colour_lost(true));
        // Good pictures before the target of the seek are not due, so they do not count as shown.
        let mut frames = P5Frames::default();
        for stamp in 0..5 {
            frames.queue(&good, Framing::AnnexB, stamp);
        }
        play(&mut frames, &malformed(), 5, 3);
        assert!(frames.colour_lost(true));
        // Something was shown, or nothing was due.
        let mut frames = P5Frames::default();
        assert!(!frames.colour_lost(true));
        play(&mut frames, &good, 0, 1);
        play(&mut frames, &malformed(), 1, 3);
        assert!(!frames.colour_lost(true));
    }

    #[test]
    fn valid_streams_and_short_damage_are_never_refused() {
        let mut frames = P5Frames::default();
        let most = MAX_UNKNOWN - 1;
        assert_eq!(play(&mut frames, &malformed(), 0, most), 0);
        assert_eq!(play(&mut frames, &packet(&fixture_nal()), 23, 1), 1);
        assert_eq!(play(&mut frames, &malformed(), 24, most), 0);
        assert!(!frames.colour_lost(false) && !frames.colour_lost(true));
        // One RPU and then none: each picture repeats it.
        assert_eq!(play(&mut frames, &other_scene(), 47, 1), 1);
        assert_eq!(play(&mut frames, &NO_RPU, 48, 200), 200);
        assert!(!frames.colour_lost(true));
    }

    #[test]
    fn a_frame_without_known_colour_gives_none() {
        assert_eq!(P5Tracker::default().frame_params(&[62 << 1, 1, 0x19]), None);
        assert_eq!(
            P5Tracker::default().frame_params(&[32 << 1, 1, 0x19, 0x08]),
            None
        );
    }
}
