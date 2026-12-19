# peartube-media

Rust media playback engine for PearTube on Android, macOS, and iOS. It replaces libVLC with an [OxideAV](https://github.com/OxideAV)-based demux/decode pipeline, local pure-Rust decoders and subtitle engines, and native platform backends (`MediaCodec`/AAudio on Android; `VideoToolbox`/`AVSampleBufferDisplayLayer`/CoreAudio on Apple).

Requires **Rust 1.95+** (Edition 2024).

## Scope

The workspace targets every format on VLC's published feature list plus modern web and disc codecs (HEVC, VP8, VP9, AV1, Opus, WebVTT, PGS) — **127 yardstick targets** in [`corpus/yardstick.toml`](corpus/yardstick.toml) (33 video, 49 audio, 19 subtitle, 26 container formats), plus standalone DSD (`.dsf`/`.dff`), CUE/Matroska chapters, tracker modules, and General MIDI.

Inputs come primarily from host-provided [`ByteSource`](crates/player/src/source.rs) streams (such as PearTube's multiplexed HRPC / `bare-rpc` IPC media sessions, with no loopback HTTP server), plus local files and HTTP (`http://`, or `https://` with the `https` feature) for URL and live relay streams. Optical discs, tuners, capture devices, and other network protocols are out of scope.

## Workspace Layout

50 crates under `crates/`:

| Path | Purpose |
|---|---|
| `crates/player` | Playback engine (sources, demux, sync, seek, tracks, HDR/DV, IEC 61937, CUE), `Headless`, `AndroidBackend`, and `AppleBackend` / `AppleWindowSlot` |
| `crates/codecs` | Single registry (`codecs::context()`, `codecs::register_all`). Local decoders register before OxideAV (first-registered wins); local containers register last (keyed by name). Enables `decode-only` on `oxideav-core` and `oxideav-pixfmt` so LTO removes encoders and muxers |
| `crates/codec-*` (28) | Decoders and demuxers not provided by OxideAV: TrueHD/MLP, DTS/DTS-HD MA (`codec-dca`), WMV/VC-1, WMA (v1/v2/Pro/Lossless/Voice), RealVideo/RealAudio, DV, VP3–6, SVQ1/3, ALAC/QDM2/MACE, ATRAC1/3/3+, APE, WavPack/DSD, Musepack, TTA, Shorten, TAK, MPEG-4 ALS, GSM, Speex, AMR/QCELP, DVD/Blu-ray LPCM, MPEG Layer I/II, tracker modules (`codec-tracker`), and General MIDI (`codec-midi`) |
| `crates/demux-*` (5) | ASF, RealMedia, MXF, raw/miscellaneous containers (`.dsf`/`.dff`, Dirac/VC-2, PVA, etc.), and shared seek helpers (`demux-seek-core`) |
| `crates/subs-*` (4) | Text subtitle demuxers/decoders (`subs-text`), safe-Rust libass renderer (`subs-render`), bitmap subtitles (`subs-bitmap`: PGS, DVB, DVD/VobSub, CVD/OGT), and ATSC A/53 closed captions (`subs-cc`: EIA-608, CEA-708) |
| `crates/audio-trim`, `crates/mpegaudiodsp` | Container encoder-delay / end-padding trimmer and shared fixed-point MPEG/Musepack synthesis DSP |
| `crates/e2e`, `crates/perf`, `crates/refcheck`, `crates/check-*` (6) | Headless corpus runner (`target/e2e/codecs.json`), decoder speed audit, and differential test suites against FFmpeg, libxaac, libopenmpt, and libass |

## Usage

```rust
use std::sync::Arc;
use std::time::Duration;
use player::{ByteSource, Event, Headless, Player, PlayerOptions};

let ctx = Arc::new(codecs::context());
let backend = Headless::new(); // or AppleBackend::new() / AndroidBackend::new()

// Primary PearTube path: direct host ByteSource (for example an HRPC / bare-rpc IPC session)
let player = Player::open_source(
    source, // Arc<dyn ByteSource>
    backend,
    ctx,
    PlayerOptions::default(),
    |event| match event {
        Event::Changed => {}
        Event::Ended => {}
        Event::Error(msg) => eprintln!("playback error: {msg}"),
    },
);

// Or open a local path, file://, or HTTP URL:
// let player = Player::open("http://127.0.0.1:8080/video.mkv", backend, ctx, options, on_event);

player.play();
player.seek(Duration::from_secs(30));
player.select_audio(Some(1));
player.select_subtitle(None);
player.set_background_audio(false);
player.suspend();
player.resume();

let state = player.state();
let final_state = player.wait();
```

- **Direct IPC / `ByteSource` contract:** Implement `ByteSource` (`size() -> Option<u64>`, `read_at(offset, buf)`, `cancel()`, optional `extension_hint()`) and pass it to `Player::open_source`. `size() == Some(_)` enables random-access seeking; `None` streams unbounded/live input. `Player` registers its `SourceMonitor` before starting the pipeline thread, so `Drop` calls `ByteSource::cancel()` immediately to unblock in-flight IPC reads and join the read-ahead worker cleanly.
- **Native view attachment:** Attach `AppleBackend` to an `NSView`/`UIView` (or use `AppleWindowSlot::open` on macOS for a view below the host content layer). On Android, register surfaces through `player::android::SurfaceRegistry` and pass bindings to `AndroidBackend::set_video_surface` / `set_subtitle_surface`.
- **Cargo features on `player`:**
  - Default builds support `ByteSource`, local paths/`file://`, and plain `http://` (omitting `rustls`/`ring` to save binary size).
  - `https`: enables `oxideav-http/tls` for `https://` URLs.
  - `probe`: enables Android NDK probe examples (`android_probe`, `android_sync`).

## Architecture Highlights

### Sources, Streaming & Sync
- **Direct IPC & read-ahead ring:** A 64 MiB `ReadAheadSource` ring (512 KiB reads, 1 MiB refill hysteresis, 1/8 tail kept warm) wraps `ByteSource` (used by PearTube's HRPC / `bare-rpc` media sessions across Desktop, iOS, and Android), local files, or `oxideav-http`'s HTTP/1.1 Range client. Starvation callbacks drive `State::buffering`.
- **Live HTTP fallback:** When an `http://` endpoint answers `200 OK` without range support (such as a live MPEG-TS relay), `StreamingHttpSource` streams chunked or EOF-delimited bodies while serving container probe rewinds from the in-RAM ring.
- **Clock & seeking:** The audio sink's presented position is the master clock while audio plays; a free-running clock takes over when audio is absent or ended. Seeking handles open-GOP / non-IDR H.264 and HEVC entry points, decode-order MP4 timestamps without `ctts`, and non-seeking subtitle switches.
- **Background audio:** `Player::set_background_audio(true)` drains video packets paced to the clock while no video surface is bound, then resumes decoding at the next keyframe when turned off.

### Video, HDR & Display
- **Hardware first with software fallback:**
  - **Android (`MediaCodec`):** H.264, HEVC / Dolby Vision, VP8, VP9, AV1, MPEG-4 Part 2, H.263, and MPEG-2, with hardware VSYNC phase-centering and `ANativeWindow` fallback (`P010` / `YV12` / `RGBA_8888`).
  - **Apple (`VideoToolbox`):** H.264, HEVC / Dolby Vision, VP9, and AV1 when hardware decode is supported (`VTIsHardwareDecodeSupported`), presenting IOSurface-backed buffers on `AVSampleBufferDisplayLayer` with 8/10/16-bit 4:2:0, 4:2:2, and 4:4:4 software pools.
  - Any declined or mid-stream hardware failure falls back to software decoding at the next keyframe. Multithreaded software decoding (`ExecutionContext::auto()`) runs on H.264, HEVC, AV1, VP9, and VC-1.
- **HDR, Dolby Vision & AFR:** Propagates HDR10 (`mdcv`/`clli`), HLG, HDR10+, and Dolby Vision metadata from MP4/Matroska containers and inline SEI/OBUs. Rewrites Dolby Vision Profile 7 packets to CRC-verified Profile 8.1 RPUs for hardware decoders, or performs safe-Rust 12-bit FEL dual-layer reconstruction when `PlayerOptions::prefer_fel_12bit` is set. `PlayerOptions::frame_rate_mode` (`Seamless`, `Exact`, `Off`) negotiates display refresh-rate matching.

### Audio & Passthrough
- **Full-width PCM & trimming:** Preserves native interleaved `U8`, `S16`, `S24`, `S32`, `F32`, and `F64` PCM without `f32` narrowing, normalizes speaker layouts (`channel_order`), and applies container-declared encoder delay and end padding once after decode (`crates/audio-trim`).
- **Routing (`PlayerOptions::audio_mode`):**
  - `Auto`: keeps discrete multichannel LPCM when the endpoint supports it, folds `>2` channels to stereo via 64-bit `StereoMix` on 2-channel endpoints, and uses direct/compressed output where supported.
  - `BitPerfectPcm`: keeps native bit depth and multichannel LPCM, matching macOS CoreAudio nominal sample rate and restoring the prior rate on drop.
  - `Passthrough`: sends AC-3/E-AC-3 compressed on Apple and IEC 61937 bitstreams on Android (AC-3, E-AC-3 Atmos, DTS, DTS-HD MA / DTS:X HBR, and Dolby TrueHD MAT 2.0).
  - `Stereo`: always downmixes `>2` channels to stereo.
- **DSD, CUE, Trackers & MIDI:** Decodes `.dsf`/`.dff` and WavPack DSD with 48-tap `dsd2pcm`, a 512-tap 64-bit Blackman-Harris filter (`PlayerOptions::steep_dsd_filter`), or DoP framing. Parses `.cue` sheets and Matroska chapters into `State::chapters`. `codec-tracker` ports libopenmpt 0.8.9 (MOD, S3M with OPL FM, XM, IT, MTM, 669, ULT, STM). `codec-midi` ports FluidSynth 2.6.1 for `.mid`/`.midi`/`.kar` and requires the host app to supply a local SF2 path in `PlayerOptions::soundfont` (no bank is bundled).

### Subtitles & Closed Captions
- **Text & styling:** `subs-text` handles SubRip, ASS/SSA, WebVTT (including W3C section 7 placement, regions, and `::cue` styles), TTML, MicroDVD, SubViewer, SAMI, VPlayer, MPL2, MP4 `mov_text`, USF, CMML, Kate, and `.scc`. `subs-render` renders styled text and ASS/SSA via a safe-Rust libass port using runtime OS fonts plus embedded/Matroska fonts (no bundled TTFs; configurable via `PlayerOptions::fonts`).
- **Bitmaps & captions:** `subs-bitmap` decodes PGS, DVB, DVD/VobSub (including paired `.idx`/`.sub`), and CVD/OGT. `subs-cc` extracts ATSC A/53 EIA-608 (`CAPTIONS_608`) and CEA-708 (`CAPTIONS_708`) streams from H.264, HEVC, and MPEG-1/2 video.

### Optional native CPU decoding

The default build uses Rust software decoders. Native hosts can enable `player/ffmpeg` and call `player::ffmpeg::register(&mut ctx)` before `codecs::register_all(&mut ctx)` on a new `RuntimeContext`. This selects the H.264, HEVC and libdav1d AV1 decoders in shared `libavcodec`. It keeps the Rust demuxers and playback controls. Set `FFMPEG_DIR` to the prefix with `include/` and `lib/` when building outside the system search path. The host must provide matching shared libraries at runtime. The Linux benchmark accepts `PT_FFMPEG=1` with a separate `WORK` directory.

### Safety
The playback engine confines `unsafe` to platform and FFI backends (`android`, `apple`, optional `ffmpeg`) and POSIX/Mach clock helpers (`clock`). The Rust pipeline bounds packet queues, frame dimensions and allocations. `catch_unwind` can catch Rust panics, not native library faults. Keep the optional native libraries up to date.

## OxideAV Dependencies & Build Profiles

All 42 OxideAV crates are pinned by git revision in `[patch.crates-io]` in [`Cargo.toml`](Cargo.toml) (31 forks under `ayooooo123/oxideav-*` and 11 upstream `OxideAV/oxideav-*` crates):

```sh
python3 scripts/pin-oxideav.py ~/projects/oxideav   # refresh [patch.crates-io] pins
python3 scripts/upstream-status.py [--merge]        # check fork divergence from upstream
```

Release builds use `lto = "fat"`, `codegen-units = 1`, and `strip = true`:
- `opt-level = 3`: hot decoders (`oxideav-h264`, `oxideav-h265`, `oxideav-av1`, `oxideav-vp9`, `oxideav-mpeg12video`, `oxideav-mpeg4video`, `codec-mlp`) and `perf`.
- `opt-level = 2` / `"s"`: `oxideav-core` (`2`), `oxideav-pixfmt`, `oxideav-mkv`, `oxideav-mp4`, and the workspace default (`"s"`).
- `opt-level = "z"`: all other workspace crates and external dependencies.

## Verification

Most differential suites use external oracles (`FATE_SUITE`, `FFMPEG_SAMPLES`, pinned FFmpeg, optional `PEARTUBE_TEST_SF2`, `SUBTITLE_TEST_FONTS`, and `VLC_SRC`):

```sh
# Player unit & integration tests (includes realtime audio-master sync checks)
cargo test -p player

# Full headless corpus runner against FFmpeg (writes target/e2e/codecs.json)
# Fetch pinned archive samples first with: sh corpus/fetch-samples.sh
cargo run --release -p e2e -- [--filter <name>] [--fuzz]

# Rebuild the CPU comparison from the saved runs. No video files or compilation required.
python3 crates/deckard-bench/bench.py crates/deckard-bench/results --report-only
python3 crates/deckard-bench/bench.py crates/deckard-bench/results/native --report-only

# Software decoder speed audit (×real-time + frame/PCM verification)
cargo run --release -p perf -- --out target/perf/perf.json [--threads auto] [--filter <name>]

# Focused differential & robustness suites
cargo test -p check-decoders -p check-mkv -p check-aac -p check-mpegts -p check-mpeg4 -p check-h263
cargo test -p subs-bitmap -p subs-cc -p subs-text

# Subtitle font rendering checks (downloads pinned DejaVu/Noto test fonts outside the repo)
python3 scripts/fetch-subtitle-fonts.py
cargo test -p subs-render

# MIDI (requires local GeneralUser GS 2.0.3 SF2) and tracker module oracles
PEARTUBE_TEST_SF2=/path/to/GeneralUser-GS.sf2 cargo test -p codec-midi
python3 scripts/check-tracker.py --corpus /path/to/oracles --renderer target/release/examples/render --report target/tracker-oracle.json

# Native platform probes (macOS VideoToolbox/CoreAudio and Android MediaCodec/AAudio)
CARGO_TARGET_DIR="$PWD/target" sh crates/player/examples/apple_play.sh /path/to/clip.mkv [--software] [--transport]
cargo rustc -p player --target aarch64-linux-android --features probe --example android_sync -- -C link-arg=-Wl,-z,max-page-size=16384
```

## Licenses

- **MIT** (default workspace license): `player`, `codecs`, `audio-trim`, `codec-mp2`, `e2e`, `perf`, `refcheck`, and `check-*`.
- **LGPL-2.1-or-later**: FFmpeg/VLC/FluidSynth-ported crates (`codec-*` except `codec-mp2` and `codec-tracker`, all `demux-*`, `mpegaudiodsp`, `subs-bitmap`, `subs-cc`, and `subs-text`). Each carries its own `LICENSE` and upstream headers.
- **BSD-3-Clause**: `codec-tracker` (libopenmpt 0.8.9 port).
- **MIT AND ISC**: `subs-render` (libass port).
