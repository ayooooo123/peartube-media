//! AV1 on stock dav1d, the VideoLAN C decoder, for the player's optional
//! `dav1d` feature: on macOS and iOS it replaces oxideav-av1 as the software
//! decoder behind VideoToolbox. No other target uses it.
//!
//! The frames are those of oxideav-av1's decoder:
//! the same planes (`[Y]` or `[Y, U, V]`, tight rows, one byte per sample at
//! 8-bit and little-endian `u16` at 10 and 12-bit), the same output
//! description and `Frame::StreamParams` events, and film grain applied unless
//! the `film_grain` option is `false`.
//!
//! When dav1d fails to open, or fails on a packet, the decoder switches to
//! oxideav-av1 for the rest of the stream and logs once per process. It replays
//! the packets since the last keyframe and drops the frames it already
//! returned, so the output continues without a gap.
//!
//! This crate has no `unsafe`: the FFI is in the `dav1d` and `dav1d-sys`
//! binding crates, and only the player's Apple backend depends on this crate.
//! The crate itself builds on every host, so its tests run on Linux too.
//! Without the `link` feature it is empty and needs no libdav1d.

#![forbid(unsafe_code)]
#![cfg(feature = "link")]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use dav1d::{PixelLayout, PlanarImageComponent};
use oxideav_av1::codec_config::Av1CodecConfig;
use oxideav_av1::obu::{ObuIter, ObuType};
use oxideav_av1::sequence_header::{SequenceHeader, parse_sequence_header};
use oxideav_core::{
    CodecId, CodecParameters, ColorSignal, Decoder, Error, ExecutionContext, Frame, Packet, PixelFormat, Rational,
    Result, VideoFrame, VideoPlane,
};

const _: () = assert!(
    cfg!(target_endian = "little"),
    "dav1d's 16-bit samples are copied as they are, and the frames carry little-endian u16"
);

/// Runtime settings for the dav1d decoders made after [`set_settings`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// dav1d's `n_threads`. `Some(0)` lets dav1d pick one per logical CPU.
    /// `None` takes the decoder's `ExecutionContext` budget (the player sets
    /// one thread per CPU), or dav1d's pick without one.
    pub threads: Option<u32>,
    /// dav1d's `max_frame_delay`, the frames decoded in parallel. `None`
    /// picks 3 when the threads resolve to 3 or 4, where dav1d's own pick is
    /// 2, and dav1d's `ceil(sqrt(threads))` otherwise. `Some(1)` is the
    /// lowest latency.
    pub max_frame_delay: Option<u32>,
}

static SETTINGS: RwLock<Settings> = RwLock::new(Settings { threads: None, max_frame_delay: None });

/// Sets the [`Settings`] of the decoders made from now on. dav1d
/// rejects more than 256 threads or frames; the decoder then falls back to
/// oxideav-av1.
pub fn set_settings(settings: Settings) {
    *SETTINGS.write().unwrap_or_else(PoisonError::into_inner) = settings;
}

/// The current [`Settings`].
pub fn settings() -> Settings {
    *SETTINGS.read().unwrap_or_else(PoisonError::into_inner)
}

/// dav1d's thread limit (`DAV1D_MAX_THREADS`).
const MAX_THREADS: usize = 256;

/// The largest picture dav1d accepts, in pixels: 8192 x 8192. Peers send
/// the bitstreams, so a header cannot make dav1d allocate for a larger one.
const FRAME_SIZE_LIMIT: u32 = 8192 * 8192;

/// The bytes of the packets since the last keyframe that are kept for a
/// replay through oxideav-av1. Past it the replay is off until the next
/// keyframe.
const REPLAY_LIMIT: usize = 32 << 20;

fn dav1d_settings(settings: Settings, budget: Option<usize>, film_grain: bool) -> dav1d::Settings {
    let threads = settings.threads.unwrap_or_else(|| budget.map_or(0, |n| n.min(MAX_THREADS) as u32));
    let resolved = match threads {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get()).min(MAX_THREADS),
        n => n as usize,
    };
    let max_frame_delay = settings.max_frame_delay.unwrap_or(if matches!(resolved, 3 | 4) { 3 } else { 0 });
    let mut s = dav1d::Settings::new();
    s.set_n_threads(threads);
    s.set_max_frame_delay(max_frame_delay);
    s.set_apply_grain(film_grain);
    s.set_frame_size_limit(FRAME_SIZE_LIMIT);
    s
}

static WARNED: AtomicBool = AtomicBool::new(false);

fn warn_once(reason: &str) {
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!("codec-dav1d: {reason}; decoding AV1 with oxideav-av1");
    }
}

/// The stream-level part of the output description, from a sequence header:
/// oxideav-av1's `SeqShape`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SeqShape {
    pixel_format: Option<PixelFormat>,
    color: ColorSignal,
    frame_rate: Option<Rational>,
    max_size: (u32, u32),
}

impl SeqShape {
    fn of(seq: &SequenceHeader) -> Self {
        let cc = &seq.color_config;
        let frame_rate = seq.timing_info.as_ref().and_then(|t| {
            if !t.equal_picture_interval || t.num_units_in_display_tick == 0 || t.time_scale == 0 {
                return None;
            }
            let ticks = u64::from(t.num_ticks_per_picture_minus_1.unwrap_or(0)) + 1;
            let den = u64::from(t.num_units_in_display_tick) * ticks;
            Some(Rational::new(i64::from(t.time_scale), den as i64).reduced())
        });
        Self {
            pixel_format: emitted_pixel_format(cc.bit_depth, cc.mono_chrome, cc.subsampling_x, cc.subsampling_y),
            color: ColorSignal::from_code_points(
                cc.color_primaries,
                cc.transfer_characteristics,
                cc.matrix_coefficients,
                cc.color_range,
            ),
            frame_rate,
            max_size: (
                seq.max_frame_width_minus_1.saturating_add(1),
                seq.max_frame_height_minus_1.saturating_add(1),
            ),
        }
    }
}

fn emitted_pixel_format(bit_depth: u8, mono: bool, ss_x: bool, ss_y: bool) -> Option<PixelFormat> {
    Some(match (bit_depth, mono, ss_x, ss_y) {
        (8, true, ..) => PixelFormat::Gray8,
        (10, true, ..) => PixelFormat::Gray10Le,
        (12, true, ..) => PixelFormat::Gray12Le,
        (8, false, true, true) => PixelFormat::Yuv420P,
        (8, false, true, false) => PixelFormat::Yuv422P,
        (8, false, false, false) => PixelFormat::Yuv444P,
        (10, false, true, true) => PixelFormat::Yuv420P10Le,
        (10, false, true, false) => PixelFormat::Yuv422P10Le,
        (10, false, false, false) => PixelFormat::Yuv444P10Le,
        (12, false, true, true) => PixelFormat::Yuv420P12Le,
        (12, false, true, false) => PixelFormat::Yuv422P12Le,
        (12, false, false, false) => PixelFormat::Yuv444P12Le,
        _ => return None,
    })
}

fn config_record_pixel_format(cfg: &Av1CodecConfig) -> Option<PixelFormat> {
    let bit_depth = match (cfg.seq_profile, cfg.high_bitdepth, cfg.twelve_bit) {
        (2, true, true) => 12,
        (_, true, _) => 10,
        _ => 8,
    };
    emitted_pixel_format(bit_depth, cfg.monochrome, cfg.chroma_subsampling_x, cfg.chroma_subsampling_y)
}

/// The configuration OBUs of the extradata: an `av1C` record's tail, or a
/// bare OBU sequence that starts with a sequence header or temporal delimiter.
fn codec_config_obus(extradata: &[u8]) -> &[u8] {
    if let Some(cfg) = Av1CodecConfig::parse(extradata) {
        return &extradata[extradata.len() - cfg.config_obus.len()..];
    }
    match extradata.first() {
        Some(&b) if b & 0x80 == 0 && matches!((b >> 3) & 0xF, 1 | 2) => extradata,
        _ => &[],
    }
}

/// The description of one emitted frame.
#[derive(Clone, Copy, Debug)]
struct OutputShape {
    size: (u32, u32),
    seq: SeqShape,
}

impl OutputShape {
    fn same_output(&self, other: &Self) -> bool {
        self.size == other.size
            && self.seq.pixel_format == other.seq.pixel_format
            && self.seq.color == other.seq.color
            && self.seq.frame_rate == other.seq.frame_rate
    }

    fn to_params(self, codec_id: &CodecId) -> CodecParameters {
        let mut p = CodecParameters::video(codec_id.clone());
        p.width = Some(self.size.0);
        p.height = Some(self.size.1);
        p.pixel_format = self.seq.pixel_format;
        p.frame_rate = self.seq.frame_rate;
        p.color_signal = self.seq.color;
        p
    }
}

/// The IVF file magic: a packet holding a whole IVF file, as oxideav-av1
/// accepts.
const IVF_MAGIC: &[u8; 4] = b"DKIF";

enum Backend {
    /// dav1d opens on the first packet, once the thread budget is known.
    Pending,
    Dav1d(dav1d::Decoder),
    Fallback(Box<dyn Decoder>),
}

/// A packet kept for a replay: the packet without its data, and the data.
type Kept = (Packet, Arc<[u8]>);

/// The AV1 decoder on dav1d, with oxideav-av1 as the fallback.
pub struct Dav1dDecoder {
    params: CodecParameters,
    settings: Settings,
    film_grain: bool,
    budget: Option<ExecutionContext>,
    backend: Backend,
    /// The extradata's configuration OBUs, sent to dav1d when it opens.
    config_obus: Vec<u8>,
    /// Each sequence-header shape with the index of the data unit that
    /// carried it, oldest first. dav1d returns a picture's unit index as its
    /// `offset`.
    shapes: VecDeque<(u64, SeqShape)>,
    next_unit: u64,
    /// Converted frames with their shape and unit index, in output order.
    queue: VecDeque<(VideoFrame, OutputShape, u64)>,
    eof: bool,
    shown: Option<OutputShape>,
    generation: u64,
    /// The first frame of a new shape, returned after its `StreamParams`.
    held: Option<VideoFrame>,
    config_pixel_format: Option<PixelFormat>,
    /// The packets from the last keyframe on, for a replay.
    replay: Vec<Kept>,
    replay_bytes: usize,
    replay_on: bool,
    /// The unit index of the last keyframe.
    gop_start: u64,
    /// Frames of units from `gop_start` on that left the queue.
    emitted_in_gop: usize,
    /// Replayed frames the fallback decoder still has to drop.
    skip: usize,
}

impl Dav1dDecoder {
    /// A decoder for `params` with the current [`settings`]. It fails only on
    /// an unknown `film_grain` value, as oxideav-av1's does.
    pub fn new(params: &CodecParameters) -> Result<Self> {
        Self::with_settings(params, settings())
    }

    /// A decoder for `params` with `settings` instead of the current ones.
    pub fn with_settings(params: &CodecParameters, settings: Settings) -> Result<Self> {
        let mut film_grain = true;
        for (k, v) in params.options.iter() {
            if k == "film_grain" {
                film_grain = match v {
                    "true" | "1" | "on" => true,
                    "false" | "0" | "off" => false,
                    _ => return Err(Error::invalid(format!("codec-dav1d: option {k}={v:?}"))),
                };
            }
        }
        let config_obus = codec_config_obus(&params.extradata).to_vec();
        let mut decoder = Self {
            params: params.clone(),
            settings,
            film_grain,
            budget: None,
            backend: Backend::Pending,
            config_obus,
            shapes: VecDeque::new(),
            next_unit: 0,
            queue: VecDeque::new(),
            eof: false,
            shown: None,
            generation: 0,
            held: None,
            config_pixel_format: Av1CodecConfig::parse(&params.extradata)
                .as_ref()
                .and_then(config_record_pixel_format),
            replay: Vec::new(),
            replay_bytes: 0,
            replay_on: true,
            gop_start: 0,
            emitted_in_gop: 0,
            skip: 0,
        };
        if !decoder.config_obus.is_empty() {
            let obus = std::mem::take(&mut decoder.config_obus);
            decoder.observe(0, &obus);
            decoder.config_obus = obus;
            decoder.next_unit = 1;
            decoder.gop_start = 1;
        }
        Ok(decoder)
    }

    /// Whether dav1d decodes the stream: `false` before the first packet and
    /// after a fallback to oxideav-av1.
    pub fn uses_dav1d(&self) -> bool {
        matches!(self.backend, Backend::Dav1d(_))
    }

    /// Records the sequence headers in data unit `unit`.
    fn observe(&mut self, unit: u64, data: &[u8]) {
        for obu in ObuIter::new(data) {
            let Ok(obu) = obu else { break };
            if obu.obu_type != ObuType::SequenceHeader {
                continue;
            }
            let Ok(seq) = parse_sequence_header(obu.payload) else { continue };
            let shape = SeqShape::of(&seq);
            if self.shapes.back().is_none_or(|&(_, last)| last != shape) {
                self.shapes.push_back((unit, shape));
            }
        }
    }

    fn open(&mut self) -> Result<()> {
        let settings = dav1d_settings(self.settings, self.budget.as_ref().map(|c| c.threads), self.film_grain);
        match dav1d::Decoder::with_settings(&settings) {
            Ok(dec) => {
                self.backend = Backend::Dav1d(dec);
                if !self.config_obus.is_empty() {
                    let obus: Arc<[u8]> = Arc::from(std::mem::take(&mut self.config_obus));
                    if let Err(e) = self.send_unit(obus, 0, None, None) {
                        self.fall_back(&format!("dav1d rejected the configuration OBUs: {e}"))?;
                    }
                }
            }
            Err(e) => {
                self.fall_back(&format!("dav1d_open failed: {e}"))?;
            }
        }
        Ok(())
    }

    /// Sends one data unit to dav1d and takes at most one picture, the
    /// pattern dav1d's frame threading wants.
    fn send_unit(
        &mut self,
        data: Arc<[u8]>,
        unit: u64,
        pts: Option<i64>,
        duration: Option<i64>,
    ) -> std::result::Result<(), String> {
        let Backend::Dav1d(dec) = &mut self.backend else { unreachable!("dav1d is open") };
        match dec.send_data(data, Some(unit as i64), pts, duration) {
            Ok(()) => {}
            Err(e) if e.is_again() => loop {
                take_picture(dec, &mut self.shapes, &mut self.queue)?;
                match dec.send_pending_data() {
                    Ok(()) => break,
                    Err(e) if e.is_again() => {}
                    Err(e) => return Err(e.to_string()),
                }
            },
            Err(e) => return Err(e.to_string()),
        }
        take_picture(dec, &mut self.shapes, &mut self.queue)?;
        Ok(())
    }

    /// Keeps `packet` for a replay; a keyframe starts the list again.
    fn keep(&mut self, packet: &Packet, data: &Arc<[u8]>) {
        if packet.flags.keyframe {
            self.replay.clear();
            self.replay_bytes = 0;
            self.replay_on = true;
            self.gop_start = self.next_unit;
            self.emitted_in_gop = 0;
        }
        if !self.replay_on {
            return;
        }
        self.replay_bytes += data.len();
        if self.replay_bytes > REPLAY_LIMIT {
            self.replay = Vec::new();
            self.replay_on = false;
            return;
        }
        let header = Packet {
            stream_index: packet.stream_index,
            time_base: packet.time_base,
            pts: packet.pts,
            dts: packet.dts,
            duration: packet.duration,
            flags: packet.flags,
            data: Vec::new(),
        };
        self.replay.push((header, Arc::clone(data)));
    }

    /// Switches to oxideav-av1. Returns whether the packets from the last
    /// keyframe on, the current one included, were replayed into it.
    fn fall_back(&mut self, reason: &str) -> Result<bool> {
        warn_once(reason);
        let mut inner = oxideav_av1::registry::make_decoder(&self.params)?;
        if let Some(ctx) = &self.budget {
            inner.set_execution_context(ctx);
        }
        let replayed = self.replay_on && matches!(self.backend, Backend::Dav1d(_));
        self.generation = self.generation.wrapping_add(1);
        if replayed {
            // The replay makes the queued frames again.
            self.queue.clear();
            self.skip = self.emitted_in_gop;
            for (header, data) in std::mem::take(&mut self.replay) {
                let packet = Packet { data: data.to_vec(), ..header };
                if inner.send_packet(&packet).is_err() {
                    // oxideav-av1 fails on it too: go on from the next packet.
                    break;
                }
            }
        }
        self.replay = Vec::new();
        self.replay_on = false;
        if self.eof {
            inner.flush()?;
        }
        self.backend = Backend::Fallback(inner);
        Ok(replayed)
    }

    /// Takes a frame off the queue, as oxideav-av1 returns it.
    fn emit(&mut self, (video, shape, unit): (VideoFrame, OutputShape, u64)) -> Frame {
        if unit >= self.gop_start {
            self.emitted_in_gop += 1;
        }
        let changed = self.shown.is_some_and(|prev| !prev.same_output(&shape));
        self.shown = Some(shape);
        if changed {
            self.generation = self.generation.wrapping_add(1);
            self.held = Some(video);
            return Frame::StreamParams(Box::new(shape.to_params(&self.params.codec_id)));
        }
        Frame::Video(video)
    }

    fn own_output_params(&self) -> Option<CodecParameters> {
        let shape = self.shown.or_else(|| {
            let &(_, seq) = self.shapes.back()?;
            Some(OutputShape { size: seq.max_size, seq })
        });
        match shape {
            Some(shape) => Some(shape.to_params(&self.params.codec_id)),
            None => {
                let mut p = CodecParameters::video(self.params.codec_id.clone());
                p.pixel_format = Some(self.config_pixel_format?);
                Some(p)
            }
        }
    }
}

/// Takes one picture from dav1d, if one is ready, onto the queue.
fn take_picture(
    dec: &mut dav1d::Decoder,
    shapes: &mut VecDeque<(u64, SeqShape)>,
    queue: &mut VecDeque<(VideoFrame, OutputShape, u64)>,
) -> std::result::Result<bool, String> {
    let picture = match dec.get_picture() {
        Ok(picture) => picture,
        Err(e) if e.is_again() => return Ok(false),
        Err(e) => return Err(e.to_string()),
    };
    let unit = picture.offset().max(0) as u64;
    while shapes.len() > 1 && shapes[1].0 <= unit {
        shapes.pop_front();
    }
    let Some(&(_, seq)) = shapes.front() else {
        return Err("a picture without a parsed sequence header".into());
    };
    let shape = OutputShape { size: (picture.width(), picture.height()), seq };
    queue.push_back((picture_to_frame(&picture), shape, unit));
    Ok(true)
}

/// Copies a dav1d picture into oxideav-av1's frame layout: tight rows at the
/// visible size.
fn picture_to_frame(picture: &dav1d::Picture) -> VideoFrame {
    let bytes_per_sample = if picture.bit_depth() > 8 { 2 } else { 1 };
    let (width, height) = (picture.width() as usize, picture.height() as usize);
    let (components, ss_x, ss_y): (&[PlanarImageComponent], usize, usize) = match picture.pixel_layout() {
        PixelLayout::I400 => (&[PlanarImageComponent::Y], 0, 0),
        PixelLayout::I420 => (&[PlanarImageComponent::Y, PlanarImageComponent::U, PlanarImageComponent::V], 1, 1),
        PixelLayout::I422 => (&[PlanarImageComponent::Y, PlanarImageComponent::U, PlanarImageComponent::V], 1, 0),
        PixelLayout::I444 => (&[PlanarImageComponent::Y, PlanarImageComponent::U, PlanarImageComponent::V], 0, 0),
    };
    let planes = components
        .iter()
        .map(|&component| {
            let (w, h) = match component {
                PlanarImageComponent::Y => (width, height),
                _ => ((width + ss_x) >> ss_x, (height + ss_y) >> ss_y),
            };
            let row = w * bytes_per_sample;
            let stride = picture.stride(component) as usize;
            let src = picture.plane(component);
            let data = if stride == row {
                src[..row * h].to_vec()
            } else {
                let mut data = Vec::with_capacity(row * h);
                for line in src.chunks(stride).take(h) {
                    data.extend_from_slice(&line[..row]);
                }
                data
            };
            VideoPlane { stride: row, data }
        })
        .collect();
    VideoFrame { pts: picture.timestamp(), planes }
}

impl Decoder for Dav1dDecoder {
    fn codec_id(&self) -> &CodecId {
        &self.params.codec_id
    }

    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if matches!(self.backend, Backend::Pending) && !packet.data.is_empty() {
            self.open()?;
        }
        match &mut self.backend {
            Backend::Fallback(inner) => return inner.send_packet(packet),
            Backend::Pending => return Ok(()),
            Backend::Dav1d(_) => {}
        }
        let data: Arc<[u8]> = Arc::from(packet.data.as_slice());
        self.keep(packet, &data);
        let sent = if data.len() >= 4 && &data[..4] == IVF_MAGIC {
            match oxideav_av1::ivf::IvfReader::new(&data).and_then(|r| r.read_all()) {
                Ok(records) => records.into_iter().try_for_each(|record| {
                    let unit = self.next_unit;
                    self.next_unit += 1;
                    self.observe(unit, &record.payload);
                    self.send_unit(Arc::from(record.payload), unit, packet.pts, packet.duration)
                }),
                Err(e) => Err(format!("{e:?}")),
            }
        } else {
            let unit = self.next_unit;
            self.next_unit += 1;
            self.observe(unit, &data);
            self.send_unit(data, unit, packet.pts, packet.duration)
        };
        if let Err(e) = sent
            && !self.fall_back(&format!("dav1d failed on a packet: {e}"))?
            && let Backend::Fallback(inner) = &mut self.backend
        {
            return inner.send_packet(packet);
        }
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Frame> {
        if let Some(frame) = self.held.take() {
            return Ok(Frame::Video(frame));
        }
        if let Some(entry) = self.queue.pop_front() {
            return Ok(self.emit(entry));
        }
        match &mut self.backend {
            Backend::Fallback(inner) => loop {
                let frame = inner.receive_frame()?;
                if self.skip == 0 {
                    return Ok(frame);
                }
                if let Frame::Video(_) = frame {
                    self.skip -= 1;
                }
            },
            Backend::Pending => Err(if self.eof { Error::Eof } else { Error::NeedMore }),
            Backend::Dav1d(dec) => {
                if !self.eof {
                    return Err(Error::NeedMore);
                }
                // Draining: each call without new data returns the next
                // delayed picture until none is left.
                match take_picture(dec, &mut self.shapes, &mut self.queue) {
                    Ok(true) => {
                        let entry = self.queue.pop_front().expect("a picture was queued");
                        Ok(self.emit(entry))
                    }
                    Ok(false) => Err(Error::Eof),
                    Err(e) => {
                        self.fall_back(&format!("dav1d failed while draining: {e}"))?;
                        self.receive_frame()
                    }
                }
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        self.eof = true;
        match &mut self.backend {
            Backend::Fallback(inner) => inner.flush(),
            _ => Ok(()),
        }
    }

    fn reset(&mut self) -> Result<()> {
        self.queue.clear();
        self.held = None;
        self.eof = false;
        self.replay.clear();
        self.replay_bytes = 0;
        self.replay_on = true;
        self.gop_start = self.next_unit;
        self.emitted_in_gop = 0;
        self.skip = 0;
        while self.shapes.len() > 1 {
            self.shapes.pop_front();
        }
        match &mut self.backend {
            Backend::Fallback(inner) => inner.reset(),
            Backend::Dav1d(dec) => {
                dec.flush();
                Ok(())
            }
            Backend::Pending => Ok(()),
        }
    }

    fn set_execution_context(&mut self, ctx: &ExecutionContext) {
        if let Backend::Fallback(inner) = &mut self.backend {
            inner.set_execution_context(ctx);
        }
        self.budget = Some(ctx.clone());
    }

    fn output_params(&self) -> Option<CodecParameters> {
        match &self.backend {
            Backend::Fallback(inner) => inner.output_params().or_else(|| self.own_output_params()),
            _ => self.own_output_params(),
        }
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        if let Backend::Fallback(inner) = &self.backend
            && let Some(format) = inner.output_pixel_format()
        {
            return Some(format);
        }
        match (self.shown, self.queue.front()) {
            (Some(shape), _) => shape.seq.pixel_format,
            (None, Some((_, shape, _))) => shape.seq.pixel_format,
            (None, None) => self.own_output_params().and_then(|p| p.pixel_format),
        }
    }

    fn output_video_dimensions(&self) -> Option<(u32, u32)> {
        if let Backend::Fallback(inner) = &self.backend
            && let Some(size) = inner.output_video_dimensions()
        {
            return Some(size);
        }
        self.shown
            .map(|shape| shape.size)
            .or_else(|| self.queue.front().map(|(_, shape, _)| shape.size))
            .filter(|&(w, h)| w > 0 && h > 0)
    }

    fn output_params_generation(&self) -> u64 {
        match &self.backend {
            Backend::Fallback(inner) => self.generation.wrapping_add(inner.output_params_generation()),
            _ => self.generation,
        }
    }
}
