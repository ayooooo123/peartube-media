//! A synthetic Dolby Vision film with a muxer fault seen in real files, played
//! into a sink that takes compressed pictures.
//!
//! The last picture of each group has no Dolby Vision metadata (RPU). A block
//! without a picture follows, with the time of the next keyframe: the parameter
//! sets of that keyframe, and the missing RPU. The film has no real video: each
//! slice, enhancement layer and RPU carries only the number of its picture.

use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use oxideav_core::{Packet, VideoFrame};
use parking_lot::Mutex;
use player::backend::{
    AudioSink, Backend, Clock, PictureReady, ProducerId, SubtitleSink, VideoError, VideoMode, VideoOutput,
    VideoRequest, VideoSink, VideoTarget,
};
use player::{Event, Headless, Player, PlayerOptions};

pub const SLICE: u8 = 1;
pub const KEYFRAME: u8 = 21;
pub const ENHANCEMENT_LAYER: u8 = 63;
pub const RPU: u8 = 62;
const PARAMETER_SETS: [u8; 3] = [32, 33, 34];

/// One NAL unit: its type and the number of its picture.
pub type Nal = (u8, u8);

/// What the sink got: media time in milliseconds, keyframe mark, NAL units.
pub type Picture = (u64, bool, Vec<Nal>);

fn elem(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&(0x0100_0000_0000_0000 | body.len() as u64).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// The blocks of three groups with three pictures each: time, keyframe, NAL units.
fn blocks(profile: u8) -> Vec<Picture> {
    let time = |n: u8| (u64::from(n) * 1001 + 12) / 24;
    // Profile 5 films often keep the parameter sets out of the stream.
    let sets = |n: u8| PARAMETER_SETS.iter().filter(|_| profile != 5).map(move |&kind| (kind, n));
    let metadata = |n: u8| (profile == 7).then_some((ENHANCEMENT_LAYER, n)).into_iter().chain([(RPU, n)]);
    let mut blocks = Vec::new();
    for group in 0..3 {
        let first = group * 3;
        blocks.push((time(first), true, sets(first).chain([(KEYFRAME, first)]).chain(metadata(first)).collect()));
        blocks.push((time(first + 1), false, [(SLICE, first + 1)].into_iter().chain(metadata(first + 1)).collect()));
        blocks.push((time(first + 2), false, vec![(SLICE, first + 2)]));
        blocks.push((time(first + 3), false, sets(first + 3).chain(metadata(first + 2)).collect()));
    }
    blocks
}

fn matroska(profile: u8, hvcc: &[u8]) -> Vec<u8> {
    let mut record = [0u8; 24];
    record[0] = 1;
    // Level 6, RPU and base layer present, an enhancement layer for profile 7.
    record[2] = profile << 1;
    record[3] = 6 << 3 | 0b101 | u8::from(profile == 7) << 1;
    record[4] = if profile == 5 { 0 } else { 1 << 4 };
    let mapping = [
        elem(&[0x41, 0xF0], &[2]),
        elem(&[0x41, 0xE7], if profile > 7 { b"dvvC" } else { b"dvcC" }),
        elem(&[0x41, 0xED], &record),
    ];
    let video = [elem(&[0xB0], &3840u16.to_be_bytes()), elem(&[0xBA], &1600u16.to_be_bytes())];
    let track = [
        elem(&[0xD7], &[1]),
        elem(&[0x73, 0xC5], &[1]),
        elem(&[0x83], &[1]),
        elem(&[0x86], b"V_MPEGH/ISO/HEVC"),
        elem(&[0x63, 0xA2], hvcc),
        elem(&[0xE0], &video.concat()),
        elem(&[0x41, 0xE4], &mapping.concat()),
    ];
    let mut cluster = elem(&[0xE7], &[0]);
    for (time, keyframe, nals) in blocks(profile) {
        let mut block = vec![0x81];
        block.extend_from_slice(&(time as i16).to_be_bytes());
        block.push(if keyframe { 0x80 } else { 0 });
        for (kind, picture) in nals {
            // The slice bytes name a picture parameter set that does not exist, so
            // no parser reads a picture order from them.
            block.extend_from_slice(&[0, 0, 0, 6, kind << 1, 1, 0x80, 0x01, picture + 1, 0x80]);
        }
        cluster.extend(elem(&[0xA3], &block));
    }
    let header = [elem(&[0x42, 0x82], b"matroska"), elem(&[0x42, 0x87], &[4]), elem(&[0x42, 0x85], &[2])];
    let segment = [
        elem(&[0x15, 0x49, 0xA9, 0x66], &elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes())),
        elem(&[0x16, 0x54, 0xAE, 0x6B], &elem(&[0xAE], &track.concat())),
        elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster),
    ];
    [elem(&[0x1A, 0x45, 0xDF, 0xA3], &header.concat()), elem(&[0x18, 0x53, 0x80, 0x67], &segment.concat())].concat()
}

struct Platform {
    headless: Arc<Headless>,
    pictures: Arc<Mutex<Vec<Picture>>>,
}

impl Backend for Platform {
    fn audio(&self) -> Box<dyn AudioSink> {
        self.headless.audio()
    }
    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        self.headless.subtitles()
    }
    fn video(&self, _: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        Box::new(Recorder { pictures: Arc::clone(&self.pictures), ready: None })
    }
}

/// A platform decoder that shows every picture at once.
struct Recorder {
    pictures: Arc<Mutex<Vec<Picture>>>,
    ready: Option<PictureReady>,
}

impl VideoSink for Recorder {
    fn output(&self) -> VideoOutput {
        VideoOutput { revision: 1, available: true }
    }

    fn poll_transition(&mut self, request: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
        Poll::Ready(match &request.target {
            VideoTarget::Compressed { ready, .. } => {
                self.ready = Some(ready.clone());
                Ok(VideoMode::Compressed)
            }
            VideoTarget::Frames { .. } => Err(VideoError::Unsupported),
            VideoTarget::Retired => Ok(VideoMode::Retired),
        })
    }

    fn push_packet(
        &mut self,
        _: ProducerId,
        packet: &mut Option<Packet>,
        pts: Duration,
        random_access: bool,
    ) -> Result<(), VideoError> {
        let data = packet.take().unwrap().data;
        let mut nals = Vec::new();
        let mut rest = &data[..];
        while let Some((len, body)) = rest.split_first_chunk::<4>() {
            let (nal, next) = body.split_at(u32::from_be_bytes(*len) as usize);
            nals.push((nal[0] >> 1, nal[4] - 1));
            rest = next;
        }
        self.pictures.lock().push((pts.as_millis() as u64, random_access, nals));
        self.ready.as_ref().unwrap().ready(pts);
        Ok(())
    }

    fn push_frame(&mut self, _: ProducerId, _: &mut Option<VideoFrame>, _: Duration) -> Result<(), VideoError> {
        panic!("a software frame")
    }

    fn present_from(&mut self, _: ProducerId, _: Duration) -> Result<(), VideoError> {
        Ok(())
    }

    fn set_playing(&mut self, _: ProducerId, _: bool) -> Result<(), VideoError> {
        Ok(())
    }

    fn frame_lead(&self) -> Duration {
        Duration::ZERO
    }

    fn poll_finish(&mut self, _: ProducerId) -> Poll<Result<(), VideoError>> {
        Poll::Ready(Ok(()))
    }
}

/// Plays the film to its end and returns what the platform decoder got.
pub fn play(profile: u8, hvcc: &[u8]) -> Vec<Picture> {
    let path = std::env::temp_dir().join(format!("split-rpu-{}-{profile}.mkv", std::process::id()));
    std::fs::write(&path, matroska(profile, hvcc)).unwrap();
    let pictures = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(Platform { headless: Headless::new(), pictures: Arc::clone(&pictures) });
    let (events, ended) = std::sync::mpsc::channel();
    let options = PlayerOptions { realtime: false, ..PlayerOptions::default() };
    let player = Player::open(path.to_str().unwrap(), backend, Arc::new(codecs::context()), options, move |event| {
        // The receiver is gone once the film has ended.
        drop(events.send(event));
    });
    loop {
        match ended.recv_timeout(Duration::from_secs(20)).expect("the film ends") {
            Event::Ended => break,
            Event::Error(error) => panic!("profile {profile}: {error}"),
            Event::Changed => {}
        }
    }
    drop(player);
    std::fs::remove_file(&path).unwrap();
    let pictures = std::mem::take(&mut *pictures.lock());
    pictures
}
