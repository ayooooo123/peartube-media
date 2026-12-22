# peartube-media

peartube-media is the Rust media playback engine for PearTube on Android, macOS and iOS. It is for developers who work on the PearTube apps, or who want to play a file, an HTTP URL or their own byte stream from Rust.

It replaces libVLC. Demuxing and decoding use [OxideAV](https://github.com/OxideAV) and the Rust decoders and subtitle engines in this workspace. Output goes to `MediaCodec` and AAudio on Android, and to `VideoToolbox`, `AVSampleBufferDisplayLayer` and CoreAudio on Apple.

## Quickstart

You need **Rust 1.95 or later** (edition 2024) and network access for the pinned git dependencies. CI runs these three checks on Linux, and they need no media files:

```sh
git clone https://github.com/ayooooo123/peartube-media.git
cd peartube-media
cargo check -p codecs --tests
cargo test -p player --lib -- suspend_scope
cargo test -p player --test android_hdr
```

On macOS, this plays a local file through the Apple backend:

```sh
CARGO_TARGET_DIR="$PWD/target" sh crates/player/examples/apple_play.sh /path/to/clip.mkv
```

To play a file or a URL from code:

```rust
use std::sync::Arc;
use player::{Event, Headless, Player, PlayerOptions};

let player = Player::open(
    "/path/to/clip.mkv", // or a file:// or http:// URL
    Headless::new(),     // or AppleBackend::new() / AndroidBackend::new()
    Arc::new(codecs::context()),
    PlayerOptions::default(),
    |event| {
        if let Event::Error(msg) = event {
            eprintln!("playback error: {msg}");
        }
    },
);
player.play();
let final_state = player.wait();
```

A host app can pass its own byte source to `Player::open_source` instead. See [Using the player](docs/usage.md).

## What it plays

The workspace targets every format on VLC's published feature list plus modern web and disc codecs (HEVC, VP8, VP9, AV1, Opus, WebVTT, PGS). [`corpus/yardstick.toml`](corpus/yardstick.toml) lists the **127 targets**: 33 video, 49 audio, 19 subtitle and 26 container formats. Standalone DSD (`.dsf`/`.dff`), CUE and Matroska chapters, tracker modules and General MIDI come on top.

Input is a [`ByteSource`](crates/player/src/source.rs) from the host app, a local file, or HTTP. `https://` needs the `https` feature. Optical discs, tuners, capture devices and other network protocols are out of scope.

## How it fits together

```text
ByteSource / file / HTTP -> read-ahead -> demuxer -> decoders -> backend
                            (player)      (codecs registry)      (Android, Apple, Headless)
```

- `crates/player` is the engine: sources, sync, seeking, tracks, HDR, passthrough and the platform backends.
- `crates/codecs` puts every container and decoder in one registry. The decoders of this workspace come before those of OxideAV.
- `crates/codec-*`, `crates/demux-*` and `crates/subs-*` hold the decoders, demuxers and subtitle engines that this workspace adds.
- `crates/check-*`, `crates/e2e`, `crates/perf` and `crates/refcheck` test the result against FFmpeg and other references.

Video uses a hardware decoder first and falls back to software. The `Auto` audio mode never drops DTS-HD to its lossy core. Library code outside the platform backends and the clock helpers forbids `unsafe`.

## Documentation

| Page | Use it to |
|---|---|
| [Using the player](docs/usage.md) | Open sources, attach native views, choose Cargo features |
| [Architecture](docs/architecture.md) | Understand streaming, sync, HDR, audio routing, subtitles and safety |
| [Crates](docs/crates.md) | Find each of the 50 workspace crates and its license |
| [Testing and benchmarks](docs/testing.md) | Run the test suites, the corpus runner and the speed audit |
| [Dependencies and build profiles](docs/dependencies.md) | Update the OxideAV pins or change optimization levels |
| [AGENTS.md](AGENTS.md) | Get the rules for coding agents |

## Contributing

Open a pull request against `main` and fill in the [template](.github/PULL_REQUEST_TEMPLATE.md). Every commit needs a `Model: <name>` trailer (`human` is a valid name), and the pull request needs a `Lead-model:` line. CI runs only part of the tests, so run the tests of the crates that you change: see [Testing and benchmarks](docs/testing.md).

Tests that need real video read files that you already have, from a folder that you pass in. Do not commit media files or the titles of real films or music.

## License

The default license is [MIT](LICENSE). Crates that port code from other projects keep the license of that code: most decoders and all demuxers are LGPL-2.1-or-later, `codec-tracker` is BSD-3-Clause, and `subs-render` is MIT AND ISC. [Crates](docs/crates.md) lists the license of each crate.
