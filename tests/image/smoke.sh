#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
  printf 'usage: %s <image>\n' "$0" >&2
  exit 2
fi

image=$1
context=${DOCKER_CONTEXT:-$(docker context show)}
run_id=$$
state_volume="kino-donor-image-smoke-state-$run_id"
secret_volume="kino-donor-image-smoke-secrets-$run_id"
version_container="kino-donor-image-smoke-version-$run_id"
config_container="kino-donor-image-smoke-config-$run_id"
sandbox_container="kino-donor-image-smoke-sandbox-$run_id"
inspect_container="kino-donor-image-smoke-inspect-$run_id"
secret_container="kino-donor-image-smoke-secret-$run_id"

docker_cmd() {
  docker --context "$context" "$@"
}

cleanup() {
  for name in "$version_container" "$config_container" "$sandbox_container" "$inspect_container" "$secret_container"; do
    docker_cmd rm -f "$name" >/dev/null 2>&1 || true
  done
  for volume in "$state_volume" "$secret_volume"; do
    docker_cmd volume rm "$volume" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

docker_cmd volume create "$state_volume" >/dev/null || fail "could not create state volume"
docker_cmd volume create "$secret_volume" >/dev/null || fail "could not create secret volume"

# The helper has a shell; the image under test does not. The token never
# needs a host path, which also works when the Docker daemon is remote.
printf '%s\n' '0123456789abcdef0123456789abcdef' |
  docker_cmd run --rm --name "$secret_container" --network none \
    --mount "type=volume,source=$secret_volume,target=/secrets" \
    --entrypoint /bin/sh \
    alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf \
    -c 'cat > /secrets/donor_token' || fail "could not create the token file"

run_donor() {
  name=$1
  shift
  if ! output=$(docker_cmd run --rm --name "$name" \
      --network none \
      --read-only \
      --cap-drop ALL \
      --security-opt no-new-privileges:true \
      --tmpfs /tmp:size=64m,noexec,nosuid,nodev \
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
run_donor "$sandbox_container" sandbox-exec /kino-donor version
docker_cmd run --rm --network none --entrypoint /usr/local/bin/ffmpeg "$image" -hide_banner -version >/dev/null || fail "ffmpeg -version failed in final image"
docker_cmd run --rm --network none --entrypoint /usr/local/bin/ffprobe "$image" -hide_banner -version >/dev/null || fail "ffprobe -version failed in final image"

if ! image_user=$(docker_cmd image inspect --format '{{.Config.User}}' "$image"); then
  fail "could not inspect the image user"
fi
[ "$image_user" = "65532:65532" ] || fail "expected USER 65532:65532, got $image_user"

docker_cmd create --name "$inspect_container" --network none "$image" >/dev/null || fail "could not create inspection container"
if ! fs_listing=$(docker_cmd export "$inspect_container" | tar --numeric-owner -tvf - 2>/dev/null); then
  if ! fs_listing=$(docker_cmd export "$inspect_container" | tar -tvf -); then
    fail "could not export the image filesystem"
  fi
fi

if ! printf '%s\n' "$fs_listing" | awk '
{
  mode = $1
  owner = $2
  path = $NF
  sub(/^\.\//, "", path)
  sub(/^\//, "", path)
  sub(/\/$/, "", path)

  if (path == "state" || path == "tmp") {
    seen[path] = 1
    if (mode != "drwxrwxrwt") {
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
  if (path ~ /^(bin|usr\/bin|sbin|usr\/sbin)\/(sh|bash|ash|dash|busybox)$/) {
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
  if (!seen["state"]) { print "missing /state"; bad = 1 }
  if (!seen["tmp"]) { print "missing /tmp"; bad = 1 }
  exit (bad ? 1 : 0)
}
' >&2; then
  fail "image filesystem check failed"
fi

if ! size=$(docker_cmd save "$image" | gzip -c | wc -c | tr -d '[:space:]'); then
  fail "could not measure compressed image size"
fi
case $size in
  ''|*[!0-9]*) fail "invalid compressed image size: $size" ;;
esac
[ "$size" -gt 0 ] || fail "compressed image size is zero"
if [ "$size" -ge 25000000 ]; then
  fail "compressed image is $size bytes; limit is 25000000"
fi
printf 'compressed size: %s bytes\n' "$size"
printf 'image smoke: OK\n'
