# Dependencies and build profiles

## OxideAV pins

All 42 OxideAV crates are pinned by git revision in `[patch.crates-io]` in [`Cargo.toml`](../Cargo.toml): 33 forks under `ayooooo123/oxideav-*` and 9 upstream `OxideAV/oxideav-*` crates. `oxideav-mpeg4video` is the fork with the FFmpeg simple IDCT and the ecosystem-compat mode that the player enables for MPEG-4 Part 2.

```sh
python3 scripts/pin-oxideav.py /path/to/oxideav     # refresh [patch.crates-io] pins
python3 scripts/upstream-status.py [--merge]        # check fork divergence from upstream
```

- [`pin-oxideav.py`](../scripts/pin-oxideav.py) reads a local clone of the OxideAV workspace. A checkout in the forks folder, which the script sets in its `forks` variable, wins over that clone. Push the HEAD of a fork checkout before you pin it.
- [`upstream-status.py`](../scripts/upstream-status.py) needs `git` and a logged-in `gh`. `--merge` also makes trial merges in throwaway clones.
- [`NOTES-fork-mpeg4.md`](../NOTES-fork-mpeg4.md) is an old work note about the MPEG-4 Part 2 fork. The pin and the test counts in it are from that time.

## Release profile

Release builds use `lto = "fat"`, `codegen-units = 1`, and `strip = true`:

- `opt-level = 3`: hot decoders (`oxideav-h264`, `oxideav-h265`, `oxideav-av1`, `oxideav-vp9`, `oxideav-mpeg12video`, `oxideav-mpeg4video`, `codec-mlp`), `codec-dav1d`'s frame copy, and `perf`. dav1d itself is C, built by [`build-dav1d.sh`](../scripts/build-dav1d.sh) with meson's `release` build type.
- `opt-level = 2`: `oxideav-core`.
- `opt-level = "s"`: `oxideav-pixfmt`, `oxideav-mkv`, `oxideav-mp4`, and the workspace default, which applies to `e2e` and `check-*`.
- `opt-level = "z"`: all other workspace crates and external dependencies.

The speed measurements behind these levels are in [`opt-levels.md`](../crates/perf/results/opt-levels.md).

## Dev profile

Dev and test builds use `opt-level = 1` for the workspace and `opt-level = 3` for dependencies. Tests decode real samples, and unoptimized codecs make them very slow.
