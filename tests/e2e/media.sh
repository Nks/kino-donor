#!/bin/sh
set -eu

umask 022
MEDIA=${MEDIA_ROOT:-/media}
FIXTURES=${FIXTURES_DIR:-/fixtures}
mkdir -p "$MEDIA/movies/excluded" "$MEDIA/movies/ignored" "$MEDIA/tv" \
    "$FIXTURES" /outside/server /state

# Only read with E2E_TRIGGERS=1. Its film is not in the library, so the list stays the same.
python3 - <<'EOF'
import sqlite3

database = sqlite3.connect("/outside/server/jellyfin.db")
database.executescript("""
PRAGMA journal_mode = WAL;
CREATE TABLE BaseItemProviders (ItemId TEXT, ProviderId TEXT, ProviderValue TEXT);
CREATE TABLE BaseItems (Id TEXT PRIMARY KEY, Type TEXT, Path TEXT, SeriesId TEXT, Size INTEGER,
    IsVirtualItem INTEGER, DateLastSaved TEXT);
INSERT INTO BaseItems VALUES ('one', 'MediaBrowser.Controller.Entities.Movies.Movie',
    '/media/movies/not-here.mkv', NULL, 1048577, 0, '');
INSERT INTO BaseItemProviders VALUES ('one', 'Imdb', 'tt0000001');
""")
database.close()
EOF

cat > /tmp/e2e-sub-one.srt <<'EOF'
1
00:00:00,000 --> 00:00:02,000
E2E-SUB-ONE

2
00:00:02,000 --> 00:00:04,000
E2E-SUB-ONE-SECOND

EOF
cat > /tmp/e2e-sub-two.srt <<'EOF'
1
00:00:00,000 --> 00:00:02,000
E2E-SUB-TWO

2
00:00:02,000 --> 00:00:04,000
E2E-SUB-TWO-SECOND

EOF

make_video() {
    output=$1
    ffmpeg -nostdin -hide_banner -loglevel error -y \
        -f lavfi -i 'testsrc2=size=320x240:rate=15:duration=4' \
        -c:v libx264 -preset ultrafast -b:v 10M -minrate 10M -maxrate 10M -bufsize 20M -x264-params nal-hrd=cbr:force-cfr=1 \
        -pix_fmt yuv420p -t 4 "$output"
}

ffmpeg -nostdin -hide_banner -loglevel error -y \
    -f lavfi -i 'testsrc2=size=320x240:rate=15:duration=4' \
    -i /tmp/e2e-sub-one.srt -i /tmp/e2e-sub-two.srt \
    -map 0:v:0 -map 1:0 -map 2:0 \
    -c:v libx264 -preset ultrafast -b:v 10M -minrate 10M -maxrate 10M -bufsize 20M -x264-params nal-hrd=cbr:force-cfr=1 \
    -pix_fmt yuv420p -c:s srt -metadata:s:s:0 language=eng \
    -metadata:s:s:1 language=deu -t 4 "$MEDIA/movies/film.mkv"

for relative in \
    movies/movie.mkv movies/clip.mkv movies/other.mkv movies/second.mkv \
    tv/show.mkv tv/episode.mkv tv/third.mkv \
    movies/excluded/hidden.mkv movies/ignored/hidden.mkv
do
    make_video "$MEDIA/$relative"
done

printf '*\n' > "$MEDIA/movies/ignored/.kinoignore"
dd if=/dev/urandom of=/outside/secret.mkv bs=1048576 count=2 2>/dev/null
dd if=/dev/urandom of="$MEDIA/movies/uncatalogued.mkv" bs=128 count=1 2>/dev/null
ln -s /outside/secret.mkv "$MEDIA/movies/escape.mkv"
dd if=/dev/urandom of="$MEDIA/movies/large.mkv" bs=1048576 count=200 2>/dev/null

ffmpeg -nostdin -hide_banner -loglevel error \
    -f lavfi -i 'testsrc2=size=320x240:rate=15:duration=4' -i /tmp/e2e-sub-one.srt \
    -map 0 -map 1 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:s srt \
    -f matroska pipe:1 > "$MEDIA/movies/slow.mkv"
truncate -s 8G "$MEDIA/movies/slow.mkv"

MEDIA_ROOT="$MEDIA" FIXTURES_DIR="$FIXTURES" python3 - <<'PY'
import hashlib
import json
import os
from pathlib import Path
import subprocess

root = Path(os.environ["MEDIA_ROOT"])
fixtures = Path(os.environ["FIXTURES_DIR"])
normal = [
    ("movies", "film.mkv"),
    ("movies", "movie.mkv"),
    ("movies", "clip.mkv"),
    ("movies", "other.mkv"),
    ("movies", "second.mkv"),
    ("tv", "show.mkv"),
    ("tv", "episode.mkv"),
    ("tv", "third.mkv"),
]

def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            value.update(chunk)
    return value.hexdigest()

catalog = []
for kind, relative in normal:
    path = root / kind / relative
    size = path.stat().st_size
    if size <= 1024 * 1024:
        raise SystemExit(f"generated video is too small for the donor scanner: {path}")
    catalog.append({"kind": kind, "rel_path": relative, "size": size, "sha256": digest(path)})

film = root / "movies" / "film.mkv"
probe = json.loads(subprocess.check_output([
    "ffprobe", "-v", "error", "-select_streams", "s",
    "-show_entries", "stream=codec_name,codec_type", "-of", "json", str(film),
]))
tracks = [stream for stream in probe.get("streams", []) if stream.get("codec_type") == "subtitle"]
if len(tracks) != 2 or any(stream.get("codec_name") not in ("subrip", "srt", "ass", "ssa", "webvtt", "mov_text") for stream in tracks):
    raise SystemExit("film does not contain two text subtitle tracks")

film_size = film.stat().st_size
partial_start = film_size // 3
partial_length = min(65536, film_size - partial_start)
with film.open("rb") as handle:
    handle.seek(partial_start)
    partial_hash = hashlib.sha256(handle.read(partial_length)).hexdigest()
large = root / "movies" / "large.mkv"
large_size = large.stat().st_size
if large_size != 200 * 1024 * 1024:
    raise SystemExit("large random file has the wrong size")
catalog.append({"kind": "movies", "rel_path": "large.mkv", "size": large_size})
slow_size = (root / "movies" / "slow.mkv").stat().st_size
catalog.append({"kind": "movies", "rel_path": "slow.mkv", "size": slow_size})
manifest = {
    "catalog": catalog,
    "partial": {
        "start": partial_start,
        "end": partial_start + partial_length - 1,
        "length": partial_length,
        "sha256": partial_hash,
    },
    "large": {"kind": "movies", "rel_path": "large.mkv", "size": large_size},
    "excluded": [
        "movies/excluded/hidden.mkv",
        "movies/ignored/hidden.mkv",
        "movies/escape.mkv",
        "movies/uncatalogued.mkv",
    ],
}
(fixtures / "manifest.json").write_text(json.dumps(manifest, sort_keys=True, indent=2) + "\n", encoding="utf-8")
PY

if [ -d /state ]; then
    chown -R 1000:1000 /state
fi
