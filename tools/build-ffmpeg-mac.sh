#!/bin/sh
# Build the same pinned LGPL FFmpeg revision used by Windows, with Apple hardware encoders.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
if [ -n "${UULAN_FFMPEG_DIR:-}" ]; then
    SDK=$(CDPATH= cd -- "$UULAN_FFMPEG_DIR" && pwd)
    printf '%s\n' "$SDK"
    exit 0
fi
ARCH=$(uname -m)
CACHE="$ROOT/local/ffmpeg-macos/$ARCH-945159fc5b"
SDK="$CACHE/sdk"
PATCH="$ROOT/tools/ffmpeg-videotoolbox.patch"
STAMP="945159fc5b-$(shasum -a 256 "$PATCH" | cut -d ' ' -f 1)"
mkdir -p "$CACHE"
ready() { [ -f "$SDK/.uulan-version" ] && [ "$(cat "$SDK/.uulan-version")" = "$STAMP" ]; }
# shlock recovers locks after interrupted builds. Keep its hard links on macOS's
# local filesystem, since the project itself may live on an exFAT volume.
LOCK="/tmp/uulan-ffmpeg-$(id -u)-$(printf '%s' "$CACHE" | shasum -a 256 | cut -d ' ' -f 1).lock"
while ! shlock -p $$ -f "$LOCK"; do
    if ready; then printf '%s\n' "$SDK"; exit 0; fi
    sleep 1
done
trap 'rm -f "$LOCK"' EXIT
trap 'exit 1' HUP INT TERM
if ! ready; then
    ARCHIVE="$CACHE/source.tar.gz"
    SHA=4424f394c4601d54f20978086a4c7e9f908af3e9ef9639f10a6933cc00cfaaa9
    if [ ! -f "$ARCHIVE" ]; then
        curl --fail --location --retry 3 --output "$ARCHIVE.tmp" \
            https://codeload.github.com/FFmpeg/FFmpeg/tar.gz/945159fc5b >&2
        mv "$ARCHIVE.tmp" "$ARCHIVE"
    fi
    printf '%s  %s\n' "$SHA" "$ARCHIVE" | shasum -a 256 --check >&2
    rm -rf "$CACHE/source" "$CACHE/build" "$SDK"
    mkdir -p "$CACHE/source" "$CACHE/build"
    tar -xzf "$ARCHIVE" --strip-components=1 -C "$CACHE/source"
    (cd "$CACHE/source" && patch -p1 < "$PATCH") >&2
    (
        cd "$CACHE/build"
        "$CACHE/source/configure" --prefix="$SDK" --arch="$ARCH" \
            --cc=clang --disable-everything --disable-autodetect \
            --disable-programs --disable-doc --disable-debug --disable-x86asm \
            --enable-shared --disable-static --install-name-dir=@rpath \
            --disable-avformat --disable-avdevice --disable-avfilter \
            --disable-swresample --disable-swscale --enable-videotoolbox \
            --enable-encoder=h264_videotoolbox,hevc_videotoolbox \
            --extra-cflags=-mmacosx-version-min=14.0 \
            --extra-ldflags=-mmacosx-version-min=14.0
        make -j "$(sysctl -n hw.logicalcpu)"
        make install
    ) >&2
    cp "$CACHE/source/COPYING.LGPLv2.1" "$SDK/FFmpeg-LICENSE.txt"
    printf '%s\n' "$STAMP" > "$SDK/.uulan-version"
fi
printf '%s\n' "$SDK"
