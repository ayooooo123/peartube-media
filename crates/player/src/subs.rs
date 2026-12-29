//! Subtitle pipeline: packets → cues → `SubtitleSink::show` on the clock.
//!
//! Text uses runtime fonts; ASS retains its event data and renders on the
//! clock, including animation and collision placement. WebVTT keeps W3C
//! cue layout. Bitmap subtitles (PGS, DVB, VobSub, ...)
//! decode to display states: an RGBA canvas the size of the subtitle plane,
//! shown from its pts until its [`VideoFrame::display_duration`] runs out
//! or, without one, until the next frame of the stream replaces it (a blank
//! canvas clears the screen). The sink gets a bitmap state cropped to its
//! visible pixels, positioned on the canvas, with the canvas size as the
//! space it scales to the video.

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use oxideav_core::{Decoder, Frame, Packet, PacketMetadata, TimeBase, VideoFrame};
use parking_lot::Condvar;

use crate::backend::{Clock, SubtitleImage, SubtitleSink};
use crate::clock::current_monotonic_ns;
use crate::engine::Lane;
use crate::webvtt::{ease, layout_cue, place, stack_region, CueInfo, Layout, Rect, RegionSlot, TextCue, WebVttTrack, SCROLL};

/// Longest the pipeline waits without looking at the clock again. The lane
/// wakes it on everything that matters (a packet, a seek, the clock starting
/// or stopping, a retire, the player stopping); this only bounds a missed
/// wake.
const MAX_WAIT: Duration = Duration::from_millis(100);

/// Largest bitmap canvas shown: the bitmap decoders' canvas cap.
const MAX_CANVAS_SIDE: usize = 4096;
const MAX_CANVAS_PIXELS: usize = 4096 * 4096;

/// Decoded cues waiting for their start, bounded by owned bytes rather than
/// cue count: a dense burst must not crowd out the cues following it.
const MAX_PENDING_BYTES: usize = 64 << 20;

/// Text cues up at once, at most: past either bound the earliest up go
/// first.
const MAX_TEXT_UP: usize = 64;
const MAX_TEXT_UP_BYTES: usize = 64 << 20;

/// The space text cues render in: the video's (at least 320x240), scaled
/// down to at most `MAX_CANVAS_PIXELS` (8K video renders text in 5461x3072;
/// the sink scales it to the video). A full canvas, and so any one cue,
/// then stays within 64 MiB.
pub fn text_space(video_width: u32, video_height: u32) -> (u32, u32) {
    let (width, height) = (u64::from(video_width.max(320)), u64::from(video_height.max(240)));
    let max = MAX_CANVAS_PIXELS as u64;
    if width * height <= max {
        return (width as u32, height as u32);
    }
    let scale = (max as f64 / (width * height) as f64).sqrt();
    // Each side at least a pixel, and their product within the bound: an
    // extreme shape gives up width for the pixel of height it keeps.
    let width = ((width as f64 * scale) as u64).clamp(1, max);
    let height = ((height as f64 * scale) as u64).clamp(1, max / width);
    (width as u32, height as u32)
}

/// A WebVTT cue's `text` as the player draws it with no settings and no
/// style sheet, alone on the text canvas of a `video_width x
/// video_height` video: its default line box on the canvas's bottom
/// (an empty image when nothing is visible).
pub fn render_webvtt_text(text: &str, video_width: u32, video_height: u32) -> SubtitleImage {
    let canvas = text_space(video_width, video_height);
    let track = WebVttTrack::new(b"");
    let info = CueInfo { settings: Default::default(), id: String::new(), nodes: subs_text::webvtt_cue::parse(text) };
    let cue = oxideav_core::SubtitleCue { start_us: 0, end_us: 0, style_ref: None, positioning: None, segments: Vec::new() };
    let laid = layout_cue(&cue, Some(&info), &track, canvas);
    OnScreen::new(canvas, Vec::new()).alone(&laid).unwrap_or(SubtitleImage { x: 0, y: 0, width: 0, height: 0, rgba: Vec::new() })
}

/// Renders one text/ASS cue on a canvas of `text_space(video_width,
/// video_height)` and crops it to its visible pixels, positioned on that
/// canvas (an empty image when nothing is visible).
pub fn render_text_cue(
    cue: &oxideav_core::SubtitleCue,
    video_width: u32,
    video_height: u32,
) -> SubtitleImage {
    crate::ass::render_cue(cue, text_space(video_width, video_height))
}

/// The visible (non-transparent) pixels of a `width x height` RGBA plane
/// with `stride` bytes per row, as an image positioned on it; `None` when
/// none is visible.
fn visible(data: &[u8], stride: usize, width: usize, height: usize) -> Option<SubtitleImage> {
    let rows = || data.chunks_exact(stride).take(height).map(|row| &row[..width * 4]);
    let (mut left, mut right, mut top, mut bottom) = (width, 0, height, 0);
    for (y, row) in rows().enumerate() {
        let Some(first) = row.chunks_exact(4).position(|px| px[3] != 0) else {
            continue;
        };
        let last = row.chunks_exact(4).rposition(|px| px[3] != 0).unwrap_or(first);
        left = left.min(first);
        right = right.max(last + 1);
        top = top.min(y);
        bottom = y + 1;
    }
    (left < right).then(|| {
        let mut rgba = Vec::with_capacity((right - left) * (bottom - top) * 4);
        for row in rows().skip(top).take(bottom - top) {
            rgba.extend_from_slice(&row[left * 4..right * 4]);
        }
        SubtitleImage {
            x: left as i32,
            y: top as i32,
            width: (right - left) as u32,
            height: (bottom - top) as u32,
            rgba,
        }
    })
}

/// [`visible`] of a tightly packed `width x height` RGBA plane.
pub(crate) fn visible_image(rgba: &[u8], width: usize, height: usize) -> Option<SubtitleImage> {
    visible(rgba, width * 4, width, height)
}

/// One bitmap display state, as the sink gets it.
#[derive(Clone, Debug)]
pub struct BitmapCue {
    /// Size of the subtitle plane the canvas covers: the coordinate space of
    /// `image`, which the sink scales to the video.
    pub canvas_width: u32,
    pub canvas_height: u32,
    /// The canvas cropped to its visible (non-transparent) pixels; `None`
    /// when the canvas is blank, which clears the screen.
    pub image: Option<SubtitleImage>,
}

/// Reads one bitmap display state: an RGBA canvas `VideoFrame` (straight
/// alpha, `stride / 4` pixels wide, `stride` bytes per row) as bitmap
/// subtitle decoders emit it. `None` when the frame is no such canvas or is
/// larger than the engine's video limits.
pub fn extract_bitmap_cue(frame: &VideoFrame) -> Option<BitmapCue> {
    let plane = frame.image_planes().first()?;
    let stride = plane.stride;
    if stride == 0 || stride % 4 != 0 {
        return None;
    }
    let (width, height) = (stride / 4, plane.data.len() / stride);
    if width == 0
        || height == 0
        || width > MAX_CANVAS_SIDE
        || height > MAX_CANVAS_SIDE
        || width * height > MAX_CANVAS_PIXELS
    {
        return None;
    }
    Some(BitmapCue {
        canvas_width: width as u32,
        canvas_height: height as u32,
        image: visible(&plane.data, stride, width, height),
    })
}

/// `ticks` of `time_base` as media time; negative times are 0.
fn media_time(ticks: i64, time_base: TimeBase) -> Duration {
    if !time_base.is_valid() || ticks <= 0 {
        return Duration::ZERO;
    }
    let nanos = time_base.rescale(ticks, TimeBase::new(1, 1_000_000_000));
    Duration::from_nanos(nanos.max(0) as u64)
}

/// One decoded subtitle: what goes on screen from `start`.
struct Cue {
    start: Duration,
    /// When it leaves the screen; `None` until the next cue of the stream
    /// replaces it (a bitmap state without a display duration).
    end: Option<Duration>,
    content: Content,
}

impl Cue {
    /// Owned bytes, including the cue itself even when its image is empty.
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + match &self.content {
            Content::Text(text) => text.image.rgba.len() + region_bytes(&text.layout),
            Content::Bitmap(state) => state.image.as_ref().map_or(0, |image| image.rgba.len()),
            Content::Ass(event) => event.text.len() + event.name.len() + event.effect.len(),
        }
    }
}

/// Bytes of the lines a region cue keeps to restack them.
fn region_bytes(layout: &Layout) -> usize {
    match layout {
        Layout::Region(slot) => slot.block.rgba.len(),
        _ => 0,
    }
}

enum Content {
    /// An ASS event, still unrendered so animation follows the clock.
    Ass(subs_render::track::Event),
    /// A text cue on a video-sized canvas; it shares the screen with the
    /// text cues it overlaps.
    Text(TextCue),
    /// A bitmap display state: it replaces whatever is up.
    Bitmap(BitmapCue),
}

/// What a decoded `frame` puts on screen. `vtt` is a WebVTT track's
/// placement context and what its packet says of the cue.
fn decoded_cue(
    frame: Frame,
    packet: &Packet,
    time_base: TimeBase,
    width: u32,
    height: u32,
    vtt: Option<(&WebVttTrack, Option<&CueInfo>)>,
) -> Option<Cue> {
    match frame {
        // Text cues carry their styles; bitmap frames carry canvas size, pixel
        // layout and palette. Stream shape cannot add rendering information here.
        Frame::StreamParams(_) => None,
        Frame::Subtitle(cue) => {
            let start = Duration::from_micros(cue.start_us.max(0) as u64);
            let end = Duration::from_micros(cue.end_us.max(cue.start_us).max(0) as u64);
            if cue.style_ref.as_deref() == Some(subs_cc::STATE_STYLE) {
                // A caption screen: a display state, up until the next one
                // replaces it (or its end), as bitmap states are.
                let image = render_text_cue(&cue, width, height);
                let (canvas_width, canvas_height) = text_space(width, height);
                let end = (cue.end_us != i64::MAX).then_some(end);
                let image = (image.width > 0).then_some(image);
                return Some(Cue { start, end, content: Content::Bitmap(BitmapCue { canvas_width, canvas_height, image }) });
            }
            if let Some((track, info)) = vtt {
                let text = layout_cue(&cue, info, track, text_space(width, height));
                Some(Cue { start, end: Some(end), content: Content::Text(text) })
            } else {
                crate::ass::prepare_fonts();
                Some(Cue { start, end: Some(end), content: Content::Ass(crate::ass::event(&cue)) })
            }
        }
        Frame::Video(vf) => {
            let start = media_time(vf.pts.or(packet.pts).unwrap_or(0), time_base);
            let end = vf.display_duration().and_then(|d| start.checked_add(d));
            let state = extract_bitmap_cue(&vf)?;
            Some(Cue { start, end, content: Content::Bitmap(state) })
        }
        _ => None,
    }
}

/// A text cue up: when it goes, and, in a region, what it is stacked
/// from.
struct TextUp {
    end: Duration,
    region: Option<RegionSlot>,
}

/// A scrolling region moving its lines up: since `start`, from `from`
/// pixels below their resting place.
struct Slide {
    region: usize,
    start: Duration,
    from: i64,
}

impl Slide {
    /// How far below their resting place the lines are at `now`.
    fn lift(&self, now: Duration) -> i64 {
        let t = now.saturating_sub(self.start).as_secs_f64() / SCROLL.as_secs_f64();
        (self.from as f64 * (1.0 - ease(t))).round() as i64
    }
}

/// How often a scroll under way is redrawn.
const SLIDE_FRAME: Duration = Duration::from_millis(33);

/// What is on screen: text cues, or one bitmap state (a stream carries one
/// kind; a cue of the other kind replaces everything up).
#[derive(Default)]
struct OnScreen {
    /// The text cues up, as shown: a WebVTT cue where it was placed, a
    /// region's cue clipped to its region (possibly to nothing).
    text: Vec<SubtitleImage>,
    /// For each of `text`, when it goes and its region.
    text_up: Vec<TextUp>,
    /// The bitmap state and when it goes, if it has an end.
    bitmap: Option<(BitmapCue, Option<Duration>)>,
    /// The text canvas, and the region boxes WebVTT cues keep off.
    canvas: (u32, u32),
    regions: Vec<Rect>,
    /// Scrolling regions moving their lines up, and the time the screen
    /// is drawn for.
    slides: Vec<Slide>,
    now: Duration,
    ass: Option<subs_render::Track>,
    ass_image: Option<SubtitleImage>,
    ass_frame: Option<Duration>,
}

impl OnScreen {
    fn new(canvas: (u32, u32), regions: Vec<Rect>) -> OnScreen {
        OnScreen { canvas, regions, ..OnScreen::default() }
    }

    fn canvas_rect(&self) -> Rect {
        Rect { x: 0, y: 0, w: i64::from(self.canvas.0), h: i64::from(self.canvas.1) }
    }

    /// When the next thing on screen goes.
    fn next_end(&self) -> Option<Duration> {
        let bitmap = self.bitmap.as_ref().and_then(|(_, end)| *end);
        let ass = self.ass.iter().flat_map(|t| &t.events).map(|e| Duration::from_millis(e.start.saturating_add(e.duration).max(0) as u64));
        self.text_up.iter().map(|up| up.end).chain(bitmap).chain(ass).min()
    }

    /// When a scroll under way is next redrawn: a frame on, or its end.
    fn next_frame(&self) -> Option<Duration> {
        self.slides.iter().map(|s| (self.now + SLIDE_FRAME).min(s.start + SCROLL).max(self.now + Duration::from_millis(1))).chain(self.ass_frame).min()
    }

    /// Moves the scrolls under way on to `now`; true when anything moved.
    fn animate(&mut self, now: Duration) -> bool {
        if self.slides.is_empty() {
            return false;
        }
        self.now = now;
        self.restack();
        true
    }

    /// Takes down everything that goes at or before `at`.
    fn expire(&mut self, at: Duration) {
        if let Some(track) = &mut self.ass {
            let ms = at.as_millis().min(i64::MAX as u128) as i64;
            track.events.retain(|e| e.start.saturating_add(e.duration) > ms);
        }
        self.now = self.now.max(at);
        if self.bitmap.as_ref().is_some_and(|(_, end)| end.is_some_and(|end| end <= at)) {
            self.bitmap = None;
        }
        let before = self.text.len();
        let mut i = 0;
        while i < self.text.len() {
            if self.text_up[i].end <= at {
                self.text.remove(i);
                self.text_up.remove(i);
            } else {
                i += 1;
            }
        }
        if self.text.len() != before {
            self.restack();
        }
    }

    /// A text cue shown on its own (no other cue up), where it goes;
    /// `None` when it is not shown. A cue with nothing visible shows as
    /// the empty image every text cue without pixels shows as.
    fn alone(&self, text: &TextCue) -> Option<SubtitleImage> {
        match &text.layout {
            Layout::Region(slot) => stack_region(&[slot], 0).pop().filter(|image| image.width > 0),
            _ if text.image.width == 0 => Some(text.image.clone()),
            layout => {
                let mut image = text.image.clone();
                place(&mut image, layout, &self.regions, self.canvas_rect()).then_some(image)
            }
        }
    }

    fn put(&mut self, cue: Cue) {
        self.now = self.now.max(cue.start);
        match cue.content {
            Content::Ass(event) => {
                self.bitmap = None;
                let track = self.ass.get_or_insert_with(crate::ass::default_track);
                if track.events.len() >= MAX_TEXT_UP { track.events.remove(0); }
                track.events.push(event);
            }
            Content::Text(TextCue { mut image, layout }) => {
                self.bitmap = None;
                let region = match layout {
                    Layout::Region(slot) => {
                        // A scrolling region with lines up moves them up to
                        // make room (§7.1: a 0.433 s transition of its top),
                        // carrying on from a scroll under way.
                        let up = self.text_up.iter().any(|up| up.region.as_ref().is_some_and(|s| s.region == slot.region));
                        if slot.scroll_up && up {
                            let now = self.now;
                            let left = self.slides.iter().find(|s| s.region == slot.region).map_or(0, |s| s.lift(now));
                            self.slides.retain(|s| s.region != slot.region);
                            self.slides.push(Slide { region: slot.region, start: now, from: left + slot.block_height });
                        }
                        Some(slot)
                    }
                    layout => {
                        // Off the regions and the cues up, as they were
                        // placed (§7.1: a cue shown keeps its boxes).
                        let mut obstacles = self.regions.clone();
                        let up = self.text.iter().zip(&self.text_up);
                        obstacles.extend(up.filter(|(image, up)| up.region.is_none() && image.width > 0).map(|(image, _)| Rect::of(image)));
                        if !place(&mut image, &layout, &obstacles, self.canvas_rect()) {
                            return;
                        }
                        None
                    }
                };
                self.text.push(image);
                self.text_up.push(TextUp { end: cue.end.unwrap_or(cue.start), region });
                // Past MAX_TEXT_UP*, the earliest up go first. Text renders
                // within MAX_CANVAS_PIXELS (`text_space`), so a cue alone
                // never outgrows the bytes.
                let bytes = |on: &OnScreen| {
                    let regions: usize = on.text_up.iter().filter_map(|up| up.region.as_ref()).map(|slot| slot.block.rgba.len()).sum();
                    on.text.iter().map(|image| image.rgba.len()).sum::<usize>() + regions
                };
                while !self.text.is_empty() && (self.text.len() > MAX_TEXT_UP || bytes(self) > MAX_TEXT_UP_BYTES) {
                    self.text.remove(0);
                    self.text_up.remove(0);
                }
                self.restack();
            }
            Content::Bitmap(state) => {
                self.text.clear();
                self.text_up.clear();
                self.slides.clear();
                if let Some(track) = &mut self.ass { track.flush_events(); }
                self.ass_image = None;
                self.ass_frame = None;
                // A blank state has already cleared the screen; its own
                // nominal duration must not delay EOF or schedule a second
                // clear (DVB attaches its page timeout to blank states too).
                let end = state.image.as_ref().and(cue.end);
                self.bitmap = Some((state, end));
            }
        }
    }

    /// Stacks each region's cues again (§7.1: from the region's bottom,
    /// the latest lowest, clipped to the region), a scroll under way
    /// where one is; a finished scroll ends.
    fn restack(&mut self) {
        let now = self.now;
        self.slides.retain(|s| now < s.start + SCROLL);
        let (text, text_up, slides) = (&mut self.text, &self.text_up, &self.slides);
        let mut regions: Vec<usize> = text_up.iter().filter_map(|up| up.region.as_ref().map(|slot| slot.region)).collect();
        regions.sort_unstable();
        regions.dedup();
        for region in regions {
            let members: Vec<(usize, &RegionSlot)> = text_up
                .iter()
                .enumerate()
                .filter_map(|(i, up)| up.region.as_ref().filter(|slot| slot.region == region).map(|slot| (i, slot)))
                .collect();
            let slots: Vec<&RegionSlot> = members.iter().map(|&(_, slot)| slot).collect();
            let lift = slides.iter().find(|s| s.region == region).map_or(0, |s| s.lift(now));
            for ((i, _), image) in members.iter().zip(stack_region(&slots, lift)) {
                text[*i] = image;
            }
        }
    }

    fn render_ass(&mut self, now: Duration) {
        let Some(track) = &mut self.ass else { return };
        let frame = crate::ass::render(track, now.as_millis().min(i64::MAX as u128) as i64, self.canvas);
        self.ass_frame = frame.animated.then(|| now.saturating_add(SLIDE_FRAME));
        self.ass_image = (frame.image.width > 0).then(|| crate::ass::image(frame.image));
    }

    fn clear(&mut self) {
        self.text.clear();
        self.text_up.clear();
        self.bitmap = None;
        self.slides.clear();
        if let Some(track) = &mut self.ass { track.flush_events(); }
        self.ass_image = None;
        self.ass_frame = None;
    }
}

/// Applies, in time order, every change due by `now`: things going at their
/// end and pending cues coming up at their start (an end before a start at
/// the same time). True when anything changed.
fn advance(on: &mut OnScreen, pending: &mut VecDeque<Cue>, now: Duration) -> bool {
    let mut changed = false;
    loop {
        let end = on.next_end().filter(|&end| end <= now);
        let start = pending.front().map(|cue| cue.start).filter(|&start| start <= now);
        match (end, start) {
            (Some(end), start) if start.is_none_or(|start| end <= start) => on.expire(end),
            (_, Some(_)) => {
                if let Some(cue) = pending.pop_front() {
                    on.put(cue);
                }
            }
            _ => return changed,
        }
        changed = true;
    }
}

/// Drops the cues due last while their owned bytes exceed the budget.
fn bound(pending: &mut VecDeque<Cue>) {
    let mut bytes: usize = pending.iter().map(Cue::bytes).sum();
    while !pending.is_empty() && bytes > MAX_PENDING_BYTES {
        if let Some(dropped) = pending.pop_back() {
            bytes -= dropped.bytes();
        }
    }
}

/// The sink, and whether anything is up on it.
struct Screen {
    sink: Box<dyn SubtitleSink>,
    /// The space text cues are rendered in.
    video_width: u32,
    video_height: u32,
    shown: bool,
}

impl Screen {
    /// Shows `images` laid out in a `width x height` space; a clear when
    /// nothing is up is skipped.
    fn put(&mut self, images: &[SubtitleImage], width: u32, height: u32) {
        if images.is_empty() && !self.shown {
            return;
        }
        self.sink.show(images, width, height);
        self.shown = !images.is_empty();
    }

    fn show(&mut self, on: &OnScreen) {
        match &on.bitmap {
            Some((state, _)) => {
                let images = state.image.as_ref().map(std::slice::from_ref).unwrap_or_default();
                self.put(images, state.canvas_width, state.canvas_height);
            }
            None if on.ass.is_some() => {
                let images = on.ass_image.as_ref().map(std::slice::from_ref).unwrap_or_default();
                self.put(images, self.video_width, self.video_height);
            }
            None if self.has_clipped(on) => {
                // A region's cue clipped to nothing is not shown.
                let images: Vec<SubtitleImage> = on
                    .text
                    .iter()
                    .zip(&on.text_up)
                    .filter(|(image, up)| up.region.is_none() || image.width > 0)
                    .map(|(image, _)| image.clone())
                    .collect();
                self.put(&images, self.video_width, self.video_height);
            }
            None => self.put(&on.text, self.video_width, self.video_height),
        }
    }

    /// A region's cue up is clipped to nothing.
    fn has_clipped(&self, on: &OnScreen) -> bool {
        on.text.iter().zip(&on.text_up).any(|(image, up)| up.region.is_some() && image.width == 0)
    }

    fn clear(&mut self) {
        self.put(&[], self.video_width, self.video_height);
    }
}

/// What woke a wait on the lane.
enum Woke {
    Packet(Packet, PacketMetadata),
    /// The demuxer's end marker.
    Eof,
    /// Anything else: the awaited time came, a seek, a retire, the player
    /// stopping, the clock starting or stopping. The caller looks again.
    Other,
}

/// The subtitle lane's consumer and what it works with.
pub(crate) struct SubtitlePipeline {
    pub(crate) decoder: Box<dyn Decoder>,
    /// A fresh decoder for the stream, when one cannot be reset after a seek.
    pub(crate) new_decoder: Box<dyn Fn() -> oxideav_core::Result<Box<dyn Decoder>> + Send>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) time_base: TimeBase,
    pub(crate) video_width: u32,
    pub(crate) video_height: u32,
    pub(crate) realtime: bool,
    pub(crate) lane: Arc<Lane>,
    pub(crate) demux_cv: Arc<Condvar>,
    /// The playback's seek generation; a change starts the pipeline over.
    pub(crate) seek_generation: Box<dyn Fn() -> u64 + Send>,
    /// Video or audio pipelines bound the demuxer's read-ahead (they drain
    /// their own lanes); otherwise only this lane does.
    pub(crate) paced: Box<dyn Fn() -> bool + Send>,
    /// The playback has video or audio pipelines, playing or played out:
    /// it ends with nothing up, even when they ended before this pipeline
    /// first ran or joined it after it started.
    pub(crate) beside_media: Box<dyn Fn() -> bool + Send>,
    pub(crate) stopped: Arc<AtomicBool>,
    pub(crate) retired: Arc<AtomicBool>,
    /// A WebVTT track's placement context: its cues are laid out per their
    /// settings and regions.
    pub(crate) webvtt: Option<WebVttTrack>,
    pub(crate) ass: Option<subs_render::Track>,
    pub(crate) fonts: subs_render::FontOptions,
    pub(crate) attachments: Vec<Arc<[u8]>>,
}

impl SubtitlePipeline {
    fn quit(&self) -> bool {
        self.stopped.load(Ordering::SeqCst) || self.retired.load(Ordering::SeqCst)
    }

    /// Waits on the lane until `at` on the clock (`None`: no timed change
    /// ahead), until it can hand out a packet or the end marker for seek
    /// generation `seen_seek` (when `take`), or until anything else wakes
    /// it. The clock is read with the lane locked: a clock that starts or
    /// stops after that wakes the lane (`wake_lanes`) once this waits.
    fn wait(&self, at: Option<Duration>, take: bool, seen_seek: u64) -> Woke {
        let mut q = self.lane.queue.lock();
        if self.quit() || (self.seek_generation)() != seen_seek {
            return Woke::Other;
        }
        if take && self.lane.seek_gen.load(Ordering::SeqCst) == seen_seek {
            match q.front() {
                Some(p) if p.packet.stream_index == u32::MAX => {
                    q.pop_front();
                    self.lane.ended_gen.store(seen_seek, Ordering::SeqCst);
                    return Woke::Eof;
                }
                Some(_) => {
                    let queued = q.pop_front().unwrap();
                    drop(q);
                    self.demux_cv.notify_one();
                    return Woke::Packet(queued.packet, queued.metadata);
                }
                None => {}
            }
        }
        let timeout = match at {
            None => MAX_WAIT,
            Some(at) => {
                if self.clock.now().is_some_and(|now| now >= at) {
                    return Woke::Other;
                }
                // While the clock stands still nothing is due: its start
                // wakes the lane.
                match self.clock.monotonic_ns_at(at) {
                    Some(ns) => {
                        let left = ns.saturating_sub(current_monotonic_ns()).max(1_000_000);
                        Duration::from_nanos(left as u64).min(MAX_WAIT)
                    }
                    None => MAX_WAIT,
                }
            }
        };
        if take {
            // The demuxer may be waiting for this lane to make room.
            self.demux_cv.notify_one();
        }
        self.lane.cv.wait_for(&mut q, timeout);
        Woke::Other
    }

    /// Decodes `packet` under `catch_unwind` (a panicking subtitle decoder
    /// drops the cue, never the playback) and queues its cues, each laid
    /// out per its WebVTT settings (from `metadata`, or the MP4 sample).
    fn decode(&mut self, packet: &Packet, metadata: &PacketMetadata, pending: &mut VecDeque<Cue>) {
        let decoder = &mut self.decoder;
        match std::panic::catch_unwind(AssertUnwindSafe(|| decoder.send_packet(packet))) {
            Ok(Ok(())) => {}
            _ => return,
        }
        let cues = self.webvtt.as_ref().map_or_else(Vec::new, |track| {
            std::panic::catch_unwind(AssertUnwindSafe(|| track.packet_cues(packet, metadata))).unwrap_or_default()
        });
        let (w, h) = (self.video_width.max(320), self.video_height.max(240));
        let mut index = 0;
        loop {
            let decoder = &mut self.decoder;
            let frame = match std::panic::catch_unwind(AssertUnwindSafe(|| decoder.receive_frame())) {
                // No cue or WebVTT metadata slot: text styles are on each cue,
                // bitmap geometry/palette on each frame; ASS uses its raw track.
                Ok(Ok(Frame::StreamParams(_))) => continue,
                Ok(Ok(frame)) => frame,
                _ => break,
            };
            // Keep the registered decoder lifecycle and its cue observers.
            // ASS drawing uses the raw event below, not this plain-text view.
            if self.ass.is_some() { continue; }
            let vtt = self.webvtt.as_ref().map(|track| (track, cues.get(index)));
            index += 1;
            let cue = std::panic::catch_unwind(AssertUnwindSafe(|| {
                decoded_cue(frame, packet, self.time_base, w, h, vtt)
            }));
            if let Ok(Some(cue)) = cue {
                // Cues come up by start time, as VLC picks subpictures by
                // date: one stamped out of order (a hostile stamp, a PTS
                // jump) neither holds back the cues after it nor comes up
                // early. Equal starts keep their decode order.
                let at = pending.partition_point(|queued| queued.start <= cue.start);
                pending.insert(at, cue);
            }
        }
        if let Some(track) = &mut self.ass {
            crate::ass::prepare_fonts();
            let start = self.time_base.rescale(packet.pts.unwrap_or(0), TimeBase::new(1, 1000));
            let duration = self.time_base.rescale(packet.duration.unwrap_or(0), TimeBase::new(1, 1000));
            track.prune_events(start);
            let first = track.events.len();
            let data = subs_text::text_common::decode_subtitle_text(&packet.data);
            track.process_chunk(data.as_bytes(), start, duration);
            for event in &track.events[first..] {
                let cue = Cue { start: Duration::from_millis(event.start.max(0) as u64),
                    end: Some(Duration::from_millis(event.start.saturating_add(event.duration).max(0) as u64)),
                    content: Content::Ass(event.clone()) };
                let at = pending.partition_point(|queued| queued.start <= cue.start);
                pending.insert(at, cue);
            }
        }
    }

    /// After a seek: the decoder starts over (`reset`, as FFmpeg flushes a
    /// subtitle decoder; a fresh one if that fails).
    fn restart_decoder(&mut self) -> bool {
        if let Some(track) = &mut self.ass { track.flush_events(); }
        let decoder = &mut self.decoder;
        if let Ok(Ok(())) = std::panic::catch_unwind(AssertUnwindSafe(|| decoder.reset())) {
            return true;
        }
        match std::panic::catch_unwind(AssertUnwindSafe(|| (self.new_decoder)())) {
            Ok(Ok(decoder)) => {
                self.decoder = decoder;
                true
            }
            _ => false,
        }
    }
}

/// The subtitle lane's consumer: pulls packets, decodes them and shows each
/// cue on the clock from its start until its end, or a bitmap state until
/// the next one replaces it. In `realtime == false` nothing waits on the
/// clock: every text cue is shown and cleared at once and every bitmap state
/// shown as it decodes (cleared first when the previous one ended before
/// it), so captures see the exact cue sequence. A seek clears the screen
/// and starts over from the demuxer's new position. Alone, it ends at the
/// lane's end once nothing more is due (a bitmap state without an end stays
/// up). Beside video or audio it drains its lane as packets come, and the
/// playback ends with the screen clear: in realtime it stays until they
/// have played, then clears (the engine also retires it then); otherwise
/// it clears at the lane's end. It also ends when the player stops or a
/// selection switch sets `retired`, clearing the screen.
pub(crate) fn run_subtitle_loop(mut pipe: SubtitlePipeline, sink: Box<dyn SubtitleSink>) {
    crate::ass::configure(&pipe.fonts, std::mem::take(&mut pipe.attachments));
    let (video_width, video_height) = text_space(pipe.video_width, pipe.video_height);
    let mut screen = Screen {
        sink,
        video_width,
        video_height,
        shown: false,
    };
    let canvas = (video_width, video_height);
    let regions = pipe.webvtt.as_ref().map_or_else(Vec::new, |track| track.region_rects(canvas));
    let mut on = OnScreen::new(canvas, regions);
    on.ass = pipe.ass.clone();
    let mut pending: VecDeque<Cue> = VecDeque::new();
    let mut seen_seek = (pipe.seek_generation)();
    let mut eof = false;

    while !pipe.quit() {
        let generation = (pipe.seek_generation)();
        if generation != seen_seek {
            seen_seek = generation;
            pending.clear();
            on.clear();
            screen.clear();
            eof = false;
            if !pipe.restart_decoder() {
                break;
            }
            continue;
        }

        let paced = (pipe.paced)();
        if !pipe.realtime {
            if eof {
                // The last state goes at its end; beside video or audio the
                // playback ends with nothing up, an open-ended state too.
                if on.next_end().is_some() || (pipe.beside_media)() {
                    screen.clear();
                }
                return;
            }
            match pipe.wait(None, true, seen_seek) {
                Woke::Packet(packet, metadata) => pipe.decode(&packet, &metadata, &mut pending),
                Woke::Eof => eof = true,
                Woke::Other => {}
            }
            while let Some(cue) = pending.pop_front() {
                if let Content::Ass(event) = cue.content {
                    let track = on.ass.get_or_insert_with(crate::ass::default_track);
                    track.flush_events();
                    // A representative frame inside the cue, not its fully
                    // transparent fade-in boundary. Realtime uses the clock.
                    let at = event.start.saturating_add(event.duration / 2);
                    track.events.push(event);
                    let image = crate::ass::image(crate::ass::render(track, at, canvas).image);
                    screen.put(std::slice::from_ref(&image), video_width, video_height);
                    screen.clear();
                    track.flush_events();
                    continue;
                }
                if let Content::Text(text) = &cue.content {
                    if let Some(image) = on.alone(text) {
                        screen.put(std::slice::from_ref(&image), screen.video_width, screen.video_height);
                        screen.clear();
                    }
                    continue;
                }
                if on.next_end().is_some_and(|end| end <= cue.start) {
                    on.clear();
                    screen.clear();
                }
                on.put(cue);
                screen.show(&on);
            }
            continue;
        }

        let now = pipe.clock.now();
        if let Some(now) = now {
            // A scroll under way moves on even when nothing comes or goes.
            let moved = on.animate(now);
            let due = on.ass_frame.is_some_and(|at| now >= at);
            if advance(&mut on, &mut pending, now) || moved || due {
                on.render_ass(now);
                screen.show(&on);
            }
        }
        let next = on.next_end().into_iter().chain(pending.front().map(|cue| cue.start)).chain(on.next_frame()).min();
        // Alone, this lane bounds the demuxer's read-ahead: it takes the
        // next packet only once every decoded cue is up. Behind video or
        // audio, which bound the read-ahead themselves, it drains whatever
        // its cues' starts: holding a packet back could stop the demuxer
        // short of the audio the clock needs to reach that cue. The decoded
        // cues wait in `pending`, bounded.
        let take = !eof && (paced || pending.is_empty());
        if !take && next.is_none() && !paced {
            // Nothing more is due, and no video or audio plays on. Alone, the
            // last state stays up as the playback ends; beside video or audio
            // it comes down with them, even when they ended before this
            // pipeline first ran (in realtime the engine also retires it
            // then).
            if (pipe.beside_media)() {
                on.clear();
                screen.clear();
            }
            return;
        }
        match pipe.wait(next, take, seen_seek) {
            Woke::Packet(packet, metadata) => {
                pipe.decode(&packet, &metadata, &mut pending);
                bound(&mut pending);
            }
            Woke::Eof => eof = true,
            Woke::Other => {}
        }
    }
    // Stopped or retired: take down what is up.
    screen.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{SubtitleCue, VideoPlane};
    use subs_text::webvtt_settings::CueSettings;

    fn bitmap(pts: i64, duration: Option<Duration>, visible: bool) -> VideoFrame {
        let mut frame = VideoFrame {
            pts: Some(pts),
            planes: vec![VideoPlane { stride: 4, data: vec![7, 11, 13, if visible { 255 } else { 0 }] }],
        };
        if let Some(duration) = duration {
            frame.set_display_duration(duration);
        }
        frame
    }

    fn cue(frame: VideoFrame) -> Cue {
        let packet = Packet {
            stream_index: 0,
            pts: Some(500),
            dts: None,
            duration: Some(90000),
            time_base: TimeBase::new(1, 1000),
            flags: Default::default(),
            data: Vec::new(),
        };
        decoded_cue(Frame::Video(frame), &packet, packet.time_base, 320, 240, None).unwrap()
    }

    #[test]
    fn bitmap_uses_frame_end_not_packet_duration_or_minimum_timeout() {
        let open = cue(bitmap(1000, None, true));
        assert_eq!(open.start, Duration::from_secs(1));
        assert_eq!(open.end, None);
        let short = cue(bitmap(1000, Some(Duration::from_millis(125)), true));
        assert_eq!(short.end, Some(Duration::from_millis(1125)));
        let zero = cue(bitmap(1000, Some(Duration::ZERO), true));
        assert_eq!(zero.end, Some(Duration::from_secs(1)));
    }

    #[test]
    fn replacement_cancels_previous_timeout_and_expires_at_its_own_end() {
        let mut on = OnScreen::default();
        let mut pending = VecDeque::from([
            cue(bitmap(1000, Some(Duration::from_secs(10)), true)),
            cue(bitmap(2000, Some(Duration::from_millis(125)), true)),
        ]);
        assert!(advance(&mut on, &mut pending, Duration::from_secs(1)));
        assert_eq!(on.next_end(), Some(Duration::from_secs(11)));
        assert!(advance(&mut on, &mut pending, Duration::from_secs(2)));
        assert_eq!(on.next_end(), Some(Duration::from_millis(2125)));
        assert!(!advance(&mut on, &mut pending, Duration::from_millis(2124)));
        assert!(on.bitmap.as_ref().unwrap().0.image.is_some());
        assert!(advance(&mut on, &mut pending, Duration::from_millis(2125)));
        assert!(on.bitmap.is_none());
        assert!(!advance(&mut on, &mut pending, Duration::from_secs(11)));
    }

    #[test]
    fn open_bitmap_stays_until_a_blank_frame() {
        let mut on = OnScreen::default();
        let mut pending = VecDeque::from([
            cue(bitmap(1000, None, true)),
            cue(bitmap(5000, None, false)),
        ]);
        assert!(advance(&mut on, &mut pending, Duration::from_secs(1)));
        assert!(!advance(&mut on, &mut pending, Duration::from_millis(4999)));
        assert!(on.bitmap.as_ref().unwrap().0.image.is_some());
        assert!(advance(&mut on, &mut pending, Duration::from_secs(5)));
        assert!(on.bitmap.as_ref().unwrap().0.image.is_none());
        assert!(on.next_end().is_none());
    }

    #[test]
    fn finite_blank_state_has_nothing_left_to_expire() {
        let mut on = OnScreen::default();
        on.put(cue(bitmap(1000, Some(Duration::from_secs(15)), true)));
        assert_eq!(on.next_end(), Some(Duration::from_secs(16)));
        on.put(cue(bitmap(2000, Some(Duration::from_secs(15)), false)));
        assert!(on.bitmap.as_ref().unwrap().0.image.is_none());
        assert_eq!(on.next_end(), None);
        assert!(!advance(&mut on, &mut VecDeque::new(), Duration::from_secs(17)));
    }

    #[test]
    fn bitmap_crop_preserves_plane_geometry_and_excludes_side_channels() {
        let mut pixels = vec![0; 4 * 3 * 4];
        pixels[(4 + 2) * 4..(4 + 3) * 4].copy_from_slice(&[20, 30, 40, 128]);
        let frame = VideoFrame {
            pts: None,
            planes: vec![VideoPlane { stride: 16, data: pixels }],
        }.with_display_duration(Duration::from_secs(2));
        let bitmap = extract_bitmap_cue(&frame).unwrap();
        assert_eq!((bitmap.canvas_width, bitmap.canvas_height), (4, 3));
        let image = bitmap.image.unwrap();
        assert_eq!((image.x, image.y, image.width, image.height), (2, 1, 1, 1));
        assert_eq!(image.rgba, [20, 30, 40, 128]);
    }

    /// Text renders in at most MAX_CANVAS_PIXELS, whatever the video's size
    /// or shape, and in the video's own size when that fits.
    #[test]
    fn text_space_stays_within_the_canvas_bound() {
        let max = u32::MAX;
        for (video, want) in [
            ((0, 0), Some((320, 240))),
            ((1920, 1080), Some((1920, 1080))),
            ((4096, 4096), Some((4096, 4096))),
            ((7680, 4320), Some((5461, 3072))),
            ((max, 240), None),
            ((320, max), None),
            ((max, max), None),
            ((max, 1), None),
            ((4097, 4096), None),
        ] {
            let (width, height) = text_space(video.0, video.1);
            assert!(width >= 1 && height >= 1, "{video:?}: {width}x{height}");
            assert!(u64::from(width) * u64::from(height) <= MAX_CANVAS_PIXELS as u64, "{video:?}: {width}x{height}");
            if let Some(want) = want {
                assert_eq!((width, height), want, "{video:?}");
            }
        }
    }

    /// WebVTT cues up together: snapped cues stack a line apart, and a
    /// region shows its newest lines, the older back when the newest goes.
    #[test]
    fn webvtt_cues_up_together_stack_and_regions_restack() {
        let header = b"WEBVTT\n\nREGION\nid:r width:50% lines:1 regionanchor:0%,100% viewportanchor:0%,50%\n";
        let track = WebVttTrack::new(header);
        let regions = subs_text::webvtt_settings::header_regions(header);
        let canvas = text_space(320, 240);
        let mut on = OnScreen::new(canvas, track.region_rects(canvas));
        let packet = Packet::new(0, TimeBase::new(1, 1000), Vec::new());
        let cue = |text: &str, end_s: u64, settings: &[u8]| {
            let cue = SubtitleCue { start_us: 0, end_us: end_s as i64 * 1_000_000, style_ref: None, positioning: None, segments: Vec::new() };
            let info = CueInfo { settings: CueSettings::parse(settings, &regions), id: String::new(), nodes: subs_text::webvtt_cue::parse(text) };
            decoded_cue(Frame::Subtitle(cue), &packet, packet.time_base, 320, 240, Some((&track, Some(&info)))).unwrap()
        };
        on.put(cue("first", 9, b""));
        on.put(cue("second", 9, b""));
        assert_eq!(on.text[1].y + on.text[1].height as i32, on.text[0].y);

        on.put(cue("older", 3, b"region:r align:left"));
        on.put(cue("newer", 1, b"region:r align:left"));
        // One line: the newer shows, the older is pushed out.
        assert_eq!(on.text[2].width, 0);
        assert!(on.text[3].width > 0);
        let newer = (on.text[3].y, on.text[3].height);
        on.expire(Duration::from_secs(1));
        assert_eq!(on.text.len(), 3);
        // Back on the region's line, a full-width line box like the newer.
        assert_eq!((on.text[2].y, on.text[2].height), newer);
    }

    /// A scrolling region moves its lines up over 0.433 s with CSS's
    /// `ease` as a cue joins (§7.1); its first cue comes up in place.
    #[test]
    fn a_scrolling_region_moves_its_lines_up() {
        let header = b"WEBVTT\n\nREGION\nid:s width:50% lines:2 regionanchor:0%,100% viewportanchor:0%,50% scroll:up\n";
        let track = WebVttTrack::new(header);
        let regions = subs_text::webvtt_settings::header_regions(header);
        let canvas = text_space(320, 240);
        let mut on = OnScreen::new(canvas, track.region_rects(canvas));
        let packet = Packet::new(0, TimeBase::new(1, 1000), Vec::new());
        let cue = |text: &str, start_ms: u64| {
            let cue = SubtitleCue { start_us: start_ms as i64 * 1000, end_us: 9_000_000, style_ref: None, positioning: None, segments: Vec::new() };
            let info = CueInfo { settings: CueSettings::parse(b"region:s", &regions), id: String::new(), nodes: subs_text::webvtt_cue::parse(text) };
            decoded_cue(Frame::Subtitle(cue), &packet, packet.time_base, 320, 240, Some((&track, Some(&info)))).unwrap()
        };
        // The first cue rests at the bottom of the region without a slide.
        on.put(cue("one", 1000));
        let (bottom, step) = (120, on.text[0].height as i32);
        assert_eq!((on.text[0].y, on.slides.len()), (bottom - step, 0));
        assert_eq!(on.next_frame(), None);
        on.put(cue("two", 2000));
        // At the start the old line has not moved and the new one is
        // below the box (clipped to nothing).
        assert_eq!((on.text[0].y, on.text[1].width), (bottom - step, 0));
        assert_eq!(on.next_frame(), Some(Duration::from_millis(2033)));
        // Half way, `ease` has done about 80% of the move.
        on.animate(Duration::from_millis(2000 + 433 / 2));
        assert!(on.text[0].y > bottom - 2 * step && on.text[0].y < bottom - step);
        assert!(on.text[1].y > bottom - step && on.text[1].y < bottom);
        // At the end the stack is clipped to the region; font metrics may
        // make two line boxes taller than its two 6vh region lines.
        on.animate(Duration::from_millis(2433));
        assert_eq!(on.text[0].y, (bottom - 2 * step).max(on.regions[0].y as i32));
        assert_eq!((on.text[1].y, on.text[1].height), (bottom - step, step as u32));
        assert!(on.slides.is_empty() && on.next_frame().is_none());
    }
}
