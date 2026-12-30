# Architecture

This page explains how the engine works. For the API, see [Using the player](usage.md). For the list of crates, see [Crates](crates.md).

## Sources, streaming and sync

- **Direct IPC and read-ahead ring:** A 64 MiB `ReadAheadSource` ring (512 KiB reads, 1 MiB refill hysteresis, 1/8 tail kept warm) wraps an unbounded `ByteSource` or `oxideav-http`'s HTTP/1.1 Range client. Starvation callbacks drive `State::buffering`.
- **Block read-ahead:** A `ByteSource` of known size (PearTube's HRPC / `bare-rpc` media sessions across Desktop, iOS, and Android) is read as 512 KiB blocks, up to 64 MiB kept across seeks. The block the reader is in, the next one and the last one (for an index at the end of the file) are requested first. When the source allows `concurrent_reads()`, four threads keep the reader's blocks and one read-ahead request in flight at once; otherwise one thread makes one request at a time. A block that keeps failing backs off on its own and surfaces its error after a 30 s budget of its own, whatever other blocks return.
- **Local files:** Files use a smaller window: 24 MiB ahead and 8 MiB behind. After an open or a seek, the first read fetches only the requested prefix.
- **Live HTTP fallback:** When an `http://` endpoint answers `200 OK` without range support (such as a live MPEG-TS relay), `StreamingHttpSource` streams chunked or EOF-delimited bodies while serving container probe rewinds from the in-RAM ring.
- **Clock and seeking:** The audio sink's presented position is the master clock while audio plays; a free-running clock takes over when audio is absent or ended. Seeking handles open-GOP / non-IDR H.264 and HEVC entry points, decode-order MP4 timestamps without `ctts`, and non-seeking subtitle switches.
- **Background audio:** `Player::set_background_audio(true)` drains video packets paced to the clock while no video surface is bound, then resumes decoding at the next keyframe when turned off.

## Video, HDR and display

- **Hardware first with software fallback:**
  - **Android (`MediaCodec`):** H.264, HEVC / Dolby Vision, VP8, VP9, AV1, MPEG-4 Part 2, H.263, and MPEG-2, with hardware VSYNC phase-centering and `ANativeWindow` fallback (`P010` / `YV12` / `RGBA_8888`).
  - **Apple (`VideoToolbox`):** H.264, HEVC / Dolby Vision, VP9, and AV1 when hardware decode is supported (`VTIsHardwareDecodeSupported`), presenting IOSurface-backed buffers on `AVSampleBufferDisplayLayer` with 8/10/16-bit 4:2:0, 4:2:2, and 4:4:4 software pools.
  - Any declined or mid-stream hardware failure falls back to software decoding at the next keyframe. Software decoding uses a per-stream thread budget chosen from the coded pixel rate (`decoder_threads`), capped by available cores, on H.264, HEVC, AV1, VP9, and VC-1; wasm32 decodes serially.
- **HDR and Dolby Vision:** Propagates HDR10 (`mdcv`/`clli`), HLG, HDR10+, and Dolby Vision metadata from MP4/Matroska containers and inline SEI/OBUs. Rewrites Dolby Vision Profile 7 packets to CRC-verified Profile 8.1 RPUs for hardware decoders, or performs safe-Rust 12-bit FEL dual-layer reconstruction when `PlayerOptions::prefer_fel_12bit` is set.
- **Refresh rate:** `PlayerOptions::frame_rate_mode` (`Seamless`, `Exact`, `Off`) negotiates display refresh-rate matching.

## Audio and passthrough

- **Full-width PCM and trimming:** Preserves native interleaved `U8`, `S16`, `S24`, `S32`, `F32`, and `F64` PCM without `f32` narrowing, normalizes speaker layouts (`channel_order`), and applies container-declared encoder delay and end padding once after decode (`crates/audio-trim`).
- **Routing (`PlayerOptions::audio_mode`):**
  - `Auto`: keeps discrete multichannel LPCM when the endpoint supports it, folds `>2` channels to stereo via 64-bit `StereoMix` on 2-channel endpoints, and uses direct/compressed output where supported. It never drops DTS-HD to its lossy core. If the output does not take DTS-HD, Android decodes it to lossless PCM.
  - `BitPerfectPcm`: keeps native bit depth and multichannel LPCM, matching macOS CoreAudio nominal sample rate and restoring the prior rate on drop.
  - `Passthrough`: sends AC-3/E-AC-3 compressed on Apple and IEC 61937 bitstreams on Android (AC-3, E-AC-3 Atmos, DTS, DTS-HD MA / DTS:X HBR, and Dolby TrueHD MAT 2.0).
  - `Stereo`: always downmixes `>2` channels to stereo.
- **DSD:** Decodes `.dsf`/`.dff` and WavPack DSD with 48-tap `dsd2pcm`, a 512-tap 64-bit Blackman-Harris filter (`PlayerOptions::steep_dsd_filter`), or DoP framing.
- **Chapters:** Parses `.cue` sheets and Matroska chapters into `State::chapters`.
- **Trackers and MIDI:** `codec-tracker` ports libopenmpt 0.8.9 (MOD, S3M with OPL FM, XM, IT, MTM, 669, ULT, STM). `codec-midi` ports FluidSynth 2.6.1 for `.mid`/`.midi`/`.kar` and requires the host app to supply a local SF2 path in `PlayerOptions::soundfont` (no bank is bundled).

## Subtitles and closed captions

- **Text and styling:** `subs-text` handles SubRip, ASS/SSA, WebVTT (including W3C section 7 placement, regions, and `::cue` styles), TTML, MicroDVD, SubViewer, SAMI, VPlayer, MPL2, MP4 `mov_text`, USF, CMML, Kate, and `.scc`. `subs-render` renders styled text and ASS/SSA via a safe-Rust libass port using runtime OS fonts plus embedded/Matroska fonts (no bundled TTFs; configurable via `PlayerOptions::fonts`).
- **Bitmaps and captions:** `subs-bitmap` decodes PGS, DVB, DVD/VobSub (including paired `.idx`/`.sub`), and CVD/OGT. `subs-cc` extracts ATSC A/53 EIA-608 (`CAPTIONS_608`) and CEA-708 (`CAPTIONS_708`) streams from H.264, HEVC, and MPEG-1/2 video.

## Safety

Every non-`player` library crate and every pure-Rust module of `player` enforces `#[forbid(unsafe_code)]`; `unsafe` is confined to platform OS/FFI backends (`android`, `apple`), POSIX/Mach clock helpers (`clock`), and the SIMD row kernels in `crates/player/src/pixpack.rs`, the one allowed SIMD exception. `pixpack` unsafe code is limited to row copy/fill and byte/word chroma interleave and shift on slices whose bounds are checked at every entry point, with an `unsafe trait` destination contract and every ISA path tested bit-exact against its scalar reference. Demuxing and decoding run under `catch_unwind` with bounded packet queues, frame/canvas dimensions, and allocation budgets for untrusted peer streams.
