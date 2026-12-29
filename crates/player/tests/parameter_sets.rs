//! What the engine gives a platform decoder when the header of a film has no parameter sets.
//!
//! The clips are made here. Only their first keyframe has the sets, so a decoder that starts later has none
//! unless the engine gives them.
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use oxideav_core::{Demuxer, Packet, VideoFrame};
use parking_lot::Mutex;
use player::backend::{
    AudioSink, Backend, Clock, PictureReady, ProducerId, SinkError, SubtitleSink, VideoError, VideoMode, VideoOutput,
    VideoRequest, VideoSink, VideoTarget,
};
use player::{Headless, Player, PlayerOptions, State};

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    Hevc,
    H264,
}

impl Codec {
    fn kind(self, first: u8) -> u8 {
        if self == Self::Hevc { (first >> 1) & 0x3F } else { first & 0x1F }
    }

    fn set_kinds(self) -> &'static [u8] {
        if self == Self::Hevc { &[32, 33, 34] } else { &[7, 8] }
    }

    /// The parameter sets in an hvcC or avcC record.
    fn record_sets(self, record: &[u8]) -> Vec<Vec<u8>> {
        fn unit(record: &[u8], at: &mut usize) -> Vec<u8> {
            let start = *at + 2;
            *at = start + usize::from(u16::from_be_bytes([record[*at], record[*at + 1]]));
            record[start..*at].to_vec()
        }
        let mut sets = Vec::new();
        if self == Self::Hevc {
            let mut at = 23;
            for _ in 0..record[22] {
                let count = u16::from_be_bytes([record[at + 1], record[at + 2]]);
                at += 3;
                sets.extend((0..count).map(|_| unit(record, &mut at)));
            }
        } else {
            let mut at = 5;
            for mask in [0x1F, 0xFF] {
                let count = record[at] & mask;
                at += 1;
                sets.extend((0..count).map(|_| unit(record, &mut at)));
            }
        }
        sets.retain(|set| self.set_kinds().contains(&self.kind(set[0])));
        sets
    }
}

fn find(data: &[u8], what: &[u8]) -> Vec<usize> {
    data.windows(what.len()).enumerate().filter(|(_, w)| *w == what).map(|(at, _)| at).collect()
}

/// 20 seconds with a keyframe every 2 seconds. The header gets no sets, and every keyframe but the first gets
/// filler data in place of its sets. Returns the sets too.
fn clip(codec: Codec, name: &str) -> (PathBuf, Vec<Vec<u8>>) {
    let path = std::env::temp_dir().join(format!("parameter_sets_{}_{name}.mkv", std::process::id()));
    let (encoder, option) = if codec == Codec::Hevc { ("libx265", "-x265-params") } else { ("libx264", "-x264-params") };
    let status = Command::new(refcheck::system_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=20",
            "-pix_fmt", "yuv420p", "-c:v", encoder, "-preset", "ultrafast",
            option, "keyint=50:min-keyint=50:scenecut=0:open-gop=0:repeat-headers=1"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());

    let ctx = codecs::context();
    let demuxer: Box<dyn Demuxer> =
        ctx.containers.open_demuxer("matroska", Box::new(std::fs::File::open(&path).unwrap()), &ctx.codecs).unwrap();
    let record = demuxer.streams()[0].params.extradata.clone();
    let sets = codec.record_sets(&record);
    assert_eq!(sets.len(), codec.set_kinds().len());

    let mut data = std::fs::read(&path).unwrap();
    let header = find(&data, &record);
    assert_eq!(header.len(), 1);
    if codec == Codec::Hevc {
        data[header[0] + 22] = 0;
    } else {
        // No SPS. The next byte, a zero of the SPS length, now says no PPS.
        data[header[0] + 5] = 0xE0;
        assert_eq!(data[header[0] + 6], 0);
    }
    for set in &sets {
        let mut unit = u32::try_from(set.len()).unwrap().to_be_bytes().to_vec();
        unit.extend(set);
        let at = find(&data, &unit);
        assert_eq!(at.len(), 10, "one set for each keyframe");
        for at in &at[1..] {
            data[at + 4] = if codec == Codec::Hevc { 38 << 1 } else { 12 };
        }
    }
    std::fs::write(&path, data).unwrap();
    (path, sets)
}

/// One start of a decoder: a new one, or the same one after a flush. The engine asks for both with a new producer.
struct Start {
    revision: u64,
    /// Parameter sets in the header that the decoder is opened with.
    header_sets: Vec<Vec<u8>>,
    /// Time, random access, and the parameter sets of each packet.
    packets: Vec<(Duration, bool, Vec<Vec<u8>>)>,
}

impl Start {
    /// The parameter sets the decoder has when its first keyframe arrives, that keyframe included.
    fn sets(&self) -> Vec<Vec<u8>> {
        let mut sets = self.header_sets.clone();
        for (_, key, own) in &self.packets {
            sets.extend_from_slice(own);
            if *key {
                break;
            }
        }
        sets
    }
}

struct Phone {
    codec: Codec,
    audio: Arc<Headless>,
    available: AtomicBool,
    revision: AtomicU64,
    starts: Mutex<Vec<Start>>,
}

struct Host(Arc<Phone>);

impl Backend for Host {
    fn audio(&self) -> Box<dyn AudioSink> { self.0.audio.audio() }
    fn subtitles(&self) -> Box<dyn SubtitleSink> { self.0.audio.subtitles() }
    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        Box::new(Sink { phone: self.0.clone(), clock, producer: None, ready: None, from: Duration::ZERO })
    }
}

struct Sink {
    phone: Arc<Phone>,
    clock: Arc<dyn Clock>,
    producer: Option<ProducerId>,
    ready: Option<PictureReady>,
    from: Duration,
}

fn packet_sets(codec: Codec, mut data: &[u8]) -> Vec<Vec<u8>> {
    let mut sets = Vec::new();
    while data.len() > 4 {
        let len = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
        if codec.set_kinds().contains(&codec.kind(data[4])) {
            sets.push(data[4..4 + len].to_vec());
        }
        data = &data[4 + len..];
    }
    sets
}

impl VideoSink for Sink {
    fn output(&self) -> VideoOutput {
        VideoOutput { available: self.phone.available.load(SeqCst), revision: self.phone.revision.load(SeqCst) }
    }

    fn poll_transition(&mut self, request: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
        match &request.target {
            VideoTarget::Compressed { params, ready, present_from } => {
                if self.producer != Some(request.producer) {
                    self.producer = Some(request.producer);
                    self.ready = Some(ready.clone());
                    self.from = *present_from;
                    self.phone.starts.lock().push(Start {
                        revision: request.output_revision,
                        header_sets: self.phone.codec.record_sets(&params.extradata),
                        packets: Vec::new(),
                    });
                }
                Poll::Ready(Ok(VideoMode::Compressed))
            }
            VideoTarget::Frames { .. } => Poll::Ready(Err(VideoError::Unsupported)),
            VideoTarget::Retired => {
                self.producer = None;
                Poll::Ready(Ok(VideoMode::Retired))
            }
        }
    }

    fn push_packet(&mut self, producer: ProducerId, packet: &mut Option<Packet>, pts: Duration, random_access: bool) -> Result<(), VideoError> {
        if self.producer != Some(producer) {
            return Err(VideoError::Superseded);
        }
        if pts > self.clock.now().unwrap_or(self.from) + Duration::from_millis(400) {
            return Err(VideoError::Sink(SinkError::WouldBlock));
        }
        let data = packet.take().unwrap().data;
        let sets = packet_sets(self.phone.codec, &data);
        self.phone.starts.lock().last_mut().unwrap().packets.push((pts, random_access, sets));
        if pts >= self.from {
            self.ready.as_ref().unwrap().ready(pts);
        }
        Ok(())
    }

    fn push_frame(&mut self, _: ProducerId, _: &mut Option<VideoFrame>, _: Duration) -> Result<(), VideoError> {
        panic!("a decoded frame")
    }
    fn present_from(&mut self, _: ProducerId, start: Duration) -> Result<(), VideoError> {
        self.from = start;
        Ok(())
    }
    fn set_playing(&mut self, _: ProducerId, _: bool) -> Result<(), VideoError> { Ok(()) }
    fn frame_lead(&self) -> Duration { Duration::from_millis(16) }
    fn poll_finish(&mut self, _: ProducerId) -> Poll<Result<(), VideoError>> { Poll::Ready(Ok(())) }
}

struct Run {
    player: Player,
    phone: Arc<Phone>,
    path: PathBuf,
    /// The sets of the film.
    sets: Vec<Vec<u8>>,
}

impl Drop for Run {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("could not remove {}: {error}", self.path.display());
        }
    }
}

impl Run {
    fn open(codec: Codec, name: &str) -> Self {
        let (path, sets) = clip(codec, name);
        let phone = Arc::new(Phone {
            codec,
            audio: Headless::new(),
            available: AtomicBool::new(true),
            revision: AtomicU64::new(1),
            starts: Mutex::default(),
        });
        let player = Player::open(
            path.to_str().unwrap(),
            Arc::new(Host(phone.clone())),
            Arc::new(codecs::context()),
            PlayerOptions::default(),
            |_| {},
        );
        Self { player, phone, path, sets }
    }

    fn until(&self, what: &str, done: impl Fn(&[Start], &State) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let state = self.player.state();
            assert!(state.error.is_none(), "{what}: {:?}", state.error);
            if done(&self.phone.starts.lock(), &state) {
                return;
            }
            assert!(Instant::now() < end, "timed out: {what}, at {:?}", state.position);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The last start has every set, and only once, by its first keyframe.
    fn last_start_has_sets(&self, name: &str) {
        let starts = self.phone.starts.lock();
        let last = starts.last().unwrap();
        assert!(last.packets[0].1, "{name}: the first packet is not a keyframe");
        assert_eq!(last.sets(), self.sets, "{name}: the sets that the decoder starts with");
    }
}

const SOME: usize = 3;

/// The control: the first keyframe of the film has the sets.
fn from_the_beginning(codec: Codec, name: &str) {
    let run = Run::open(codec, name);
    run.until("play", |s, _| s.last().is_some_and(|s| s.packets.len() >= SOME));
    run.last_start_has_sets(name);
}

fn after_a_seek(codec: Codec, name: &str) {
    let run = Run::open(codec, name);
    run.until("play", |s, now| !s.is_empty() && now.position > Duration::from_millis(500));
    run.player.seek(Duration::from_millis(12_100));
    run.until("seek", |s, _| s.last().is_some_and(|s| s.packets.len() >= SOME && s.packets[0].0 > Duration::from_secs(11)));
    run.last_start_has_sets(name);
}

/// Home and return: the surface goes, playback goes on, a new surface comes.
fn on_a_new_surface(codec: Codec, name: &str) {
    let run = Run::open(codec, name);
    // Past the second keyframe, which is at 2 s.
    run.until("play", |_, now| now.position > Duration::from_millis(2_600));
    run.player.set_background_audio(true);
    run.phone.available.store(false, SeqCst);
    run.phone.revision.fetch_add(1, SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    let new = run.phone.revision.fetch_add(1, SeqCst) + 1;
    run.phone.available.store(true, SeqCst);
    run.player.set_background_audio(false);
    run.until("new surface", |s, _| s.last().is_some_and(|s| s.revision == new && s.packets.len() >= SOME));
    run.last_start_has_sets(name);
}

/// The app opens the film and seeks to the saved position as soon as the duration is known.
fn at_a_resume_position(codec: Codec, name: &str) {
    let run = Run::open(codec, name);
    run.until("duration", |_, now| now.duration.is_some());
    run.player.seek(Duration::from_millis(8_100));
    run.until("resume", |s, _| s.last().is_some_and(|s| s.packets.len() >= SOME && s.packets[0].0 > Duration::from_secs(7)));
    run.last_start_has_sets(name);
}

macro_rules! starts {
    ($($test:ident: $start:ident($codec:ident);)*) => {
        $(#[test]
        fn $test() {
            $start(Codec::$codec, stringify!($test));
        })*
    };
}

starts! {
    hevc_from_the_beginning: from_the_beginning(Hevc);
    hevc_after_a_seek: after_a_seek(Hevc);
    hevc_on_a_new_surface: on_a_new_surface(Hevc);
    hevc_at_a_resume_position: at_a_resume_position(Hevc);
    h264_from_the_beginning: from_the_beginning(H264);
    h264_after_a_seek: after_a_seek(H264);
    h264_on_a_new_surface: on_a_new_surface(H264);
    h264_at_a_resume_position: at_a_resume_position(H264);
}
