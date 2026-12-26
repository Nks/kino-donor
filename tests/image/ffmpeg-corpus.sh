#!/bin/sh
# Build-time corpus test for the minimal static ffmpeg/ffprobe built by the
# "ffmpeg" stage. Generates a corpus with Alpine's full ffmpeg, then probes
# and extracts with the binaries under test, feeding every file on stdin
# through the fd: protocol (-fd 0 -i fd: -protocol_whitelist fd), exactly
# as src/media/sandbox.rs does. Exits non-zero on the first failed assertion.
set -eu

KINO_FFMPEG="${KINO_FFMPEG:-/opt/kino/ffmpeg}"
KINO_FFPROBE="${KINO_FFPROBE:-/opt/kino/ffprobe}"
GEN_FFMPEG="${GEN_FFMPEG:-ffmpeg}"
GEN_FFPROBE="${GEN_FFPROBE:-ffprobe}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT INT TERM
cd "$WORK"

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# --- 0. the binaries under test: static, minimal, LGPL, no network ---

"$KINO_FFMPEG" -hide_banner -version > ffmpeg-version.txt
grep -q -- '--disable-everything' ffmpeg-version.txt || fail "ffmpeg not built with --disable-everything"
grep -q -- '--disable-network' ffmpeg-version.txt || fail "ffmpeg not built with --disable-network"
grep -q -- '--disable-autodetect' ffmpeg-version.txt || fail "ffmpeg not built with --disable-autodetect"
grep -q -- '--enable-static' ffmpeg-version.txt || fail "ffmpeg not built --enable-static"
grep -q -- '--enable-zlib' ffmpeg-version.txt || fail "ffmpeg not built with --enable-zlib"
if grep -qE -- '--enable-(gpl|nonfree)' ffmpeg-version.txt; then fail "GPL or nonfree enabled"; fi
if grep -q 'libx26\|libvpx' ffmpeg-version.txt; then fail "external encoder library present"; fi
grep -q -- '--disable-gpl' ffmpeg-version.txt || fail "ffmpeg not built --disable-gpl"
grep -q -- '--disable-nonfree' ffmpeg-version.txt || fail "ffmpeg not built --disable-nonfree"

# --- helpers ---

# Probe $1 (JSON, -show_format -show_streams) with stdin redirected from the
# file, so fd 0 is a seekable regular file.
probe_json() {
  "$KINO_FFPROBE" -v error -protocol_whitelist fd -fd 0 -i fd: \
    -show_format -show_streams -of json < "$1"
}

# Format duration of $1 as a plain number, probed the same way.
duration_of() {
  "$KINO_FFPROBE" -v error -protocol_whitelist fd -fd 0 -i fd: \
    -show_entries format=duration -of default=noprint_wrappers=1:nokey=1 < "$1"
}

expect_json() { # $1 file, $2 fixed string that must appear in the JSON
  probe_json "$1" | grep -qF "$2" || fail "$1 JSON missing: $2"
}

expect_tag() { # $1 file, $2 tag key, $3 tag value
  expect_json "$1" "\"$2\": \"$3\""
}

check_probe() { # $1 file, $2 codec_name pattern; width, height, duration, codec
  expect_json "$1" '"width": 320'
  expect_json "$1" '"height": 240'
  expect_json "$1" "$2"
  d="$(duration_of "$1")"
  awk -v d="$d" 'BEGIN { exit !(d > 1.8 && d < 2.2) }' \
    || fail "duration of $1 is $d, expected ~2.0"
}

extract_check() { # $1 file, $2 stream spec, $3 marker text, $4 output file
  timeout 30 "$KINO_FFMPEG" -v error -protocol_whitelist fd,file -fd 0 -i fd: \
    -map "$2" -f srt -y "$4" < "$1"
  grep -qF "$3" "$4" || fail "extracted $4 is missing marker $3"
}

# --- 1. generate the corpus with Alpine's full ffmpeg ---

mkdir -p corpus

cat > subs.srt <<'EOF'
1
00:00:00,000 --> 00:00:01,500
CORPUS-SRT-MARKER

2
00:00:01,500 --> 00:00:02,000
CORPUS-SRT-SECOND

EOF

cat > subs.ass <<'EOF'
[Script Info]
Title: corpus-ass
ScriptType: v4.00+
PlayResX: 320
PlayResY: 240

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,16,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.50,Default,,0,0,0,,CORPUS-ASS-MARKER
Dialogue: 0,0:00:01.50,0:00:02.00,Default,,0,0,0,,CORPUS-ASS-SECOND

EOF

cat > subs.vtt <<'EOF'
WEBVTT

00:00.000 --> 00:01.500
CORPUS-VTT-MARKER

00:01.500 --> 00:02.000
CORPUS-VTT-SECOND

EOF

# mkv: h264 + srt + ass
"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -i subs.srt -i subs.ass \
  -map 0:v -map 1:a -map 2 -map 3 \
  -c:v libx264 -c:a aac -c:s:0 srt -c:s:1 ass \
  -metadata title=corpus-h264 corpus/h264.mkv

# mkv: hevc + srt, subtitle track zlib-compressed by mkvmerge
"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -i subs.srt \
  -map 0:v -map 1 -c:v libx265 -c:s srt \
  -metadata title=corpus-hevc corpus/hevc-plain.mkv
mkvmerge -q -o corpus/hevc-zlib.mkv --compression 1:zlib corpus/hevc-plain.mkv
mkvinfo corpus/hevc-zlib.mkv | grep -q 'Content compression' \
  || fail "mkvmerge did not compress the subtitle track"

# mp4: h264 + mov_text, no +faststart, so moov sits at the end (the hard
# case for a seekable fd: input)
"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -i subs.srt \
  -map 0:v -map 1:a -map 2 -c:v libx264 -c:a aac -c:s mov_text \
  -metadata title=corpus-movtext corpus/movtext.mp4
tail -c 8192 corpus/movtext.mp4 > movtext-tail.bin
grep -a -q 'moov' movtext-tail.bin || fail "movtext.mp4 does not have moov at the end"

# webm: vp9 + webvtt
"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -i subs.vtt \
  -map 0:v -map 1 -c:v libvpx-vp9 -c:s webvtt \
  -metadata title=corpus-vp9 corpus/vp9.webm

# avi: mpeg4
"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -map 0:v -map 1:a -c:v mpeg4 -c:a pcm_s16le \
  -metadata title=corpus-mpeg4 corpus/mpeg4.avi

# ts: h264
"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -map 0:v -map 1:a -c:v libx264 -c:a aac \
  -metadata title=corpus-h264-ts corpus/h264.ts

# truncated mkv: must fail to probe, not hang
head -c 1024 corpus/h264.mkv > corpus/truncated.mkv

# --- 2. probe every file with our ffprobe, stdin through fd: ---

check_probe corpus/h264.mkv '"codec_name": "h264"'
expect_tag corpus/h264.mkv title corpus-h264
expect_json corpus/h264.mkv '"codec_name": "subrip"'
expect_json corpus/h264.mkv '"codec_name": "ass"'

check_probe corpus/hevc-zlib.mkv '"codec_name": "hevc"'
expect_tag corpus/hevc-zlib.mkv title corpus-hevc
expect_json corpus/hevc-zlib.mkv '"codec_name": "subrip"'

check_probe corpus/movtext.mp4 '"codec_name": "h264"'
expect_tag corpus/movtext.mp4 title corpus-movtext
expect_json corpus/movtext.mp4 '"codec_name": "mov_text"'

check_probe corpus/vp9.webm '"codec_name": "vp9"'
expect_tag corpus/vp9.webm title corpus-vp9
expect_json corpus/vp9.webm '"codec_name": "webvtt"'

check_probe corpus/mpeg4.avi '"codec_name": "mpeg4"'
check_probe corpus/h264.ts '"codec_name": "h264"'

# --- 3. extract every text track with our ffmpeg, stdin through fd: ---

extract_check corpus/h264.mkv 0:s:0 CORPUS-SRT-MARKER out-h264-srt.srt
extract_check corpus/h264.mkv 0:s:1 CORPUS-ASS-MARKER out-h264-ass.srt
extract_check corpus/hevc-zlib.mkv 0:s:0 CORPUS-SRT-MARKER out-hevc.srt
extract_check corpus/movtext.mp4 0:s:0 CORPUS-SRT-MARKER out-movtext.srt
extract_check corpus/vp9.webm 0:s:0 CORPUS-VTT-MARKER out-vp9.srt

# --- 4. network and path inputs are refused ---

if timeout 10 "$KINO_FFPROBE" -v error -protocol_whitelist fd \
    -i 'https://example.invalid/x.mkv' -show_format >/dev/null 2>&1; then
  fail "ffprobe accepted an https:// input"
fi
if timeout 10 "$KINO_FFPROBE" -v error -protocol_whitelist fd \
    -i 'file:/etc/passwd' -show_format >/dev/null 2>&1; then
  fail "ffprobe accepted a file: input under an fd-only whitelist"
fi
if timeout 10 "$KINO_FFMPEG" -v error -protocol_whitelist fd,file \
    -i 'https://example.invalid/x.mkv' -f null - >/dev/null 2>&1; then
  fail "ffmpeg accepted an https:// input"
fi

# --- 5. truncated input fails fast ---

if timeout 10 "$KINO_FFPROBE" -v error -protocol_whitelist fd -fd 0 -i fd: \
    -show_format < corpus/truncated.mkv >/dev/null 2>&1; then
  fail "truncated mkv probed successfully"
fi

echo "ffmpeg corpus: OK"
