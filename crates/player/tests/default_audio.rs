//! Which audio track plays when nobody chose one: `Player::open_source` on Matroska files with
//! several PCM tracks.

use std::sync::Arc;
use std::time::{Duration, Instant};

use player::source::ByteSource;
use player::{Headless, Player, PlayerOptions, State};

struct Bytes(Vec<u8>);

impl ByteSource for Bytes {
    fn size(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let rest = self.0.get(offset as usize..).unwrap_or_default();
        let take = buf.len().min(rest.len());
        buf[..take].copy_from_slice(&rest[..take]);
        Ok(take)
    }

    fn extension_hint(&self) -> Option<&str> {
        Some("mkv")
    }
}

fn elem(id: u32, body: &[u8]) -> Vec<u8> {
    let id = id.to_be_bytes();
    let mut out = id[id.iter().position(|&b| b != 0).unwrap()..].to_vec();
    out.extend_from_slice(&(0x1000_0000 | body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn uint(id: u32, value: u32) -> Vec<u8> {
    elem(id, &value.to_be_bytes())
}

#[derive(Clone)]
struct Audio {
    language: Option<&'static str>,
    name: &'static str,
    default: bool,
    codec: &'static str,
    /// The id of a track flag that is set (`FlagCommentary`, `FlagVisualImpaired`).
    flag: Option<u32>,
}

fn audio(language: &'static str) -> Audio {
    Audio { language: Some(language), name: "", default: false, codec: "A_PCM/INT/LIT", flag: None }
}

/// 0.1 s of silence on every track.
fn mkv(tracks: &[Audio]) -> Vec<u8> {
    let header = [uint(0x4286, 1), uint(0x42F7, 1), uint(0x42F2, 4), uint(0x42F3, 8), elem(0x4282, b"matroska"), uint(0x4287, 4), uint(0x4285, 2)];
    let info = [uint(0x2A_D7B1, 1_000_000), elem(0x4489, &100f64.to_be_bytes())];
    let entries: Vec<u8> = tracks
        .iter()
        .zip(1u32..)
        .flat_map(|(track, number)| {
            let format = [elem(0xB5, &48_000f64.to_be_bytes()), uint(0x9F, 1), uint(0x6264, 16)];
            let mut body = [uint(0xD7, number), uint(0x73C5, number), uint(0x83, 2), uint(0x88, track.default.into())].concat();
            body.extend(elem(0x86, track.codec.as_bytes()));
            body.extend(elem(0xE1, &format.concat()));
            body.extend(track.language.map(|code| elem(0x22_B59C, code.as_bytes())).unwrap_or_default());
            body.extend(if track.name.is_empty() { Vec::new() } else { elem(0x536E, track.name.as_bytes()) });
            body.extend(track.flag.map(|id| uint(id, 1)).unwrap_or_default());
            elem(0xAE, &body)
        })
        .collect();
    let mut cluster = uint(0xE7, 0);
    for number in 1..=tracks.len() as u8 {
        let mut block = vec![0x80 | number, 0, 0, 0x80];
        block.resize(4 + 9600, 0);
        cluster.extend(elem(0xA3, &block));
    }
    let segment = [elem(0x1549_A966, &info.concat()), elem(0x1654_AE6B, &entries), elem(0x1F43_B675, &cluster)];
    [elem(0x1A45_DFA3, &header.concat()), elem(0x1853_8067, &segment.concat())].concat()
}

/// The place of the track that plays, for a device set to `languages`.
fn plays(tracks: &[Audio], languages: &[&str]) -> Option<u32> {
    plays_with(tracks, languages, None)
}

fn plays_with(tracks: &[Audio], languages: &[&str], chosen: Option<u32>) -> Option<u32> {
    let options = PlayerOptions {
        audio: chosen,
        audio_languages: languages.iter().map(|code| code.to_string()).collect(),
        ..PlayerOptions::default()
    };
    let player =
        Player::open_source(Arc::new(Bytes(mkv(tracks))), Headless::new(), Arc::new(codecs::context()), options, |_| {});
    let state = player.wait();
    assert_eq!(state.tracks.len(), tracks.len(), "every track is listed, error {:?}", state.error);
    state.audio
}

#[test]
fn the_device_language_comes_before_the_files_default_and_its_first_track() {
    let film = [Audio { default: true, ..audio("hin") }, audio("hin"), audio("eng")];
    assert_eq!(plays(&film, &["en-US"]), Some(2));
    // The first of the device's languages that the film has.
    assert_eq!(plays(&film, &["cy-GB", "en-GB", "hi-IN"]), Some(2));
    // A track chosen before the start comes first.
    assert_eq!(plays_with(&film, &["en-US"], Some(1)), Some(1));
}

#[test]
fn both_forms_of_a_language_code_match() {
    for (code, device) in [("ger", "de-AT"), ("deu", "de"), ("de-DE", "de-CH"), ("fre", "fr-CA"), ("zho", "zh-Hant-TW"), ("fil", "fil-PH")] {
        assert_eq!(plays(&[audio("hin"), audio(code)], &[device]), Some(1), "{code} for {device}");
    }
    // Matroska: a track without a language is English.
    assert_eq!(plays(&[audio("hin"), Audio { language: None, ..audio("") }], &["en"]), Some(1));
}

#[test]
fn without_the_device_language_the_files_default_plays() {
    let film = [audio("hin"), audio("tam"), Audio { default: true, ..audio("tel") }];
    assert_eq!(plays(&film, &["en-US"]), Some(2));
    assert_eq!(plays(&film, &[]), Some(2));
    assert_eq!(plays(&[audio("hin"), audio("tam")], &["en-US"]), Some(0));
}

#[test]
fn a_commentary_or_described_track_is_never_the_default() {
    let film = Audio { default: true, ..audio("hin") };
    for extra in [
        Audio { flag: Some(0x55AF), ..audio("eng") },
        Audio { flag: Some(0x55AC), ..audio("eng") },
        Audio { name: "Commentary with the director", ..audio("eng") },
        Audio { name: "English Audio Description", ..audio("eng") },
        Audio { name: "English Audio-Description", ..audio("eng") },
        Audio { name: "English (AD)", ..audio("eng") },
    ] {
        assert_eq!(plays(&[extra.clone(), film.clone()], &["en"]), Some(1), "{} {:?}", extra.name, extra.flag);
        assert_eq!(plays(&[extra, film.clone(), audio("eng")], &["en"]), Some(2));
    }
    for name in ["Adagio", "Radio mix", "Canada"] {
        assert_eq!(plays(&[film.clone(), Audio { name, ..audio("eng") }], &["en"]), Some(1), "{name}");
    }
}

#[test]
fn a_chosen_track_that_cannot_play_gives_way_to_the_default() {
    let unknown = Audio { codec: "A_NO_SUCH_CODEC", ..audio("eng") };
    let film = [audio("hin"), unknown, audio("eng")];
    for chosen in [1, 9] {
        assert_eq!(plays_with(&film, &["en"], Some(chosen)), Some(2), "track {chosen}");
    }
}

/// The app restores a remembered choice after `open`, so it can come as a switch.
#[test]
fn a_switch_to_a_track_that_cannot_play_keeps_the_sound() {
    let unknown = Audio { codec: "A_NO_SUCH_CODEC", ..audio("eng") };
    let film = mkv(&[audio("hin"), unknown, audio("eng")]);
    for (chosen, playing) in [(Some(1), Some(2)), (Some(9), Some(2)), (Some(0), Some(0)), (None, None)] {
        let options = PlayerOptions { audio_languages: vec!["en".into()], ..PlayerOptions::default() };
        let source = Arc::new(Bytes(film.clone()));
        let player = Player::open_source(source, Headless::new(), Arc::new(codecs::context()), options, |_| {});
        player.pause();
        let deadline = Instant::now() + Duration::from_secs(30);
        let wait_for = |what: &str, done: &dyn Fn(&State) -> bool| {
            while !done(&player.state()) {
                assert!(Instant::now() < deadline, "{what}: {:?}", player.state());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait_for("no tracks", &|state| !state.tracks.is_empty());
        assert_eq!(player.state().audio, Some(2));
        player.select_audio(chosen);
        // Both selections are applied together, so this one tells when the first was.
        player.select_subtitle(Some(77));
        wait_for("no switch", &|state| state.subtitle == Some(77));
        assert_eq!(player.state().audio, playing, "after a switch to {chosen:?}");
        player.play();
        let state = player.wait();
        assert_eq!((state.audio, state.error), (playing, None), "at the end, after a switch to {chosen:?}");
    }
}

#[test]
fn a_track_the_device_cannot_play_gives_way_to_one_it_can() {
    let unknown = Audio { codec: "A_NO_SUCH_CODEC", default: true, ..audio("eng") };
    assert_eq!(plays(&[unknown.clone(), audio("hin")], &["en"]), Some(1));
    assert_eq!(plays(&[unknown, audio("hin"), audio("eng")], &["en"]), Some(2));
}
