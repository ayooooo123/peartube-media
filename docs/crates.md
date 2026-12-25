# Crates

The workspace has 53 crates under `crates/`. OxideAV provides the formats that are not listed here. See [Dependencies](dependencies.md) for its pins.

LGPL-2.1-or-later crates port code from FFmpeg, VLC or FluidSynth. `codec-tracker` ports libopenmpt, and `subs-render` ports libass. These crates keep the upstream headers. The LGPL crates (except `demux-seek-core`) and `codec-tracker` also have their own `LICENSE` file.

## Engine

| Crate | Purpose | License |
|---|---|---|
| `player` | Playback engine (sources, demux, sync, seek, tracks, HDR/DV, IEC 61937, CUE), `Headless`, `AndroidBackend`, and `AppleBackend` / `AppleWindowSlot` | MIT |
| `codecs` | Single registry (`codecs::context()`, `codecs::register_all`). Local decoders register before OxideAV (first-registered wins); local containers register last (keyed by name). Enables `decode-only` on `oxideav-core` and `oxideav-pixfmt` so LTO removes encoders and muxers | MIT |
| `audio-trim` | Removes container-declared encoder delay and end padding, once, after decoding | MIT |
| `hevc-packets` | Gives every HEVC picture one packet with all its NAL units, for the player and the web engine | MIT |
| `mpegaudiodsp` | Fixed-point MPEG audio synthesis filter, shared by the MPEG audio and Musepack decoders | LGPL-2.1-or-later |

## Video decoders

| Crate | Purpose | License |
|---|---|---|
| `codec-dav1d` | AV1 on stock dav1d (C) for the player's macOS and iOS software path (`player` feature `dav1d`), with oxideav-av1 as the fallback. Links dav1d, whose BSD-2-Clause notice is in `LICENSE-dav1d` | MIT |
| `codec-dv` | DV, DVCPRO50 and DVCPRO HD video, DV audio, and the raw DV demuxer | LGPL-2.1-or-later |
| `codec-rv` | RealVideo 1.0 to 4.0 (RV10, RV20, RV30, RV40) | LGPL-2.1-or-later |
| `codec-svq1` | Sorenson Video 1 | LGPL-2.1-or-later |
| `codec-svq3` | Sorenson Video 3 | LGPL-2.1-or-later |
| `codec-vp3` | On2 VP3 and VP4 | LGPL-2.1-or-later |
| `codec-vp56` | On2 VP5 and VP6, including the Flash variants | LGPL-2.1-or-later |
| `codec-wmv` | MS-MPEG-4 v1 to v3, WMV1, WMV2, WMV3 and VC-1, and the raw VC-1 / RCV demuxers | LGPL-2.1-or-later |

## Audio decoders

| Crate | Purpose | License |
|---|---|---|
| `codec-als` | MPEG-4 ALS | LGPL-2.1-or-later |
| `codec-ape` | Monkey's Audio (APE) decoder and demuxer | LGPL-2.1-or-later |
| `codec-apple-audio` | ALAC, QDM2, QDMC, and MACE 3:1 and 6:1 | LGPL-2.1-or-later |
| `codec-atrac` | ATRAC1, ATRAC3 and ATRAC3+ decoders, and the AEA and OMA demuxers | LGPL-2.1-or-later |
| `codec-dca` | DTS and DTS-HD MA decoder and demuxers | LGPL-2.1-or-later |
| `codec-gsm` | GSM 06.10, Microsoft GSM, and the raw GSM demuxer | LGPL-2.1-or-later |
| `codec-lpcm` | DVD-Video and Blu-ray LPCM | LGPL-2.1-or-later |
| `codec-midi` | General MIDI player (FluidSynth 2.6.1 port); needs a local SF2 file | LGPL-2.1-or-later |
| `codec-mlp` | MLP and Dolby TrueHD decoder and raw demuxers | LGPL-2.1-or-later |
| `codec-mp1` | MPEG audio Layer I | LGPL-2.1-or-later |
| `codec-mp2` | MPEG audio Layer II | MIT |
| `codec-musepack` | Musepack SV7 and SV8 decoders and demuxers | LGPL-2.1-or-later |
| `codec-ra` | RealAudio: ra_144, ra_288, RALF, Cook and SIPR | LGPL-2.1-or-later |
| `codec-shorten` | Shorten decoder and raw `.shn` demuxer | LGPL-2.1-or-later |
| `codec-speech` | AMR-NB, AMR-WB and QCELP decoders, and the AMR and QCP demuxers | LGPL-2.1-or-later |
| `codec-speex` | Speex | LGPL-2.1-or-later |
| `codec-tak` | TAK decoder and demuxer | LGPL-2.1-or-later |
| `codec-tracker` | Tracker modules: MOD, S3M, XM, IT, MTM, 669, ULT, STM (libopenmpt 0.8.9 port) | BSD-3-Clause |
| `codec-tta` | TTA (True Audio) decoder and demuxer | LGPL-2.1-or-later |
| `codec-wavpack` | WavPack decoder and demuxer, and the DSD decoders | LGPL-2.1-or-later |
| `codec-wma` | Windows Media Audio v1, v2, Pro, Lossless and Voice | LGPL-2.1-or-later |

## Demuxers

| Crate | Purpose | License |
|---|---|---|
| `demux-asf` | ASF | LGPL-2.1-or-later |
| `demux-misc` | Raw and miscellaneous containers: `.dsf`/`.dff`, raw AC-3, MPEG video, H.264, HEVC and Dirac/VC-2, MPEG program streams, PVA, NUT, VOC, CAF, IVF and Standard MIDI Files | LGPL-2.1-or-later |
| `demux-mxf` | MXF | LGPL-2.1-or-later |
| `demux-rm` | RealMedia (`.rm`, `.rmvb`, `.ra`) | LGPL-2.1-or-later |
| `demux-seek-core` | Seek helpers that the demuxers share | LGPL-2.1-or-later |

## Subtitles and captions

| Crate | Purpose | License |
|---|---|---|
| `subs-text` | Text subtitle demuxers and decoders | LGPL-2.1-or-later |
| `subs-render` | Text subtitle renderer, a safe-Rust port of libass | MIT AND ISC |
| `subs-bitmap` | Bitmap subtitles: PGS, DVB, DVD/VobSub, CVD/OGT | LGPL-2.1-or-later |
| `subs-cc` | ATSC A/53 closed captions: EIA-608 and CEA-708 | LGPL-2.1-or-later |

## Test and measurement tools

[Testing and benchmarks](testing.md) explains how to run these.

| Crate | Purpose | License |
|---|---|---|
| `e2e` | Headless corpus runner (`target/e2e/codecs.json`) | MIT |
| `deckard-bench` | PearTube vs Deckard and stock FFmpeg A/B harness (`ptdrive`, `ffdrive.c`, `run.sh`) | MIT |
| `perf` | Decoder speed audit | MIT |
| `refcheck` | Test helper that compares OxideAV output with FFmpeg output | MIT |
| `check-aac` | AAC tests against FFmpeg, libxaac and ISO references | MIT |
| `check-decoders` | Regression tests for the H.264, MP2, AC-3, Opus and ADPCM decoders | MIT |
| `check-h263` | Tests for the H.263 decoder fork | MIT |
| `check-mkv` | Tests for the Matroska demuxer fork | MIT |
| `check-mpeg4` | Tests for the MPEG-4 Part 2 decoder fork | MIT |
| `check-mpegts` | Tests for the MPEG-TS demuxer | MIT |
