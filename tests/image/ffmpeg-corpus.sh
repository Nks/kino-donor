#!/bin/sh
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

"$KINO_FFMPEG" -hide_banner -version > ffmpeg-version.txt
grep -q -- '--disable-everything' ffmpeg-version.txt || fail "ffmpeg not built with --disable-everything"
grep -q -- '--disable-network' ffmpeg-version.txt || fail "ffmpeg not built with --disable-network"
grep -q -- '--disable-autodetect' ffmpeg-version.txt || fail "ffmpeg not built with --disable-autodetect"
grep -q -- '--disable-iconv' ffmpeg-version.txt || fail "ffmpeg not built with --disable-iconv"
for flag in -D_FORTIFY_SOURCE=2 -fstack-protector-strong; do
  grep -q -- "$flag" ffmpeg-version.txt || fail "ffmpeg not built with $flag"
done
grep -q -- '--enable-zlib' ffmpeg-version.txt || fail "ffmpeg not built with --enable-zlib"
if grep -qE -- '--enable-(gpl|nonfree)' ffmpeg-version.txt; then fail "GPL or nonfree enabled"; fi
if grep -q 'libx26\|libvpx' ffmpeg-version.txt; then fail "external encoder library present"; fi
grep -q -- '--disable-gpl' ffmpeg-version.txt || fail "ffmpeg not built --disable-gpl"
grep -q -- '--disable-nonfree' ffmpeg-version.txt || fail "ffmpeg not built --disable-nonfree"

for bin in "$KINO_FFMPEG" "$KINO_FFPROBE"; do
  if readelf -l "$bin" | grep -q 'INTERP'; then fail "$bin has an INTERP segment"; fi
  if readelf -d "$bin" | grep -q 'NEEDED'; then fail "$bin has a NEEDED entry"; fi
  readelf -h "$bin" | grep -q 'Type:.*DYN' || fail "$bin is not position independent"
done

check_protocols() {
  out="$(timeout 10 "$1" -hide_banner -protocols)" || fail "$1 -protocols failed"
  names="$(printf '%s\n' "$out" | awk '/^(Input|Output):/ {next} /^[[:space:]]+[a-z0-9_+-]+[[:space:]]*$/ {gsub(/[[:space:]]/, ""); print}' | sort -u | tr '\n' ' ')"
  [ "$names" = "fd file " ] || fail "$1 -protocols lists '$names', expected exactly fd and file"
}
check_protocols "$KINO_FFMPEG"
check_protocols "$KINO_FFPROBE"

check_demuxers() {
  out="$(timeout 10 "$1" -hide_banner -demuxers)" || fail "$1 -demuxers failed"
  names="$(printf '%s\n' "$out" | awk 'listed {print $2} /^ *--/ {listed = 1}' | sort | tr '\n' ' ')"
  [ "$names" = "avi matroska,webm mov,mp4,m4a,3gp,3g2,mj2 mpegts " ] || fail "$1 has other demuxers: '$names'"
}
check_demuxers "$KINO_FFMPEG"
check_demuxers "$KINO_FFPROBE"

probe_json() {
  timeout 30 "$KINO_FFPROBE" -v error -protocol_whitelist fd -fd 0 -i fd: \
    -show_format -show_streams -of json < "$1"
}

duration_of() {
  timeout 30 "$KINO_FFPROBE" -v error -protocol_whitelist fd -fd 0 -i fd: \
    -show_entries format=duration -of default=noprint_wrappers=1:nokey=1 < "$1"
}

expect_json() {
  probe_json "$1" | grep -qF "$2" || fail "$1 JSON missing: $2"
}

expect_tag() {
  expect_json "$1" "\"$2\": \"$3\""
}

check_probe() {
  expect_json "$1" '"width": 320'
  expect_json "$1" '"height": 240'
  expect_json "$1" "$2"
  d="$(duration_of "$1")"
  awk -v d="$d" 'BEGIN { exit !(d > 1.8 && d < 2.2) }' \
    || fail "duration of $1 is $d, expected ~2.0"
}

check_audio() {
  expect_json "$1" "$2"
  d="$(duration_of "$1")"
  awk -v d="$d" 'BEGIN { exit !(d > 1.8 && d < 2.2) }' \
    || fail "duration of $1 is $d, expected ~2.0"
}

check_bit_rate() {
  out="$(timeout 30 "$KINO_FFPROBE" -v error -protocol_whitelist fd -fd 0 -i fd: \
    -show_entries format=bit_rate,duration -of default=noprint_wrappers=1 < "$1")" \
    || fail "could not probe format of $1"
  br="$(printf '%s\n' "$out" | sed -n 's/^bit_rate=//p')"
  dur="$(printf '%s\n' "$out" | sed -n 's/^duration=//p')"
  size="$(wc -c < "$1" | tr -d '[:space:]')"
  awk -v br="$br" -v dur="$dur" -v size="$size" 'BEGIN {
    if (br == "" || dur == "" || !(br > 0) || !(dur > 0)) exit 1
    expected = size * 8 / dur
    if (br < expected * 0.75 || br > expected * 1.25) exit 1
  }' || fail "format bit_rate of $1 is $br, expected ~size*8/duration (size=$size, duration=$dur)"
}

extract_copy() {
  timeout 30 "$KINO_FFMPEG" -v error -protocol_whitelist fd -fd 0 -i fd: \
    -map "$2" -c:s copy -protocol_whitelist file -fs 6M "$3" < "$1" \
    || fail "extraction of $2 from $1 failed"
  grep -qF "$4" "$3" || fail "extracted $3 is missing marker $4"
}

extract_convert() {
  timeout 30 "$KINO_FFMPEG" -v error -protocol_whitelist fd -fd 0 -i fd: \
    -map "$2" -c:s subrip -protocol_whitelist file -fs 6M "$3" < "$1" \
    || fail "conversion of $2 from $1 failed"
  grep -qF "$4" "$3" || fail "extracted $3 is missing marker $4"
}

expect_refused() {
  set +e
  timeout 10 "$@" >/dev/null 2>&1
  rc=$?
  set -e
  if [ "$rc" -eq 0 ]; then fail "command unexpectedly succeeded: $*"; fi
  if [ "$rc" -eq 124 ]; then fail "command timed out (124): $*"; fi
}

mkdir -p corpus

# A Russian word in CP1251, which is not valid UTF-8
cp1251="$(printf '\317\360\350\342\345\362')"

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

LC_ALL=C sed "s/CORPUS-SRT-SECOND/$cp1251/" subs.srt > cp1251.srt
LC_ALL=C sed "s/CORPUS-ASS-SECOND/$cp1251/" subs.ass > cp1251.ass
"$GEN_FFMPEG" -hide_banner -loglevel error -y -i cp1251.srt -i cp1251.ass \
  -map 0 -map 1 -c copy cp1251.mkv

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -i subs.srt -i subs.ass -i subs.ass \
  -map 0:v -map 1:a -map 2 -map 3 -map 4 \
  -c:v libx264 -c:a aac -c:s:0 srt -c:s:1 ass -c:s:2 ssa \
  -metadata title=corpus-h264 corpus/h264.mkv

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -i subs.srt \
  -map 0:v -map 1 -c:v libx265 -c:s srt \
  -metadata title=corpus-hevc corpus/hevc-plain.mkv
mkvmerge -q -o corpus/hevc-zlib.mkv --compression 1:zlib corpus/hevc-plain.mkv
mkvinfo corpus/hevc-zlib.mkv | grep -q 'Content compression' \
  || fail "mkvmerge did not compress the subtitle track"

# no +faststart: moov at the end is the hard case for a seekable fd: input
"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -i subs.srt \
  -map 0:v -map 1:a -map 2 -c:v libx264 -c:a aac -c:s mov_text \
  -metadata title=corpus-movtext corpus/movtext.mp4
tail -c 8192 corpus/movtext.mp4 > movtext-tail.bin
# -F: as a regular expression busybox grep misses a match next to bytes that are not valid UTF-8
grep -a -q -F 'moov' movtext-tail.bin || fail "movtext.mp4 does not have moov at the end"

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -i subs.vtt \
  -map 0:v -map 1 -c:v libvpx-vp9 -c:s webvtt \
  -metadata title=corpus-vp9 corpus/vp9.webm

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -map 0:v -map 1:a -c:v mpeg4 -c:a pcm_s16le \
  -metadata title=corpus-mpeg4 corpus/mpeg4.avi

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -map 0:v -map 1:a -c:v libx264 -c:a aac \
  -metadata title=corpus-h264-ts corpus/h264.ts

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -map 0:v -map 1:a -c:v libaom-av1 -pix_fmt yuv420p -b:v 400k -c:a aac \
  -metadata title=corpus-av1 corpus/av1.mkv

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -map 0:v -c:v libvpx -pix_fmt yuv420p -b:v 400k \
  -metadata title=corpus-vp8 corpus/vp8.webm

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i testsrc2=size=320x240:rate=10:duration=2 \
  -f lavfi -i sine=frequency=440:duration=2 \
  -map 0:v -map 1:a -c:v mpeg2video -c:a libmp3lame -b:a 128k \
  -metadata title=corpus-mpeg2 corpus/mpeg2.ts

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i sine=frequency=440:duration=2:sample_rate=48000 \
  -map 0:a -c:a ac3 -b:a 192k \
  -metadata title=corpus-ac3 corpus/ac3.mkv

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i sine=frequency=440:duration=2:sample_rate=48000 \
  -map 0:a -c:a eac3 -b:a 256k \
  -metadata title=corpus-eac3 corpus/eac3.mkv

"$GEN_FFMPEG" -hide_banner -loglevel error -y \
  -f lavfi -i sine=frequency=440:duration=2:sample_rate=48000 \
  -map 0:a -c:a dca -strict -2 -b:a 1536k \
  -metadata title=corpus-dts corpus/dts.mkv

# truncated mkv: must fail to probe, not hang
head -c 1024 corpus/h264.mkv > corpus/truncated.mkv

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

check_probe corpus/av1.mkv '"codec_name": "av1"'
expect_tag corpus/av1.mkv title corpus-av1

check_probe corpus/vp8.webm '"codec_name": "vp8"'
expect_tag corpus/vp8.webm title corpus-vp8

check_probe corpus/mpeg2.ts '"codec_name": "mpeg2video"'

check_audio corpus/ac3.mkv '"codec_name": "ac3"'
expect_tag corpus/ac3.mkv title corpus-ac3

check_audio corpus/eac3.mkv '"codec_name": "eac3"'
expect_tag corpus/eac3.mkv title corpus-eac3

check_audio corpus/dts.mkv '"codec_name": "dts"'
expect_tag corpus/dts.mkv title corpus-dts

for f in corpus/*; do
  case "$f" in
    *truncated*) continue ;;
  esac
  check_bit_rate "$f"
done

timeout 30 "$KINO_FFMPEG" -v error -protocol_whitelist fd -fd 0 -i fd: \
  -map 0:s:0 -c:s copy -protocol_whitelist file -fs 6M out-h264-srt.srt \
  -map 0:s:1 -c:s copy -protocol_whitelist file -fs 6M out-h264-ass.ass \
  -map 0:s:2 -c:s copy -protocol_whitelist file -fs 6M out-h264-ssa.ssa \
  < corpus/h264.mkv || fail "multi-track extraction from corpus/h264.mkv failed"
grep -qF 'CORPUS-SRT-MARKER' out-h264-srt.srt || fail "extracted out-h264-srt.srt is missing marker"
grep -qF 'CORPUS-ASS-MARKER' out-h264-ass.ass || fail "extracted out-h264-ass.ass is missing marker"
grep -qF 'CORPUS-ASS-MARKER' out-h264-ssa.ssa || fail "extracted out-h264-ssa.ssa is missing marker"

extract_copy corpus/hevc-zlib.mkv 0:s:0 out-hevc.srt CORPUS-SRT-MARKER
extract_convert corpus/movtext.mp4 0:s:0 out-movtext.srt CORPUS-SRT-MARKER
extract_copy corpus/vp9.webm 0:s:0 out-vp9.vtt CORPUS-VTT-MARKER

# ffmpeg leaves out a line that it would have to convert, and copies the others as they are
extract_convert cp1251.mkv 0:s:0 out-cp1251.srt CORPUS-SRT-MARKER 2> /dev/null
if grep -a -q -F "$cp1251" out-cp1251.srt; then fail "out-cp1251.srt is not UTF-8"; fi
extract_copy cp1251.mkv 0:s:1 out-cp1251.ass CORPUS-ASS-MARKER
grep -a -q -F "$cp1251" out-cp1251.ass || fail "out-cp1251.ass lost its CP1251 line"

film="file:$WORK/corpus/h264.mkv"
timeout 30 "$KINO_FFPROBE" -v error -protocol_whitelist file \
  -i "$film" -show_format >/dev/null || fail "ffprobe cannot open $film when file is allowed"
expect_refused "$KINO_FFPROBE" -v error -protocol_whitelist fd \
  -i "$film" -show_format
timeout 30 "$KINO_FFMPEG" -nostdin -v error -protocol_whitelist file -i "$film" \
  -map 0:s:0 -c:s copy -protocol_whitelist file allowed.srt || fail "ffmpeg cannot open $film when file is allowed"
expect_refused "$KINO_FFMPEG" -nostdin -v error -protocol_whitelist fd -i "$film" \
  -map 0:s:0 -c:s copy -protocol_whitelist file refused.srt

set +e
timeout 10 "$KINO_FFPROBE" -v error -protocol_whitelist fd -fd 0 -i fd: \
  -show_format < corpus/truncated.mkv >/dev/null 2>&1
rc=$?
set -e
if [ "$rc" -eq 0 ]; then fail "truncated mkv probed successfully"; fi
if [ "$rc" -eq 124 ]; then fail "truncated mkv probe timed out"; fi

echo "ffmpeg corpus: OK"
