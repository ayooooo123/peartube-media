# peartube-media

Rust playback engine for the PearTube apps. Start with [README.md](README.md).

## Checks

- `cargo check -p codecs --tests`, then `cargo test -p <crate>` for each crate that you change.
- `cargo check -p codecs --no-default-features --features android --tests --target aarch64-linux-android`: the Android app uses this smaller codec set.
- `ast-grep test -c sgconfig.audit.yml` and `python3 -B -m unittest scripts/ci/test_audit_gates.py`: audit gate self-tests.

## CI runs few tests

- [`ci.yml`](.github/workflows/ci.yml) runs the `player` library tests by name filter, plus the `android_clock` and `android_hdr` test files and the `codec-apple-audio` library tests. All other tests are skipped, including `source::tests::http_length_probe_*`, `http_end_query_*`, `local_file_*` and `android_paused_frame`.
- A new test runs in CI only if its name matches a filter. A filter that matches nothing still passes.
- CI never runs the other codec crates' tests, `check-*`, `e2e` or `perf`. Green CI does not prove that decoding works.

## Benchmarks

- `cargo run --release -p perf -- --out target/perf/perf.json --filter <name>`; `--list` shows the inputs.
- `cargo run --release -p e2e -- --filter <name>` compares playback with FFmpeg.

## Fixtures

- [`corpus/manifest.toml`](corpus/manifest.toml) names the samples and compare rules, and [`corpus/yardstick.toml`](corpus/yardstick.toml) the target formats. [docs/testing.md](docs/testing.md) lists the folder variables.
- Tests that need real video use files that the developer already has, passed in as a folder. Never download samples. Never write a real film or music title in code, file names, docs or commits.
- A missing sample must fail the test, not skip it.

## Traps

- In `crates/codecs`, the first registered decoder wins, but the last registered container wins.
- `scripts/pin-oxideav.py` writes the `[patch.crates-io]` block. Do not edit it by hand: see [docs/dependencies.md](docs/dependencies.md).
- Each commit needs a `Model:` trailer, and the PR body a `Lead-model:` line.
