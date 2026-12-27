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
paused=""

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
    container_name: $project.neighbour
    command: relay
    user: "1000:1000"
    environment:
      HUB_URL: https://hub.invalid:8443
    networks: [isolated]
  # A VPN container for setup B. Its tunnel leads nowhere and counts each packet as an error.
  vpn:
    image: alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e
    init: true
    cap_drop: [ALL]
    cap_add: [NET_ADMIN]
    networks: [vpn]
    command:
      - sh
      - -c
      - |
        ip link add wg0 type wireguard
        ip address add 10.8.0.2/32 dev wg0
        ip link set wg0 up
        ip route add 0.0.0.0/1 dev wg0
        ip route add 128.0.0.0/1 dev wg0
        exec sleep 3600
volumes:
  movies:
  tv:
  paused-state:
networks:
  vpn:
    internal: true
    driver_opts:
      com.docker.network.bridge.gateway_mode_ipv4: isolated
      com.docker.network.bridge.gateway_mode_ipv6: isolated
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

# By label, because "compose down" leaves what no service of its files uses.
# shellcheck disable=SC2329 # The trap calls it.
cleanup() {
  ours="label=com.docker.compose.project=$project"
  {
    docker --context "$context" ps --all --quiet --filter "$ours" |
      xargs docker --context "$context" rm --force
    docker --context "$context" network ls --quiet --filter "$ours" |
      xargs docker --context "$context" network rm
    docker --context "$context" volume ls --quiet --filter "$ours" |
      xargs docker --context "$context" volume rm
  } >/dev/null 2>&1 || true
  rm -r "$tmp_dir"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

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
vpn=$(compose "$tmp_dir/nothing.yaml" ps --all --quiet vpn)

# An agent in setup B that starts while it is paused. Later its VPN container gets another network.
cat > "$tmp_dir/paused.yaml" <<END
services:
  kino-donor:
    networks: !reset []
    network_mode: service:vpn
    environment: {HUB_RELAY: "", HUB_URL: "https://192.0.2.1"}
    volumes: ["paused-state:/state"]
END
calls_to_hub() {
  docker --context "$context" exec "$vpn" cat /sys/class/net/wg0/statistics/tx_errors
}
compose "$tmp_dir/paused.yaml" run --rm --no-deps -T kino-donor pause >/dev/null
paused=$(compose "$tmp_dir/paused.yaml" run --detach --no-deps kino-donor)
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
  docker --context "$context" logs "$paused" 2>&1 | grep -q 'Isolation check passed' && break
  sleep 2
done
calls_at_start=$(calls_to_hub)
docker --context "$context" exec "$vpn" sh -c \
  'ip link add link eth0 name mv0 type macvlan && ip address add 198.18.0.5/24 dev mv0 && ip link set mv0 up'
two_checks_later=$(($(date +%s) + 70))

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
check host-processes 1 '^FAIL .*pid: host' 'pid: host'
check host-memory 1 '^FAIL .*ipc: host' 'ipc: host'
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

while [ "$(date +%s)" -lt "$two_checks_later" ]; do
  sleep 1
done
calls=$(calls_to_hub)
warnings=$(docker --context "$context" logs "$paused" 2>&1 | grep -c 'WARNING .*can be reached directly' || true)
if [ "$calls_at_start" -gt 0 ] && [ "$calls" = "$calls_at_start" ] && [ "$warnings" = 1 ]; then
  printf 'PASS paused agent calls the hub only at its start and logs a new warning once\n'
else
  printf 'FAIL paused agent: %s packets to the hub at the start, %s later, %s warnings\n' \
    "$calls_at_start" "$calls" "$warnings"
  docker --context "$context" logs "$paused" 2>&1 | tail -n 20
  failed=1
fi
exit "$failed"
