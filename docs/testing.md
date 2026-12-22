# Testing and benchmarks

## What CI runs

- [`ci.yml`](../.github/workflows/ci.yml) runs on Linux. It runs a set of `player` library tests by name filter, the `android_clock` and `android_hdr` test files, and the `codec-apple-audio` library tests. It also checks that `player` compiles for Android arm64 and armv7.
- [`apple-audio.yml`](../.github/workflows/apple-audio.yml) runs named Apple audio tests on macOS, only when a pull request changes the Apple audio or clock file, or the workflow itself.
- [`audit-gates.yml`](../.github/workflows/audit-gates.yml) and [`audit-gate-g1.yml`](../.github/workflows/audit-gate-g1.yml) check swallowed errors, Clippy, baselines, model trailers and reviews.

CI does not run the other tests on this page. A filter that matches no test still passes, so check the filters when you add or rename a test.

## Fixtures

Most differential tests compare with an external reference, called an oracle. They read local folders. Set the variables yourself; the defaults are folders below your home folder. A missing sample fails the test.

| Variable | What it points to |
|---|---|
| `FATE_SUITE` | FFmpeg's FATE sample suite |
| `FFMPEG_SAMPLES` | Files of FFmpeg's sample archive, pinned in [`corpus/samples.sha256`](../corpus/samples.sha256) |
| `FFMPEG_SRC` | An FFmpeg source tree at commit `2da55bf`, with `ffmpeg` and `ffprobe` built |
| `PEARTUBE_CORPUS_DIR` | Synthetic files from [`corpus/generate.sh`](../corpus/generate.sh) and [`corpus/perf-inputs.sh`](../corpus/perf-inputs.sh) |
| `ISO_USAC` | ISO USAC files, see [their README](../crates/check-aac/tests/data/iso-usac/README.md) |
| `TRACKER_CORPUS` | Tracker modules, pinned in [`corpus/tracker.tsv`](../corpus/tracker.tsv) |
| `PEARTUBE_TEST_SF2` | A local GeneralUser GS 2.0.3 SF2 file, for `codec-midi` |
| `PEARTUBE_SOUNDFONT` | A local SF2 file, for the MIDI entries of `e2e` |
| `SUBTITLE_TEST_FONTS` | The fonts from `scripts/fetch-subtitle-fonts.py` |
| `VLC_SRC` | A VLC source checkout, for `subs-bitmap` and `subs-cc` |

The pixel tests of `subs-render` use libass as their reference. The pinned FFmpeg has no libass, so they run the `ffmpeg` on your `PATH`, which must have the `subtitles` filter.

Tests that need real video use files that you already have, passed in as a folder. Tests and coding agents must not download samples. Do not commit media files or the titles of real films or music.

A person can fill `FFMPEG_SAMPLES` by hand with `bash corpus/fetch-samples.sh`. It downloads the pinned archive files and checks their hashes.

## Test commands

```sh
# Player unit & integration tests (includes realtime audio-master sync checks)
cargo test -p player

# Focused differential & robustness suites
cargo test -p check-decoders -p check-mkv -p check-aac -p check-mpegts -p check-mpeg4 -p check-h263
cargo test -p subs-bitmap -p subs-cc -p subs-text

# Subtitle font rendering checks (downloads pinned DejaVu/Noto test fonts outside the repo)
python3 scripts/fetch-subtitle-fonts.py
cargo test -p subs-render

# MIDI (requires local GeneralUser GS 2.0.3 SF2)
PEARTUBE_TEST_SF2=/path/to/GeneralUser-GS.sf2 cargo test -p codec-midi

# Tracker module oracle (compares renders with openmpt123)
cargo build --release -j 2 -p codec-tracker --example render
python3 scripts/check-tracker.py --corpus /path/to/oracles --renderer target/release/examples/render --report target/tracker-oracle.json
```

## Corpus runner

`e2e` plays every entry of [`corpus/manifest.toml`](../corpus/manifest.toml) through the headless backend, compares each stream with FFmpeg, and writes `target/e2e/codecs.json`. The head of the manifest explains the compare rules.

```sh
cargo run --release -p e2e -- [--filter <name>] [--fuzz]
```

## Decoder speed audit

`perf` measures each software decoder as a multiple of real time, and checks the frames or the PCM against FFmpeg.

```sh
cargo run --release -p perf -- --out target/perf/perf.json [--threads auto] [--filter <name>]
cargo run --release -p perf -- --list                   # every manifest stream
cargo run --release -p perf -- --filter <name> --loop 30   # decode in a loop, for a profiler
```

Earlier results are in [`table.md`](../crates/perf/results/table.md).

## Native platform probes

These cover VideoToolbox and CoreAudio on macOS, and MediaCodec and AAudio on Android. The Android probe needs the NDK.

```sh
CARGO_TARGET_DIR="$PWD/target" sh crates/player/examples/apple_play.sh /path/to/clip.mkv [--software] [--transport]
cargo rustc -p player --target aarch64-linux-android --features probe --example android_sync -- -C link-arg=-Wl,-z,max-page-size=16384
```
