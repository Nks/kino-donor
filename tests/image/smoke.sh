#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
  printf 'usage: %s <image>\n' "$0" >&2
  exit 2
fi

image=$1
context=${DOCKER_CONTEXT:-$(docker context show)}
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
run_id=$$
state_volume="kino-donor-pack-smoke-state-$run_id"
write_state_volume="kino-donor-pack-smoke-write-state-$run_id"
secret_volume="kino-donor-pack-smoke-secrets-$run_id"
helper_volume="kino-donor-pack-smoke-helper-$run_id"
version_container="kino-donor-pack-smoke-version-$run_id"
config_container="kino-donor-pack-smoke-config-$run_id"
sandbox_container="kino-donor-pack-smoke-sandbox-$run_id"
inspect_container="kino-donor-pack-smoke-inspect-$run_id"
secret_container="kino-donor-pack-smoke-secret-$run_id"
helper_container="kino-donor-pack-smoke-helper-container-$run_id"
writable_container="kino-donor-pack-smoke-writable-$run_id"
media_container="kino-donor-pack-smoke-media-$run_id"
root_container="kino-donor-pack-smoke-root-$run_id"
python_container="kino-donor-pack-smoke-python-$run_id"
tmp_dir=

docker_cmd() {
  docker --context "$context" "$@"
}

cleanup() {
  for name in "$version_container" "$config_container" "$sandbox_container" "$inspect_container" "$secret_container" "$helper_container" "$writable_container" "$media_container" "$root_container" "$python_container"; do
    docker_cmd rm -f "$name" >/dev/null 2>&1 || true
  done
  for volume in "$state_volume" "$write_state_volume" "$secret_volume" "$helper_volume"; do
    docker_cmd volume rm "$volume" >/dev/null 2>&1 || true
  done
  if [ -n "$tmp_dir" ]; then
    rm -rf "$tmp_dir"
  fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/kino-donor-pack-smoke.XXXXXX") || fail "could not create temporary directory"

docker_cmd volume create "$state_volume" >/dev/null || fail "could not create state volume"
docker_cmd volume create "$write_state_volume" >/dev/null || fail "could not create write-test state volume"
docker_cmd volume create "$secret_volume" >/dev/null || fail "could not create secret volume"
docker_cmd volume create "$helper_volume" >/dev/null || fail "could not create helper volume"

# run_python <file in tests/image> <arguments>
run_python() {
  script=$1
  shift
  docker_cmd run --rm -i --name "$python_container" --network none \
    python:3.12-alpine@sha256:3ed2b2d6f92e4b4fce1ae0ea0e6759f05799626387ec288962e947565ab7d3dc \
    python -c "$(cat "$root/tests/image/$script")" "$@"
}

# check_compose <services> <compose files>
check_compose() {
  services=$1
  shift
  # The second form shows create_host_path as it is written. In the first one, a version of Compose
  # leaves out either false or true.
  {
    printf '[' &&
      docker_cmd compose --env-file /dev/null "$@" config --format json &&
      printf ',' &&
      docker_cmd compose --env-file /dev/null "$@" config --format json --no-interpolate &&
      printf ']'
  } > "$tmp_dir/compose.json" || fail "could not read the compose files"
  # shellcheck disable=SC2086 # One argument for each service.
  run_python compose_limits.py $services < "$tmp_dir/compose.json" ||
    fail "the compose files do not set the promised limits"
}
check_compose kino-donor -f "$root/compose.yaml"
check_compose "kino-donor relay" -f "$root/compose.yaml" -f "$root/compose.paranoid.yaml"

# The address is wrong, so that nothing starts if the refusal is missing.
for command in run relay; do
  code=0
  output=$(docker_cmd run --rm --name "$root_container" --network none --user 0:0 \
    --env HUB_URL=none "$image" "$command" 2>&1) || code=$?
  case $code:$output in
    1:*'refusing to run as root'*) ;;
    *) fail "$command as root: exit $code: $output" ;;
  esac
done

# The helper has a shell; the image under test does not. The token never
# needs a host path, which also works when the Docker daemon is remote.
printf '%s\n' '0123456789abcdef0123456789abcdef' |
  docker_cmd run --rm -i --name "$secret_container" --network none \
    --mount "type=volume,source=$secret_volume,target=/secrets" \
    --entrypoint /bin/sh \
    alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e \
    -c 'cat > /secrets/donor_token' || fail "could not create the token file"

if ! helper_loader=$(docker_cmd run --rm --name "$helper_container" --network none \
  --mount "type=volume,source=$helper_volume,target=/helper" \
  --entrypoint /bin/sh \
  alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e \
  -c 'cp /bin/busybox /helper/busybox && cp -R /lib /helper/lib && basename /lib/ld-musl-*.so.1'); then
  fail "could not create the helper binary"
fi

# One mpeg4 frame and one srt cue, written by ffmpeg with +bitexact.
docker_cmd run --rm -i --name "$helper_container" --network none \
  --mount "type=volume,source=$helper_volume,target=/helper" \
  --entrypoint /bin/sh \
  alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e \
  -c 'base64 -d > /helper/film.mkv' <<'FILM' || fail "could not create the test film"
GkXfo6NChoEBQveBAULygQRC84EIQoKIbWF0cm9za2FCh4EEQoWBAhhTgGcBAAAAAAACrBFNm3TA
v4Stp66GTbuLU6uEFUmpZlOsgaFNu4tTq4QWVK5rU6yBzE27jFOrhBJUw2dTrIIBkk27jFOrhBxT
u2tTrIICgOwBAAAAAAAAUwAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA
AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAFUmpZqa/hFqKZDUq17GD
D0JATYCETGF2ZldBhExhdmZEiYhAj0AAAAAAABZUrmtAwL+EAkZEOq4BAAAAAAAAedeBAXPFiAAA
AAAAAAABnIEAIrWcg3VuZIiBAIaPVl9NUEVHNC9JU08vQVNQg4EBI+ODhDuaygDgkLCBILqBIJqB
AlWwhFW5gQFV7oEA7AEAAAAAAAACAABjop4AAAGwAQAAAbWJEwAAAQAAAAEgAMSNiAANAQQEFEOu
AQAAAAAAAC/XgQJzxYgAAAAAAAAAApyBACK1nINlbmeIgQCGi1NfVEVYVC9VVEY4g4ERVe6BABJU
w2dAor+E7/Aps3NzzGPAi2PFiAAAAAAAAAABZ8iXRaOHRU5DT0RFUkSHikxhdmMgbXBlZzRnyKFF
o4hEVVJBVElPTkSHkzAwOjAwOjAxLjAwMDAwMDAwMABzc8pjwItjxYgAAAAAAAAAAmfIlUWjh0VO
Q09ERVJEh4hMYXZjIHNydGfIoUWjiERVUkFUSU9ORIeTMDA6MDA6MDEuMDAwMDAwMDAwAB9DtnXB
v4RZvQPe54EAo6KBAACAAAABswAQBwAAAbYWBRgj238bbfsAAMJGCPbfxtt+oJKhjIIAAABLRC1T
TU9LRZuCA+gcU7trp7+ERd/Ai7ufs4EAt4r3gQHxggI68IEJt473gQLxggI68IEtsoID6A==
FILM

run_donor() {
  name=$1
  shift
  if ! output=$(docker_cmd run --rm --name "$name" \
      --network none \
      --read-only \
      --cap-drop ALL \
      --security-opt no-new-privileges:true \
      --tmpfs /tmp:size=96m,nr_inodes=1024,noexec,nosuid,nodev \
      --memory 256m \
      --memory-swap 256m \
      --cpus 2 \
      --pids-limit 128 \
      --log-driver json-file \
      --log-opt max-size=10m \
      --log-opt max-file=3 \
      --mount "type=volume,source=$state_volume,target=/state" \
      --mount "type=volume,source=$secret_volume,target=/run/secrets,readonly" \
      --env DONOR_TOKEN_FILE=/run/secrets/donor_token \
      "$image" "$@" 2>&1); then
    printf '%s\n' "$output" >&2
    fail "command $* failed"
  fi
  printf '%s\n' "$output"
}

run_donor "$version_container" version
run_donor "$config_container" check-config
# Re-exec through /proc/self/exe with the same root and tmpfs restrictions.
run_donor "$sandbox_container" sandbox-exec --memory-mb 512 --cpu-seconds 20 --file-size-bytes 6291456 --nofile 64 -- /kino-donor version
docker_cmd run --rm --network none --entrypoint /usr/local/bin/ffmpeg "$image" -hide_banner -version >/dev/null || fail "ffmpeg -version failed in final image"
docker_cmd run --rm --network none --entrypoint /usr/local/bin/ffprobe "$image" -hide_banner -version >/dev/null || fail "ffprobe -version failed in final image"

# The shipped static programs inside the cage of the shipped agent.
if ! media_output=$(docker_cmd run --rm --name "$media_container" \
    --network none \
    --read-only \
    --cap-drop ALL \
    --security-opt no-new-privileges:true \
    --tmpfs /tmp:size=96m,nr_inodes=1024,noexec,nosuid,nodev \
    --memory 448m \
    --memory-swap 448m \
    --cpus 2 \
    --pids-limit 128 \
    --mount "type=volume,source=$helper_volume,target=/helper,readonly" \
    --entrypoint "/helper/lib/$helper_loader" \
    "$image" --library-path /helper/lib /helper/busybox sh -c '
      set -eu
      cage="/kino-donor sandbox-exec --memory-mb 320 --cpu-seconds 20 --file-size-bytes 7340032 --nofile 64 --landlock auto"
      busybox="$1 --library-path /helper/lib /helper/busybox"
      $cage -- /usr/local/bin/ffprobe -v error -protocol_whitelist fd -fd 0 -i fd: \
        -show_entries stream=codec_name -of json < /helper/film.mkv
      $busybox mkdir /tmp/out
      $cage --out-dir /tmp/out -- /usr/local/bin/ffmpeg -y -nostdin -hide_banner -v error \
        -protocol_whitelist fd -fd 0 -i fd: \
        -map 0:1 -c:s srt -fs 6291456 -protocol_whitelist file /tmp/out/s0.srt < /helper/film.mkv
      $busybox cat /tmp/out/s0.srt
    ' sh "/helper/lib/$helper_loader" 2>&1); then
  printf '%s\n' "$media_output" >&2
  fail "the media tools failed inside the cage"
fi
for expected in '"codec_name": "mpeg4"' '"codec_name": "subrip"' KD-SMOKE; do
  case $media_output in
    *"$expected"*) ;;
    *)
      printf '%s\n' "$media_output" >&2
      fail "the caged media tools did not report $expected"
      ;;
  esac
done

if ! image_user=$(docker_cmd image inspect --format '{{.Config.User}}' "$image"); then
  fail "could not inspect the image user"
fi
[ "$image_user" = "65532:65532" ] || fail "expected USER 65532:65532, got $image_user"

docker_cmd image inspect --format '{{json .Config.Env}}' "$image" | grep -qF '"MALLOC_TRIM_THRESHOLD_=131072"' ||
  fail "the image does not make glibc give freed memory back"

health=$(docker_cmd image inspect --format '{{json .Config.Healthcheck}}' "$image") || fail "could not inspect the health check"
case $health in
  *'"/kino-donor","healthcheck"]'*) ;;
  *) fail "the image has no health check: $health" ;;
esac

if ! image_shell=$(docker_cmd image inspect --format '{{json .Config.Shell}}' "$image"); then
  fail "could not inspect the image shell"
fi
case $image_shell in
  ''|'null'|'[]'|'<no value>') ;;
  *) fail "image config has a Shell: $image_shell" ;;
esac

docker_cmd create --name "$inspect_container" --network none "$image" >/dev/null || fail "could not create inspection container"
export_file=$tmp_dir/export.tar
if ! docker_cmd export --output "$export_file" "$inspect_container"; then
  fail "could not export the image filesystem"
fi
run_python hardening.py < "$export_file" || fail "the programs have lost a protection"
if ! fs_listing=$(tar --numeric-owner -tvf "$export_file" 2>/dev/null); then
  if ! fs_listing=$(tar -tvf "$export_file"); then
    fail "could not read the exported image filesystem"
  fi
fi

if ! printf '%s\n' "$fs_listing" | awk '
BEGIN {
  n = split("kino-donor licenses licenses/MIT licenses/ffmpeg licenses/ffmpeg/COPYING.LGPLv2.1 licenses/ffmpeg/CONFIGURE licenses/ffmpeg/SOURCE licenses/ffmpeg/VERSION licenses/third-party.txt licenses/crates licenses/glibc licenses/glibc/COPYRIGHT licenses/glibc/COPYING.LGPLv2.1 licenses/glibc/SOURCE licenses/rust licenses/rust/COPYRIGHT-library.html licenses/zlib licenses/zlib/COPYRIGHT usr usr/local usr/local/bin usr/local/bin/ffmpeg usr/local/bin/ffprobe state tmp", expected, " ")
  for (i = 1; i <= n; i++) wanted[expected[i]] = 1
  m = split(".dockerenv dev dev/console dev/pts dev/shm etc etc/hostname etc/hosts etc/mtab etc/resolv.conf proc sys", runtime_paths, " ")
  for (i = 1; i <= m; i++) runtime[runtime_paths[i]] = 1
  n = split("kino-donor licenses/MIT licenses/ffmpeg/COPYING.LGPLv2.1 licenses/ffmpeg/CONFIGURE licenses/ffmpeg/SOURCE licenses/ffmpeg/VERSION licenses/third-party.txt licenses/glibc/COPYRIGHT licenses/glibc/COPYING.LGPLv2.1 licenses/glibc/SOURCE licenses/rust/COPYRIGHT-library.html licenses/zlib/COPYRIGHT usr/local/bin/ffmpeg usr/local/bin/ffprobe", file_paths, " ")
  for (i = 1; i <= n; i++) file_wanted[file_paths[i]] = 1
  n = split("kino-donor usr/local/bin/ffmpeg usr/local/bin/ffprobe", binary_paths, " ")
  for (i = 1; i <= n; i++) binary_wanted[binary_paths[i]] = 1
}
{
  mode = $1
  owner = $2
  line = $0
  if (index(line, " -> ")) {
    line = substr(line, 1, index(line, " -> ") - 1)
  } else if (index(line, " link to ")) {
    line = substr(line, 1, index(line, " link to ") - 1)
  }
  nfields = split(line, fields, /[ \t]+/)
  path = fields[nfields]
  sub(/^\.\//, "", path)
  sub(/^\//, "", path)
  sub(/\/$/, "", path)

  if (path == "") next
  # docker export adds these container runtime entries, not image content.
  if (path in runtime) next
  if (path in wanted) {
    seen[path] = 1
    if (path in file_wanted && substr(mode, 1, 1) != "-") {
      printf "not a regular file: /%s\n", path
      bad = 1
    }
    if (path in binary_wanted && mode !~ /x/) {
      printf "not executable: /%s\n", path
      bad = 1
    }
  } else if (path !~ /^licenses\/crates\//) {
    printf "unexpected path: %s\n", $0
    bad = 1
  }

  if (path == "state" || path == "tmp") {
    seen[path] = 1
    if (mode != (path == "state" ? "drwxrwxrwx" : "drwxrwxrwt")) {
      printf "bad mode on /%s: %s\n", path, mode
      bad = 1
    }
    next
  }
  if (path ~ /^state\// || path ~ /^tmp\//) {
    printf "not empty: %s\n", $0
    bad = 1
    next
  }
  base = path
  sub(/^.*\//, "", base)
  if (base ~ /^(sh|bash|ash|dash|busybox)$/) {
    printf "shell present: %s\n", $0
    bad = 1
  }

  if (substr(mode, 1, 1) == "l") next
  if ($2 ~ /\//) {
    split($2, ids, "/")
    uid = ids[1]
    gid = ids[2]
  } else {
    uid = $2
    gid = $3
  }
  if (uid == "root") uid = 0
  if (gid == "root" || gid == "wheel") gid = 0
  if (uid == 65532) {
    can_write = substr(mode, 3, 1) == "w"
  } else if (gid == 65532) {
    can_write = substr(mode, 6, 1) == "w"
  } else {
    can_write = substr(mode, 9, 1) == "w"
  }
  if (can_write) {
    printf "writable outside /state and /tmp: %s\n", $0
    bad = 1
  }
}
END {
  for (path in wanted) {
    if (!seen[path]) {
      printf "missing path: /%s\n", path
      bad = 1
    }
  }
  exit (bad ? 1 : 0)
}
' >&2; then
  fail "image filesystem check failed"
fi

third_party=
for license_path in ./licenses/third-party.txt licenses/third-party.txt /licenses/third-party.txt; do
  if third_party=$(tar -x -O -f "$export_file" "$license_path" 2>/dev/null); then
    break
  fi
done
[ -n "$third_party" ] || fail "could not read /licenses/third-party.txt"
printf '%s\n' "$third_party" | awk -F '\t' 'NR > 1 && ($1 == "rustls" || $1 == "serde" || $1 == "serde_json" || $1 == "rustix") { found = 1 } END { exit(found ? 0 : 1) }' || fail "third-party.txt has no known crates"
printf '%s\n' "$third_party" | awk -F '\t' '$1 == "rustls" { found = 1 } END { exit(found ? 0 : 1) }' || fail "third-party.txt does not list rustls"
printf '%s\n' "$third_party" | awk -F '\t' '$1 == "serde" { found = 1 } END { exit(found ? 0 : 1) }' || fail "third-party.txt does not list serde"

tar -xf "$export_file" -C "$tmp_dir" licenses || fail "could not extract /licenses"
tail -n +2 "$tmp_dir/licenses/third-party.txt" | while read -r name version _; do
  texts=$(find "$tmp_dir/licenses/crates/$name-$version" -type f -size +0) || texts=
  [ -n "$texts" ] || fail "no licence text for $name $version"
done || exit 1
grep -q 'GNU C Library' "$tmp_dir/licenses/glibc/COPYRIGHT" || fail "no licence text for glibc"
grep -q 'GNU LESSER GENERAL PUBLIC LICENSE' "$tmp_dir/licenses/glibc/COPYING.LGPLv2.1" || fail "no LGPL text for glibc"
grep -q 'Jean-loup Gailly' "$tmp_dir/licenses/zlib/COPYRIGHT" || fail "no licence text for zlib"
glibc=$(sed -n 's/^Version: \([0-9].*\)$/\1/p' "$tmp_dir/licenses/glibc/SOURCE")
grep -qxF "Source URL: https://snapshot.debian.org/package/glibc/$glibc/" "$tmp_dir/licenses/glibc/SOURCE" ||
  fail "the source of glibc is not named"

# The second user finds the files of the first one, as after a change of user: in compose.yaml.
for user in 1000:1000 1002:1002; do
  if ! docker_cmd run --rm --name "$writable_container" --network none \
      --read-only \
      --tmpfs /tmp:size=96m,nr_inodes=1024,noexec,nosuid,nodev \
      --user "$user" \
      --cap-drop ALL \
      --security-opt no-new-privileges:true \
      --mount "type=volume,source=$write_state_volume,target=/state" \
      --mount "type=volume,source=$helper_volume,target=/helper,readonly" \
      --entrypoint "/helper/lib/$helper_loader" \
      "$image" --library-path /helper/lib /helper/busybox sh -c '
        set -eu
        busybox="$1 --library-path /helper/lib /helper/busybox"
        : > /state/.write-test.new
        $busybox mv -f /state/.write-test.new /state/.write-test
        : > /tmp/.write-test
        if (set +e; : > /.write-test) 2>/dev/null; then
          printf "%s\n" "root is writable" >&2
          exit 1
        fi
        exit 0
      ' sh "/helper/lib/$helper_loader"; then
    fail "user $user write test failed"
  fi
done

save_file=$tmp_dir/save.tar
gzip_file=$tmp_dir/save.tar.gz
if ! docker_cmd save --output "$save_file" "$image"; then
  fail "could not save the image"
fi
if ! gzip -c "$save_file" > "$gzip_file"; then
  fail "could not compress the saved image"
fi
if ! size=$(wc -c < "$gzip_file"); then
  fail "could not measure compressed image size"
fi
size=$(printf '%s\n' "$size" | tr -d '[:space:]')
case $size in
  ''|*[!0-9]*) fail "invalid compressed image size: $size" ;;
esac
[ "$size" -gt 0 ] || fail "compressed image size is zero"
if [ "$size" -ge 25000000 ]; then
  fail "compressed image is $size bytes; limit is 25000000"
fi
printf 'compressed size: %s bytes\n' "$size"
printf 'image smoke: OK\n'
