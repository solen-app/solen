#!/usr/bin/env bash
# 下载并编译精简 LGPL 2.1 FFmpeg 9.1 静态库（配置与 hs-m3u8 预编译发布包 ffmpeg-9.1-1 完全一致），
# 供没有预编译静态库的目标（如 aarch64-pc-windows-msvc）通过 FFMPEG_DIR 静态链接。
# 用法：build.sh [安装目录 [工作目录]]
set -euo pipefail

VERSION=9.1
SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433

ROOT=$(cd "$(dirname "$0")" && pwd)
PREFIX=${1:-$ROOT/dist}
WORK=${2:-$ROOT/build}
[[ "$PREFIX" == /* ]] || PREFIX=$PWD/$PREFIX
[[ "$WORK" == /* ]] || WORK=$PWD/$WORK
MARKER=.solen-ffmpeg
TARBALL=$WORK/ffmpeg-$VERSION.tar.xz
SRC=$WORK/ffmpeg-$VERSION

case "$(uname -s)" in
  MINGW* | MSYS*) PLATFORM=windows ;;
  Darwin) PLATFORM=macos ;;
  Linux) PLATFORM=linux ;;
  *) echo "不支持的平台: $(uname -s)" >&2; exit 1 ;;
esac

if [[ $PLATFORM == macos ]]; then
  export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-11.0}
fi

sha256_of() {
  if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

if [[ "$PREFIX" != "$ROOT/dist" && -e "$PREFIX" && ! -f "$PREFIX/$MARKER" ]]; then
  if [[ ! -d "$PREFIX" ]]; then
    echo "安装目录 $PREFIX 不是目录" >&2
    exit 1
  fi
  if [[ -n "$(find "$PREFIX" -mindepth 1 -maxdepth 1 -print -quit)" ]]; then
    echo "安装目录 $PREFIX 非空，且不是本脚本装的；换一个目录或先自行清空" >&2
    exit 1
  fi
fi

mkdir -p "$WORK"
if [[ ! -f "$TARBALL" ]] || [[ "$(sha256_of "$TARBALL")" != "$SHA256" ]]; then
  curl --fail --location --silent --show-error -o "$TARBALL.part" "https://ffmpeg.org/releases/ffmpeg-$VERSION.tar.xz"
  mv "$TARBALL.part" "$TARBALL"
fi
actual=$(sha256_of "$TARBALL")
if [[ "$actual" != "$SHA256" ]]; then
  echo "ffmpeg-$VERSION.tar.xz 的 SHA-256 不符：期望 $SHA256，实际 $actual" >&2
  exit 1
fi

rm -rf -- "${SRC:?}" "${PREFIX:?}"
tar -xJf "$TARBALL" -C "$WORK"

flags=(
  --prefix="$PREFIX"
  --enable-static --disable-shared --disable-programs --disable-doc --disable-autodetect --disable-network
  --disable-asm --enable-pic
  --disable-everything --disable-avdevice --disable-avfilter --disable-swscale --disable-swresample
  --enable-protocol=file
  --enable-demuxer=mpegts,mov,matroska,aac,ac3,eac3,mp3
  --enable-muxer=mp4,matroska
  --enable-parser=h264,hevc,vp9,av1,aac,ac3,mpegaudio,opus,flac,vorbis
  --enable-decoder=h264,hevc,aac,vp9
  --enable-bsf=aac_adtstoasc,extract_extradata
)
if [[ $PLATFORM == windows ]]; then
  win_arch=x86_64
  case "${VSCMD_ARG_TGT_ARCH:-${PROCESSOR_ARCHITECTURE:-$(uname -m)}}" in
    arm64 | ARM64 | aarch64) win_arch=aarch64 ;;
    x64 | AMD64 | x86_64) win_arch=x86_64 ;;
  esac
  # -MD：与 Rust MSVC 目标一致使用动态 C 运行库
  flags+=(--toolchain=msvc --target-os=win64 "--arch=$win_arch" --extra-cflags=-MD)
fi

cd "$SRC"
./configure "${flags[@]}" | tee "$WORK/configure.log"
if ! grep -q '^License: LGPL version 2.1 or later' "$WORK/configure.log"; then
  echo "FFmpeg 配置出的许可证不是 LGPL 2.1+，见 $WORK/configure.log" >&2
  exit 1
fi

jobs=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN)
make -j"$jobs"
make install

if [[ $PLATFORM == windows ]]; then
  libs=(avformat.lib avcodec.lib avutil.lib)
else
  libs=(libavformat.a libavcodec.a libavutil.a)
fi
for lib in "${libs[@]}"; do
  if [[ ! -f "$PREFIX/lib/$lib" ]]; then
    echo "安装目录缺少 $PREFIX/lib/$lib" >&2
    exit 1
  fi
done

{ printf './configure'; printf ' %q' "${flags[@]}"; printf '\n'; } > "$PREFIX/configure.txt"
cp "$ROOT/build.sh" "$PREFIX/$MARKER"
echo "FFmpeg $VERSION 已安装到 $PREFIX"
