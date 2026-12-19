#!/usr/bin/env bash
# PearTube player vs Deckard's FFmpeg fork (and stock FFmpeg 9.1), software
# decode on the same files and machine. One command rebuilds every side,
# makes the fixtures, runs the A/B and writes WORK/scoreboard.md:
#
#   crates/deckard-bench/run.sh [all|deps|ffmpeg|pt|fixtures|bench|size|report]...
#
# Linux x86_64 (Debian/Ubuntu; `deps` uses sudo apt-get).
#   WORK              work tree (default ~/build/pt-scoreboard)
#   N                 runs per side per case (default 3)
#   JOBS              build jobs (default 3)
#   RUN               prefix for the heavy steps, e.g. a lock wrapper
#   ONLY              regex of case ids for `bench`
#   PT_FFMPEG=1       opt in to stock libavcodec in the Linux player; use a separate WORK
#   CORPUS_DIR        holds av1_opus.mkv / hevc10_eac3.mkv from corpus/generate.sh
#   ANDROID_NDK_HOME  adds the android-arm64 size rows
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
WORK=${WORK:-$HOME/build/pt-scoreboard}
N=${N:-3}
JOBS=${JOBS:-3}
RUN=${RUN:-}
CORPUS_DIR=${CORPUS_DIR:-$HOME/projects/peartube-media-corpus}

# Deckard's fork (deckard/9.1), the upstream branch it tracks, and the dav1d
# it builds (12da134 = 1.5.5; Deckard applies its patches/dav1d on top).
DECKARD_REPO=https://github.com/timsoret/deckard-ffmpeg
DECKARD_REV=b4e16f13e07f59315dacf835a81863d07397c770
FFMPEG_REPO=https://github.com/FFmpeg/FFmpeg
FFMPEG_REV=7b146437302f8fa39c94e26a088cc1b9ca0483fc
DAV1D_REPO=https://code.videolan.org/videolan/dav1d.git
DAV1D_REV=12da134

JELLYFIN=https://repo.jellyfin.org/test-videos
MEDIA=(
  "SDR/HEVC%208bit/Test%20Jellyfin%204K%20HEVC%208bit%2040M.mp4 jf_4k_hevc_8bit_40m.mp4"
  "HDR/HDR10/HEVC/Test%20Jellyfin%204K%20HEVC%20HDR10%2040M.mp4 jf_4k_hevc_hdr10_40m.mp4"
  "HDR/HDR10/AV1/Test%20Jellyfin%204K%20AV1%20HDR10%2040M.mp4 jf_4k_av1_hdr10_40m.mp4"
)

# Deckard's shipping "Core" decode set, minus Windows hardware, libdav2d,
# the hardware-only native av1 decoder, and avfilter; http/tcp so both
# players read the same throttled server.
FF_FLAGS=(
  --enable-shared --disable-static --disable-debug --disable-doc --disable-programs
  --disable-avdevice --disable-avfilter --disable-everything --enable-lto
  --enable-network --enable-protocol=file,pipe,http,tcp
  --enable-zlib --enable-libdav1d
  --enable-decoder=h264,hevc,vp8,vp9,libdav1d,prores,dnxhd,mjpeg,mpeg4,mpeg2video,vc1,wmv3,flv,vp6,vp6f,vp6a,flashsv,flashsv2,gif,apng,png,exr,dpx,tiff,targa,webp,bmp,ppm,rawvideo,v210,ffv1,cfhd,utvideo,jpeg2000,aac,aac_latm,mp3,mp2,opus,vorbis,flac,alac,ac3,eac3,dca,truehd,mlp,nellymoser,adpcm_swf,pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_s32be,pcm_f32le,pcm_f32be,pcm_f64le,pcm_u8,subrip,srt,ass,ssa,webvtt,movtext,dvdsub,pgssub,text
  --enable-demuxer=mov,matroska,avi,flv,mpegts,mpegps,mxf,ogg,wav,flac,mp3,aac,aiff,gif,image2,image2pipe,rawvideo,srt,ass,webvtt,apng,webp_pipe,png_pipe,exr_pipe,dpx_pipe,tiff_pipe,jpeg_pipe,bmp_pipe,ppm_pipe,image_j2k_pipe,concat,ivf
  --enable-parser=h264,hevc,vp8,vp9,av1,mpeg4video,mpegvideo,vc1,aac,aac_latm,mpegaudio,opus,vorbis,flac,ac3,dca,mjpeg,png,webp,bmp,gif,jpeg2000
  --enable-bsf=h264_mp4toannexb,hevc_mp4toannexb,aac_adtstoasc,av1_frame_split,av1_frame_merge,extract_extradata
)
FF_LIBS="avformat avcodec avutil swscale swresample"

heavy() { $RUN "$@"; }

fetch() { # dir repo rev
  [ -d "$1/.git" ] && return
  git init -q "$1"
  git -C "$1" fetch -q --depth 1 "$2" "$3" 2>/dev/null || git -C "$1" fetch -q "$2"
  git -C "$1" checkout -q "$3" 2>/dev/null || git -C "$1" checkout -q FETCH_HEAD
}

step_deps() {
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y \
    build-essential nasm meson ninja-build pkg-config zlib1g-dev ffmpeg python3 curl git
}

build_dav1d() { # src prefix [meson args...]
  local src=$1 prefix=$2; shift 2
  [ -f "$prefix/lib/libdav1d.a" ] && return
  rm -rf "$src/build"
  meson setup "$src/build" "$src" --buildtype=release --prefix="$prefix" --libdir=lib \
    -Ddefault_library=static -Db_staticpic=true -Denable_tools=false -Denable_tests=false \
    -Denable_examples=false "$@"
  heavy ninja -C "$src/build" -j "$JOBS" install
}

build_ffmpeg() { # src build prefix dav1d-prefix [configure args...]
  local src=$1 build=$2 prefix=$3 dav1d=$4; shift 4
  [ -f "$prefix/lib/libavcodec.so" ] && return
  rm -rf "$build" && mkdir -p "$build"
  (cd "$build" && PKG_CONFIG_LIBDIR="$dav1d/lib/pkgconfig" "$src/configure" --prefix="$prefix" \
    --pkg-config-flags=--static "${FF_FLAGS[@]}" "$@" > configure.log)
  heavy make -C "$build" -j "$JOBS" install > "$build/make.log"
}

step_ffmpeg() {
  mkdir -p "$WORK/src" "$WORK/bin"
  fetch "$WORK/src/dav1d" "$DAV1D_REPO" "$DAV1D_REV"
  fetch "$WORK/src/ffmpeg" "$FFMPEG_REPO" "$FFMPEG_REV"
  fetch "$WORK/src/deckard" "$DECKARD_REPO" "$DECKARD_REV"
  if [ ! -d "$WORK/src/dav1d-deckard" ]; then
    cp -r "$WORK/src/dav1d" "$WORK/src/dav1d-deckard"
    for p in "$WORK/src/deckard/patches/dav1d/"*.patch; do git -C "$WORK/src/dav1d-deckard" apply "$p"; done
  fi
  build_dav1d "$WORK/src/dav1d" "$WORK/dav1d-stock"
  build_dav1d "$WORK/src/dav1d-deckard" "$WORK/dav1d-deckard"
  build_ffmpeg "$WORK/src/ffmpeg" "$WORK/obj/stock" "$WORK/stock" "$WORK/dav1d-stock"
  build_ffmpeg "$WORK/src/deckard" "$WORK/obj/deckard" "$WORK/deckard" "$WORK/dav1d-deckard"
  for side in stock deckard; do
    cc -O2 -o "$WORK/bin/ffdrive-$side" "$HERE/ffdrive.c" -I"$WORK/$side/include" -L"$WORK/$side/lib" \
      -lavformat -lavcodec -lavutil -lm -Wl,--disable-new-dtags,-rpath,"$WORK/$side/lib"
  done
}

step_pt() {
  mkdir -p "$WORK/bin"
  local features=()
  if [ "${PT_FFMPEG:-0}" = 1 ]; then features=(--features ffmpeg); fi
  (cd "$REPO" && CARGO_TARGET_DIR="$WORK/pt-target" CARGO_BUILD_JOBS="$JOBS" FFMPEG_DIR="$WORK/stock" \
    heavy cargo build --release --locked -p deckard-bench "${features[@]}")
  cp "$WORK/pt-target/release/ptdrive" "$WORK/pt-target/release/libpt_engine.so" "$WORK/bin/"
}

encode() { # out args...
  local out=$WORK/fixtures/$1; shift
  [ -s "$out" ] && return
  heavy ffmpeg -nostdin -v error -y "$@" "$out.tmp.${out##*.}" && mv "$out.tmp.${out##*.}" "$out"
}

step_fixtures() {
  mkdir -p "$WORK/media" "$WORK/fixtures"
  for m in "${MEDIA[@]}"; do
    set -- $m
    [ -s "$WORK/media/$2" ] || curl -fsSL --retry 3 -o "$WORK/media/$2" "$JELLYFIN/$1"
  done
  # Deckard CI's own exact-seek file, as published.
  ln -sf "$WORK/media/jf_4k_av1_hdr10_40m.mp4" "$WORK/fixtures/jf_4k_av1_hdr10_40m.mp4"
  for f in av1_opus.mkv hevc10_eac3.mkv; do
    [ -f "$CORPUS_DIR/$f" ] && cp "$CORPUS_DIR/$f" "$WORK/fixtures/"
  done
  # 10 s of real footage, a keyframe every 240 frames, no scene-cut keyframes.
  local depth src pix res scale
  for depth in 8 10; do
    if [ $depth = 8 ]; then src=jf_4k_hevc_8bit_40m.mp4 pix=yuv420p; else src=jf_4k_hevc_hdr10_40m.mp4 pix=yuv420p10le; fi
    for res in 1080p 4k; do
      if [ $res = 1080p ]; then scale=(-vf scale=1920:-2:flags=bicubic); else scale=(); fi
      local in=(-i "$WORK/media/$src" -t 10 -map 0:v:0 -an -sn "${scale[@]}" -pix_fmt $pix)
      encode "h264_${res}${depth}.mkv" "${in[@]}" -c:v libx264 -preset fast -crf 20 \
        -x264-params keyint=240:min-keyint=240:scenecut=0
      encode "hevc_${res}${depth}.mkv" "${in[@]}" -c:v libx265 -preset fast -crf 22 \
        -x265-params keyint=240:min-keyint=240:scenecut=0:log-level=error
      encode "av1_${res}${depth}.mkv" "${in[@]}" -c:v libsvtav1 -preset 8 -crf 32 -g 240 \
        -svtav1-params scd=0
    done
  done
  # Progressive MP4 with the index at the end (no faststart).
  for f in h264_1080p8 hevc_4k10 av1_4k10; do
    encode "$f.mp4" -i "$WORK/fixtures/$f.mkv" -c copy
  done
}

step_bench() {
  heavy python3 "$HERE/bench.py" "$WORK" --n "$N" ${ONLY:+--only "$ONLY"}
}

stripped() { # strip-tool file... -> total stripped bytes
  local strip=$1 total=0 f; shift
  mkdir -p "$WORK/size"
  for f in "$@"; do
    cp -L "$f" "$WORK/size/x" && "$strip" --strip-all "$WORK/size/x"
    total=$((total + $(stat -c %s "$WORK/size/x")))
  done
  echo $total
}

ff_libs() { # prefix (stripped() copies through the symlinks)
  local l
  for l in $FF_LIBS; do echo "$1/lib/lib$l.so"; done
}

step_size() {
  local pt dk st rows
  local libs=("$WORK/bin/libpt_engine.so")
  if [ "${PT_FFMPEG:-0}" = 1 ]; then
    # Include the actual runtime dependency closure (dav1d is static in libavcodec).
    local linked
    linked=$(LD_LIBRARY_PATH="$WORK/stock/lib" ldd "${libs[0]}")
    [[ "$linked" == *libavcodec.so* && "$linked" != *"not found"* ]] || return 1
    while read -r lib; do libs+=("$lib"); done < <(
      awk '$1 ~ /^lib(av|sw)/ && $2 == "=>" {print $3}' <<< "$linked")
  fi
  pt=$(stripped strip "${libs[@]}")
  dk=$(stripped strip $(ff_libs "$WORK/deckard"))
  st=$(stripped strip $(ff_libs "$WORK/stock"))
  rows="\"linux-x86_64\": {\"pt\": $pt, \"deckard\": $dk, \"stock\": $st}"
  if [ -n "${ANDROID_NDK_HOME:-}" ] && [ "${PT_FFMPEG:-0}" != 1 ]; then
    local tc=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin
    local cc=$tc/aarch64-linux-android29-clang
    local cargo_env=(CARGO_TARGET_DIR="$WORK/pt-target" CARGO_BUILD_JOBS="$JOBS"
      CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$cc" CC_aarch64_linux_android="$cc"
      CXX_aarch64_linux_android="$cc++" AR_aarch64_linux_android="$tc/llvm-ar")
    local feat out
    for feat in full android; do
      out=$WORK/bin/libpt_engine-android-$feat.so
      if [ ! -f "$out" ]; then
        (cd "$REPO" && heavy env "${cargo_env[@]}" cargo build --release --locked -p deckard-bench --lib \
          --target aarch64-linux-android --no-default-features --features "$feat")
        cp "$WORK/pt-target/aarch64-linux-android/release/libpt_engine.so" "$out"
      fi
    done
    cat > "$WORK/android-cross.txt" <<EOF
[binaries]
c = '$cc'
ar = '$tc/llvm-ar'
strip = '$tc/llvm-strip'
[host_machine]
system = 'android'
cpu_family = 'aarch64'
cpu = 'armv8-a'
endian = 'little'
EOF
    build_dav1d "$WORK/src/dav1d-deckard" "$WORK/dav1d-deckard-android" --cross-file "$WORK/android-cross.txt"
    build_ffmpeg "$WORK/src/deckard" "$WORK/obj/deckard-android" "$WORK/deckard-android" "$WORK/dav1d-deckard-android" \
      --enable-cross-compile --target-os=android --arch=aarch64 --cpu=armv8-a --cc="$cc" --cxx="$cc++" \
      --nm="$tc/llvm-nm" --ar="$tc/llvm-ar" --ranlib="$tc/llvm-ranlib" --strip="$tc/llvm-strip"
    local strip_a=$tc/llvm-strip ptf pta dka
    ptf=$(stripped "$strip_a" "$WORK/bin/libpt_engine-android-full.so")
    pta=$(stripped "$strip_a" "$WORK/bin/libpt_engine-android-android.so")
    dka=$(stripped "$strip_a" $(ff_libs "$WORK/deckard-android"))
    rows="$rows, \"android-arm64\": {\"pt\": $ptf, \"deckard\": $dka},
      \"android-arm64, app's Android set\": {\"pt\": $pta, \"deckard\": $dka, \"note\": \"PearTube without software AV1/HEVC (MediaCodec); FFmpeg keeps dav1d + hevc\"}"
  fi
  echo "{$rows}" > "$WORK/size.json"
  cat "$WORK/size.json"
}

step_report() {
  python3 "$HERE/bench.py" "$WORK" --report-only
}

[ $# -eq 0 ] && set -- all
for s in "$@"; do
  if [ "$s" = all ]; then
    step_deps; step_ffmpeg; step_pt; step_fixtures; step_bench; step_size; step_report
  else
    "step_$s"
  fi
done
