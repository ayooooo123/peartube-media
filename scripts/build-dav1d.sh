#!/usr/bin/env bash
# Builds stock dav1d 1.5.5 (static, release, assembly on) for one Rust target
# and prints the environment under which `--features codecs/dav1d` links it:
# dav1d-sys finds it through pkg-config.
#
#   eval "$(scripts/build-dav1d.sh <rust-target> <prefix>)"
#   cargo build --release --target <rust-target> -p <crate> --features codecs/dav1d
#
# Needs git, meson and ninja; nasm on x86 hosts and targets; ANDROID_NDK_HOME
# for Android; Xcode for iOS. JOBS limits ninja's parallel jobs.
set -euo pipefail

TAG=1.5.5
COMMIT=6c7bee685677fd997a431302be4fea8ea4017606
REPO=https://code.videolan.org/videolan/dav1d.git

target=${1:?usage: build-dav1d.sh <rust-target> <prefix>}
mkdir -p "${2:?usage: build-dav1d.sh <rust-target> <prefix>}"
prefix=$(cd "$2" && pwd)
src="$prefix/src"

if [ ! -d "$src/.git" ]; then
  git clone -q --depth 1 --branch "$TAG" "$REPO" "$src" >&2
fi
if [ "$(git -C "$src" rev-parse HEAD)" != "$COMMIT" ]; then
  echo "build-dav1d: $src is not dav1d $TAG ($COMMIT)" >&2
  exit 1
fi

cross=()
case "$target" in
  "$(rustc -vV | sed -n 's/^host: //p')") ;;
  aarch64-linux-android) cross=(--cross-file "$src/package/crossfiles/aarch64-android.meson") ;;
  armv7-linux-androideabi) cross=(--cross-file "$src/package/crossfiles/arm-android.meson") ;;
  x86_64-linux-android) cross=(--cross-file "$src/package/crossfiles/x86_64-android.meson") ;;
  aarch64-apple-ios) cross=(--cross-file "$src/package/crossfiles/arm64-iPhoneOS.meson") ;;
  *)
    echo "build-dav1d: no meson cross file for $target" >&2
    exit 1
    ;;
esac
case "$target" in
  *-android*)
    ndk_bin=("${ANDROID_NDK_HOME:?build-dav1d: set ANDROID_NDK_HOME}"/toolchains/llvm/prebuilt/*/bin)
    export PATH="${ndk_bin[0]}:$PATH"
    ;;
esac

rm -rf "$prefix/build"
meson setup "$prefix/build" "$src" "${cross[@]}" --prefix "$prefix" --libdir lib \
  --buildtype release --default-library static -Denable_tools=false -Denable_tests=false >&2
ninja -C "$prefix/build" ${JOBS:+-j "$JOBS"} >&2
meson install -C "$prefix/build" >&2

t=${target//-/_}
cat <<EOF
export PKG_CONFIG_PATH_$t="$prefix/lib/pkgconfig"
export PKG_CONFIG_ALLOW_CROSS_$t=1
export SYSTEM_DEPS_DAV1D_LINK=static
EOF
