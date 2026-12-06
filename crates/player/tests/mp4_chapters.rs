//! End-to-end MP4 chapter extraction tests (`Player::open_source` + `Headless`).
//!
//! Builds minimal ISO-BMFF (`ftyp isom`) files in memory with a QuickTime
//! `tref/chap` text chapter track and verifies that `State.chapters` receives
//! the expected timestamps, end times, and titles — and stays empty when no
//! chapter track is present.

use std::sync::Arc;
use std::time::Duration;

use player::{ByteSource, Chapter, Headless, Player, PlayerOptions};

struct VecByteSource {
    bytes: Vec<u8>,
    ext: Option<String>,
}

impl ByteSource for VecByteSource {
    fn size(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = usize::try_from(offset).unwrap_or(self.bytes.len());
        if start >= self.bytes.len() {
            return Ok(0);
        }
        let take = buf.len().min(self.bytes.len() - start);
        buf[..take].copy_from_slice(&self.bytes[start..start + take]);
        Ok(take)
    }

    fn extension_hint(&self) -> Option<&str> {
        self.ext.as_deref()
    }
}

fn mp4_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = (8 + body.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(body);
    out
}

fn mp4_full_box(fourcc: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut full = Vec::with_capacity(4 + body.len());
    full.push(version);
    full.extend_from_slice(&flags.to_be_bytes()[1..4]);
    full.extend_from_slice(body);
    mp4_box(fourcc, &full)
}

fn build_mvhd(timescale: u32, duration: u32, next_track_id: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(96);
    b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    b.extend_from_slice(&[0u8; 10]); // reserved
    for &word in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.extend_from_slice(&word.to_be_bytes());
    }
    b.extend_from_slice(&[0u8; 24]); // pre_defined
    b.extend_from_slice(&next_track_id.to_be_bytes());
    mp4_full_box(b"mvhd", 0, 0, &b)
}

fn build_tkhd(track_id: u32, duration: u32, is_audio: bool) -> Vec<u8> {
    let mut b = Vec::with_capacity(80);
    b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    b.extend_from_slice(&track_id.to_be_bytes());
    b.extend_from_slice(&0u32.to_be_bytes()); // reserved
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&[0u8; 8]); // reserved
    b.extend_from_slice(&0u16.to_be_bytes()); // layer
    b.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    b.extend_from_slice(&(if is_audio { 0x0100u16 } else { 0u16 }).to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for &word in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.extend_from_slice(&word.to_be_bytes());
    }
    b.extend_from_slice(&0u32.to_be_bytes()); // width
    b.extend_from_slice(&0u32.to_be_bytes()); // height
    // flags: track_enabled | track_in_movie
    mp4_full_box(b"tkhd", 0, 3, &b)
}

fn build_mdhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(20);
    b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&0x55C4u16.to_be_bytes()); // language "und"
    b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    mp4_full_box(b"mdhd", 0, 0, &b)
}

fn build_hdlr(handler_type: &[u8; 4], name: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(20 + name.len() + 1);
    b.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    b.extend_from_slice(handler_type);
    b.extend_from_slice(&[0u8; 12]); // reserved
    b.extend_from_slice(name);
    b.push(0);
    mp4_full_box(b"hdlr", 0, 0, &b)
}

fn build_stsd_single(sample_entry: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + sample_entry.len());
    b.extend_from_slice(&1u32.to_be_bytes());
    b.extend_from_slice(sample_entry);
    mp4_full_box(b"stsd", 0, 0, &b)
}

fn build_sowt_entry(sample_rate: u32, channels: u16) -> Vec<u8> {
    // ISO/QT AudioSampleEntry v0 (28-byte body)
    let mut b = Vec::with_capacity(28);
    b.extend_from_slice(&[0u8; 6]); // reserved
    b.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    b.extend_from_slice(&[0u8; 8]); // version(2)+revision(2)+vendor(4)
    b.extend_from_slice(&channels.to_be_bytes());
    b.extend_from_slice(&16u16.to_be_bytes()); // sample_size (bits)
    b.extend_from_slice(&0u16.to_be_bytes()); // compression_id
    b.extend_from_slice(&0u16.to_be_bytes()); // packet_size
    b.extend_from_slice(&(sample_rate << 16).to_be_bytes()); // 16.16 fixed-point rate
    mp4_box(b"sowt", &b)
}

fn build_text_entry() -> Vec<u8> {
    // QuickTime `text` sample entry: 8-byte SampleEntry header + 36-byte text header
    let mut b = vec![0u8; 8 + 36];
    b[6..8].copy_from_slice(&1u16.to_be_bytes()); // data_reference_index
    mp4_box(b"text", &b)
}

fn build_stts(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + entries.len() * 8);
    b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(count, delta) in entries {
        b.extend_from_slice(&count.to_be_bytes());
        b.extend_from_slice(&delta.to_be_bytes());
    }
    mp4_full_box(b"stts", 0, 0, &b)
}

fn build_stsc_single_chunk(samples_per_chunk: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(16);
    b.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    b.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
    b.extend_from_slice(&samples_per_chunk.to_be_bytes());
    b.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    mp4_full_box(b"stsc", 0, 0, &b)
}

fn build_stsz(sizes: &[u32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + sizes.len() * 4);
    b.extend_from_slice(&0u32.to_be_bytes()); // variable sample_size
    b.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for &sz in sizes {
        b.extend_from_slice(&sz.to_be_bytes());
    }
    mp4_full_box(b"stsz", 0, 0, &b)
}

fn build_stco(offsets: &[u32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + offsets.len() * 4);
    b.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
    for &off in offsets {
        b.extend_from_slice(&off.to_be_bytes());
    }
    mp4_full_box(b"stco", 0, 0, &b)
}

fn encode_qt_text_sample(title: &str) -> Vec<u8> {
    let bytes = title.as_bytes();
    let mut out = Vec::with_capacity(2 + bytes.len());
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

/// Builds a minimal valid MP4 (`ftyp isom` + `moov` + `mdat`) with 500 ms of
/// 8 kHz mono `sowt` PCM audio and optional QuickTime `tref/chap` chapters.
/// Each entry in `chapters` is `(duration_ms, Some(title))` for a chapter
/// sample or `(duration_ms, None)` for a 0-byte spacer sample (which creates
/// a gap between adjacent chapters).
fn build_test_mp4(chapters: &[(u32, Option<&str>)], min_movie_duration_ms: u32) -> Vec<u8> {
    let sample_rate = 8_000u32;
    let audio_frames = 4_000u32; // 500 ms at 8 kHz
    let audio_bytes = vec![0u8; (audio_frames as usize) * 2];
    let chap_total_ms: u32 = chapters.iter().map(|&(d, _)| d).sum();
    let movie_duration_ms = chap_total_ms.max(min_movie_duration_ms).max(500);

    let chap_samples: Vec<Vec<u8>> = chapters
        .iter()
        .map(|&(_, title)| match title {
            Some(t) => encode_qt_text_sample(t),
            None => Vec::new(),
        })
        .collect();
    let chap_sizes: Vec<u32> = chap_samples.iter().map(|s| s.len() as u32).collect();
    let chap_blob: Vec<u8> = chap_samples.iter().flatten().copied().collect();

    let mut ftyp_body = Vec::new();
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&0u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(b"mp42");
    let ftyp = mp4_box(b"ftyp", &ftyp_body);

    let make_moov = |audio_offset: u32, chap_offset: u32| -> Vec<u8> {
        let mut moov_body = Vec::new();
        let next_tid = if chapters.is_empty() { 2 } else { 3 };
        moov_body.extend_from_slice(&build_mvhd(1_000, movie_duration_ms, next_tid));

        // Track 1: audio (`sowt` PCM), referencing Track 2 via `tref/chap` when chapters exist.
        let mut audio_trak_body = Vec::new();
        audio_trak_body.extend_from_slice(&build_tkhd(1, movie_duration_ms, true));
        if !chapters.is_empty() {
            let chap_ref = mp4_box(b"chap", &2u32.to_be_bytes());
            audio_trak_body.extend_from_slice(&mp4_box(b"tref", &chap_ref));
        }
        let audio_stbl = mp4_box(
            b"stbl",
            &[
                build_stsd_single(&build_sowt_entry(sample_rate, 1)),
                build_stts(&[(1, audio_frames)]),
                build_stsc_single_chunk(1),
                build_stsz(&[audio_bytes.len() as u32]),
                build_stco(&[audio_offset]),
            ]
            .concat(),
        );
        let audio_minf = mp4_box(b"minf", &audio_stbl);
        let audio_mdia = mp4_box(
            b"mdia",
            &[
                build_mdhd(sample_rate, audio_frames),
                build_hdlr(b"soun", b"SoundHandler"),
                audio_minf,
            ]
            .concat(),
        );
        audio_trak_body.extend_from_slice(&audio_mdia);
        moov_body.extend_from_slice(&mp4_box(b"trak", &audio_trak_body));

        // Track 2: QuickTime chapter text track (`hdlr` = `text`, `stsd` = `text`).
        if !chapters.is_empty() {
            let stts_entries: Vec<(u32, u32)> = chapters.iter().map(|&(d, _)| (1, d)).collect();
            let chap_dur: u32 = chapters.iter().map(|&(d, _)| d).sum();
            let chap_stbl = mp4_box(
                b"stbl",
                &[
                    build_stsd_single(&build_text_entry()),
                    build_stts(&stts_entries),
                    build_stsc_single_chunk(chapters.len() as u32),
                    build_stsz(&chap_sizes),
                    build_stco(&[chap_offset]),
                ]
                .concat(),
            );
            let chap_minf = mp4_box(b"minf", &chap_stbl);
            let chap_mdia = mp4_box(
                b"mdia",
                &[
                    build_mdhd(1_000, chap_dur),
                    build_hdlr(b"text", b"ChapterHandler"),
                    chap_minf,
                ]
                .concat(),
            );
            let chap_trak = mp4_box(
                b"trak",
                &[build_tkhd(2, chap_dur, false), chap_mdia].concat(),
            );
            moov_body.extend_from_slice(&chap_trak);
        }

        mp4_box(b"moov", &moov_body)
    };

    // Two-pass layout so `stco` offsets land exactly on `mdat` payloads.
    let placeholder_moov = make_moov(0, 0);
    let mdat_payload_start = (ftyp.len() + placeholder_moov.len() + 8) as u32;
    let audio_offset = mdat_payload_start;
    let chap_offset = audio_offset + audio_bytes.len() as u32;
    let moov = make_moov(audio_offset, chap_offset);
    assert_eq!(moov.len(), placeholder_moov.len());

    let mut mdat_body = Vec::with_capacity(audio_bytes.len() + chap_blob.len());
    mdat_body.extend_from_slice(&audio_bytes);
    mdat_body.extend_from_slice(&chap_blob);
    let mdat = mp4_box(b"mdat", &mdat_body);

    [ftyp, moov, mdat].concat()
}

fn play_mp4(bytes: Vec<u8>) -> player::State {
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes,
        ext: Some("mp4".into()),
    });
    let backend = Headless::new();
    let ctx = Arc::new(codecs::context());
    let player = Player::open_source(
        src,
        backend,
        ctx,
        PlayerOptions {
            realtime: false,
            ..PlayerOptions::default()
        },
        |_| {},
    );
    player.wait()
}

#[test]
fn mp4_chapter_track_populates_state_chapters() {
    let mp4 = build_test_mp4(
        &[
            (1_500, Some("Intro")),
            (2_250, Some("Main Theme")),
            (1_250, Some("Outro")),
        ],
        5_000,
    );

    let state = play_mp4(mp4);
    assert!(
        state.error.is_none(),
        "unexpected playback error: {:?}",
        state.error
    );
    assert!(state.ended, "expected MP4 playback to end cleanly");
    assert_eq!(
        state.chapters,
        vec![
            Chapter {
                title: Some("Intro".into()),
                performer: None,
                start: Duration::ZERO,
                end: Some(Duration::from_millis(1_500)),
            },
            Chapter {
                title: Some("Main Theme".into()),
                performer: None,
                start: Duration::from_millis(1_500),
                end: Some(Duration::from_millis(3_750)),
            },
            Chapter {
                title: Some("Outro".into()),
                performer: None,
                start: Duration::from_millis(3_750),
                end: Some(Duration::from_millis(5_000)),
            },
        ]
    );
}

#[test]
fn mp4_chapter_track_preserves_explicit_end_across_gap() {
    // Sample 0 covers [0 s, 1 s], sample 1 is a 0-byte spacer covering [1 s, 2 s]
    // (skipped by the MP4 chapter reader), and sample 2 covers [2 s, 3.5 s] inside
    // a 4 s movie. Explicit chapter ends must not be extended across the gap or to
    // the movie duration.
    let mp4 = build_test_mp4(
        &[
            (1_000, Some("Act I")),
            (1_000, None),
            (1_500, Some("Act II")),
        ],
        4_000,
    );

    let state = play_mp4(mp4);
    assert!(
        state.error.is_none(),
        "unexpected playback error: {:?}",
        state.error
    );
    assert!(state.ended, "expected MP4 playback to end cleanly");
    assert_eq!(
        state.chapters,
        vec![
            Chapter {
                title: Some("Act I".into()),
                performer: None,
                start: Duration::ZERO,
                end: Some(Duration::from_secs(1)),
            },
            Chapter {
                title: Some("Act II".into()),
                performer: None,
                start: Duration::from_secs(2),
                end: Some(Duration::from_millis(3_500)),
            },
        ]
    );
}

#[test]
fn mp4_without_chapters_keeps_state_chapters_empty() {
    let mp4 = build_test_mp4(&[], 500);

    let state = play_mp4(mp4);
    assert!(
        state.error.is_none(),
        "unexpected playback error: {:?}",
        state.error
    );
    assert!(state.ended, "expected MP4 playback to end cleanly");
    assert!(
        state.chapters.is_empty(),
        "expected no chapters for MP4 without chapter track, got {:?}",
        state.chapters
    );
}
