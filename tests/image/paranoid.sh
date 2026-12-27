#!/bin/sh
# Starts the two compose files together and checks that check-isolation sees each hole.
set -eu

if [ "$#" -ne 1 ]; then
  printf 'usage: %s <image>\n' "$0" >&2
  exit 2
fi

image=$1
context=${DOCKER_CONTEXT:-$(docker context show)}
project="${PARANOID_NAME:-kino-donor-paranoid-check}-$$"
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/kino-donor-paranoid.XXXXXX")
failed=0

# The hub does not exist, and the folders are empty volumes: that also works with a remote Docker.
cat > "$tmp_dir/test.yaml" <<END
services:
  kino-donor:
    image: $image
    restart: "no"
    secrets: !reset []
    environment:
      DONOR_TOKEN_FILE: ""
      DONOR_TOKEN: test-token
      HUB_URL: https://hub.invalid:8443
    volumes: !override
      - movies:/media/movies:ro
      - tv:/media/tv:ro
      - kino-state:/state
  relay:
    image: $image
    depends_on: [neighbour]
    environment:
      HUB_URL: https://hub.invalid:8443
  # Starts first and so gets the first address of the network, where Docker normally puts the host.
  neighbour:
    image: $image
    command: relay
    user: "1000:1000"
    environment:
      HUB_URL: https://hub.invalid:8443
    networks: [isolated]
volumes:
  movies:
  tv:
networks:
  plain:
    internal: true
  normal:
END
printf 'services: {}\n' > "$tmp_dir/nothing.yaml"

compose() {
  change=$1
  shift
  docker --context "$context" compose --env-file /dev/null --project-name "$project" \
    -f "$root/compose.yaml" -f "$root/compose.paranoid.yaml" -f "$tmp_dir/test.yaml" -f "$change" \
    --progress quiet "$@"
}

# shellcheck disable=SC2329 # The trap calls it.
cleanup() {
  compose "$tmp_dir/nothing.yaml" down --volumes --remove-orphans --timeout 5 >/dev/null 2>&1 || true
  # compose leaves the networks that no service of its files uses.
  docker --context "$context" network rm "${project}_normal" "${project}_plain" >/dev/null 2>&1 || true
  rm -r "$tmp_dir"
}
trap cleanup EXIT

# check <name> <exit code> <text of a line> <change for the service kino-donor>
check() {
  printf 'services:\n  kino-donor:\n    %s\n' "$4" > "$tmp_dir/change-$1.yaml"
  code=0
  output=$(compose "$tmp_dir/change-$1.yaml" run --rm --no-deps -T kino-donor check-isolation 2>&1) || code=$?
  if [ "$code" = "$2" ] && printf '%s\n' "$output" | grep -q -e "$3"; then
    printf 'PASS %s\n' "$1"
  else
    printf 'FAIL %s: exit %s\n%s\n' "$1" "$code" "$output"
    failed=1
  fi
}

compose "$tmp_dir/nothing.yaml" up --detach
agent=$(compose "$tmp_dir/nothing.yaml" ps --all --quiet kino-donor)

check isolated 0 '^OK .*relay is the only way out' 'labels: {test: isolated}'
check normal 1 '^FAIL .*way out through' 'networks: !override [normal]'
check plain-internal 1 '^FAIL .*Docker host' 'networks: !override [plain]'
check neighbour-open-port 0 '^WARNING .*is another container' 'environment: {HUB_RELAY: "relay:8443"}'
check neighbour-closed-port 0 '^WARNING .*is another container' 'environment: {HUB_RELAY: "relay:9000"}'
check webhook 0 '^WARNING .*WEBHOOK_PORT' 'environment: {WEBHOOK_PORT: "8099", WEBHOOK_TOKEN_FILE: /missing}'

docker --context "$context" logs "$agent" 2>&1 | grep -q 'Isolation check passed' || {
  printf 'FAIL agent: did not start in the isolated network\n'
  failed=1
}
docker --context "$context" network connect "${project}_normal" "$agent"

check two-networks 1 '^FAIL .*way out through' 'networks: [normal]'
check no-relay 1 '^FAIL .*not a VPN' '{networks: !override [normal], environment: {HUB_RELAY: "", HUB_URL: "https://192.0.2.1"}}'
check host-network 1 '^FAIL .*network_mode: host' '{networks: !reset [], network_mode: host}'
check root 1 '^FAIL .*runs as root' '{user: "0:0", environment: {ALLOW_ROOT: "true"}}'
check capability 1 '^FAIL .*has capabilities' 'cap_add: [NET_RAW]'
check new-rights 1 '^FAIL .*new rights' 'security_opt: !override []'
check no-seccomp 1 '^FAIL .*seccomp' 'security_opt: ["seccomp=unconfined"]'
check writable-root 1 '^FAIL .*root file system' 'read_only: false'
check writable-films 1 '^FAIL .*/media/movies is writable' 'volumes: ["movies:/media/movies"]'
check docker-socket 1 '^FAIL .*a socket of Docker' 'volumes: ["tv:/run/docker.sock:ro"]'
check no-landlock 1 '^FAIL .*Landlock' 'environment: {LANDLOCK: "off"}'
check database 0 '^WARNING .*password hashes' '{environment: {PLEX_DB: /plex/a.db}, volumes: ["tv:/plex:ro"]}'

stopped=
for _ in $(seq 45); do
  stopped=$(docker --context "$context" inspect --format '{{.State.Status}} {{.State.ExitCode}}' "$agent")
  [ "${stopped%% *}" = exited ] && break
  sleep 1
done
if [ "$stopped" = 'exited 1' ]; then
  printf 'PASS agent stops when it gets a second network\n'
else
  printf 'FAIL agent with a second network: %s\n' "$stopped"
  docker --context "$context" logs "$agent" 2>&1 | tail -n 20
  failed=1
fi
exit "$failed"
