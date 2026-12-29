# Using the player

`crates/player` plays one input through one backend. The [README](../README.md) has the shortest example. This page has the full one.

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

`suspend` pauses playback and suspends the source and the backend. `resume` starts them again and plays. `resume_paused` starts them again and stays paused.

## Inputs

Inputs come primarily from host-provided [`ByteSource`](../crates/player/src/source.rs) streams (such as PearTube's multiplexed HRPC / `bare-rpc` IPC media sessions, with no loopback HTTP server), plus local files and HTTP (`http://`, or `https://` with the `https` feature) for URL and live relay streams.

## The `ByteSource` contract

Implement `ByteSource` (`size() -> Option<u64>`, `read_at(offset, buf)`, `cancel()`, optional `extension_hint()`) and pass it to `Player::open_source`.

- `size() == Some(_)` enables random-access seeking. `None` streams unbounded or live input.
- `read_at` returning `Ok(0)` before `size()` ends the stream there until the next seek. A seek asks again, so a source still receiving bytes is read on once it has them.
- `read_at` calls come one at a time from one thread. Return `true` from `concurrent_reads()` only if `read_at` returns the right bytes when several calls at different offsets run at once, and `cancel()` unblocks all of them. The player then keeps up to four requests in flight, which saves round trips on a high-latency link.
- `Player` registers its `SourceMonitor` before it starts the pipeline thread. `Drop` can therefore call `ByteSource::cancel()` immediately, which unblocks in-flight IPC reads and lets the read-ahead workers join cleanly.

## Native views

- **Apple:** Attach `AppleBackend` to an `NSView` or `UIView`. On macOS, `AppleWindowSlot::open` gives a view below the host content layer.
- **Android:** Register surfaces through `player::android::SurfaceRegistry` and pass the bindings to `AndroidBackend::set_video_surface` and `set_subtitle_surface`.

## Cargo features

On `player`:

- Default builds support `ByteSource`, local paths, `file://` and plain `http://`. They leave out `rustls` and `ring` to save binary size.
- `https` enables `oxideav-http/tls` for `https://` URLs.
- `probe` enables the Android NDK probe examples (`android_probe`, `android_sync`).
- `dav1d` (off, no app enables it) decodes AV1 in software on macOS and iOS with stock dav1d 1.5.5, a C library with hand-written assembly, instead of oxideav-av1. VideoToolbox's hardware decoder stays first, oxideav-av1 takes over when dav1d fails to open or to decode, and other targets ignore the feature. Build the library for the target first: `eval "$(scripts/build-dav1d.sh <target> <prefix>)"`. `player::apple::dav1d::set_settings` sets dav1d's threads and frame delay; on iOS the frame delay defaults to 2 to bound memory. Ship dav1d's notice, [`LICENSE-dav1d`](../crates/codec-dav1d/LICENSE-dav1d) (BSD-2-Clause), with any build that turns it on.

On `codecs`:

- `full` (default) has every decoder and container.
- `android` has a smaller set. Use it with `--no-default-features`.
