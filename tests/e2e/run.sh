#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
SCRATCH=${E2E_SCRATCH:-$(mktemp -d)}
mkdir -p "$SCRATCH"

IMAGE=${1:-}
MODE=${2:-}
if [ -z "$IMAGE" ]; then
    printf 'usage: %s <image> [python]\n' "$0" >&2
    exit 2
fi
if [ -z "$MODE" ]; then
    case "$IMAGE" in
        python:3.12-alpine) MODE=python ;;
        *) MODE=rust ;;
    esac
fi
if [ "$MODE" != python ] && [ "$MODE" != rust ]; then
    printf 'agent mode must be python or rust\n' >&2
    exit 2
fi

DOCKER_CONTEXT=${DOCKER_CONTEXT:-$(docker context show)}
PREFIX=${E2E_NAME:-kino-donor-e2e}
RUN_ID="$$-$(date +%s)"
BASE="$PREFIX-$RUN_ID"
HUB="$BASE-hub"
AGENT="$BASE-agent"
RUNNER="$BASE-runner"
MEDIA="$BASE-media"
NET="$BASE-net"
AGENT_NET=$NET
RELAY="$BASE-relay"
ISOLATED_NET="$BASE-isolated"
HUB_RELAY=
PARANOID_MODE=false
MEDIA_VOL="$BASE-media-data"
CERT_VOL="$BASE-certs"
STATE_VOL="$BASE-state"
FIX_VOL="$BASE-fixtures"
OUTSIDE_VOL="$BASE-outside"
TOOLS_IMAGE="$BASE-tools"
CGROUP_HELPER="$BASE-cgroup-helper"
FD_HELPER="$BASE-fd-helper"
DELAY_HELPER="$BASE-delay-helper"
DEFAULTS_AGENT="$BASE-defaults-agent"
DEFAULTS_STATE_VOL="$BASE-defaults-state"
STRANGER_AGENT="$BASE-stranger-agent"
STRANGER_STATE_VOL="$BASE-stranger-state"
STRANGER_HUB="$BASE-stranger-hub"
STRANGER_CERT_VOL="$BASE-stranger-certs"
SECRET_HELPER="$BASE-secret-helper"
SECRET_VOL="$BASE-secret"
TOKEN="e2e-${RUN_ID}-token"
DONOR_AGENT=${DONOR_AGENT:-${E2E_DONOR_AGENT:-}}
RESULT=0
CLEANUP_FAILED=0
CLEANUP_DONE=0
READONLY_RANGE_OK=0
AGENT_NUMBER=0
LIBRARY=${E2E_SOAK_LIBRARY:-0}
RSS_IDLE_LIMIT=15000000
RSS_PEAK_LIMIT=25000000

case "$LIBRARY" in
    ''|*[!0-9]*)
        printf 'library size must be a number of files\n' >&2
        exit 2
        ;;
esac

docker_cmd() {
    docker --context "$DOCKER_CONTEXT" "$@"
}

cleanup_error() {
    case "$1" in
        *"No such"*|*"no such"*|*"not found"*|*"Not found"*) ;;
        *)
            CLEANUP_FAILED=1
            printf 'FAIL cleanup: %s\n' "$2" >&2
            ;;
    esac
    return 0
}

remove_container() {
    name=$1
    if ! error=$(docker_cmd rm -f "$name" 2>&1); then
        cleanup_error "$error" "$name"
    fi
    return 0
}

remove_volume() {
    name=$1
    if ! error=$(docker_cmd volume rm "$name" 2>&1); then
        cleanup_error "$error" "$name"
    fi
    return 0
}

remove_network() {
    name=$1
    if ! error=$(docker_cmd network rm "$name" 2>&1); then
        cleanup_error "$error" "$name"
    fi
    return 0
}

remove_image() {
    name=$1
    if ! error=$(docker_cmd image rm "$name" 2>&1); then
        cleanup_error "$error" "$name"
    fi
    return 0
}

cleanup() {
    if [ "$CLEANUP_DONE" = 1 ]; then
        return
    fi
    CLEANUP_DONE=1
    if docker_cmd inspect --format '{{.Id}}' "$AGENT" >/dev/null 2>&1; then
        check_agent_logs
    fi
    remove_container "$FD_HELPER"
    remove_container "$CGROUP_HELPER"
    remove_container "$DELAY_HELPER"
    remove_container "$SECRET_HELPER"
    remove_container "$DEFAULTS_AGENT"
    remove_container "$STRANGER_AGENT"
    remove_container "$STRANGER_HUB"
    remove_container "$AGENT"
    remove_container "$RUNNER"
    remove_container "$RELAY"
    remove_container "$HUB"
    remove_container "$MEDIA"
    remove_volume "$MEDIA_VOL"
    remove_volume "$CERT_VOL"
    remove_volume "$STATE_VOL"
    remove_volume "$FIX_VOL"
    remove_volume "$OUTSIDE_VOL"
    remove_volume "$DEFAULTS_STATE_VOL"
    remove_volume "$STRANGER_STATE_VOL"
    remove_volume "$STRANGER_CERT_VOL"
    remove_volume "$SECRET_VOL"
    remove_network "$ISOLATED_NET"
    remove_network "$NET"
    remove_image "$TOOLS_IMAGE"
    return 0
}

trap cleanup EXIT
trap 'exit 1' HUP INT TERM

die() {
    printf 'FAIL setup: %s\n' "$*" >&2
    exit 1
}

scenario() {
    if docker_cmd exec "$RUNNER" python3 /scenario.py "$@"; then
        return 0
    fi
    RESULT=1
    return 0
}

wait_hub() {
    hub=${1:-$HUB}
    count=0
    while [ "$count" -lt 90 ]; do
        if docker_cmd exec "$hub" python3 /hub.py --healthcheck >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
        count=$((count + 1))
    done
    return 1
}

restart_hub() {
    if ! docker_cmd restart "$HUB" >/dev/null 2>&1; then
        return 1
    fi
    wait_hub
}

logs_have_token() {
    LOG_TEXT=$(docker_cmd logs "$1" 2>&1) || return 2
    if printf '%s\n' "$LOG_TEXT" | grep -F -- "$TOKEN" >/dev/null 2>&1; then
        return 1
    fi
    return 0
}

check_agent_logs() {
    export_logs "$AGENT" "agent-$AGENT_NUMBER"
    rc=0
    logs_have_token "$AGENT" || rc=$?
    case "$rc" in
        0) ;;
        1)
            printf 'FAIL token absent from agent logs: token found\n'
            RESULT=1
            ;;
        *)
            printf 'FAIL token absent from agent logs: could not read logs\n'
            RESULT=1
            ;;
    esac
    return 0
}

export_logs() {
    docker_cmd logs "$1" 2>&1 | sed "s/$TOKEN/[redacted]/g" > "$SCRATCH/$2.log" || true
}

check_token_logs() {
    found=0
    for container in "$AGENT" "$HUB" "$RUNNER"; do
        rc=0
        logs_have_token "$container" || rc=$?
        if [ "$rc" -ne 0 ]; then
            found=1
        fi
    done
    if ! docker_cmd exec "$RUNNER" python3 /scenario.py token \
        --hub https://hub:8443 --ca /certs/ca.crt; then
        found=1
        RESULT=1
    fi
    if [ "$found" -ne 0 ]; then
        printf 'FAIL token absent from logs: token found or unreadable\n'
        RESULT=1
    else
        printf 'ok token absent from logs\n'
    fi
    export_logs "$AGENT" agent
    export_logs "$HUB" hub
    export_logs "$RUNNER" runner
    return 0
}

check_sigterm() {
    running=$(docker_cmd inspect --format '{{.State.Running}}' "$AGENT" 2>/dev/null || true)
    if [ "$running" != true ]; then
        printf 'FAIL SIGTERM stops agent within 10 s: agent is not running\n'
        RESULT=1
        return 0
    fi
    if ! docker_cmd exec "$RUNNER" python3 /scenario.py ready --live \
        --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json \
        --fixtures /fixtures; then
        printf 'FAIL SIGTERM stops agent within 10 s: no live transfer and idle tunnels\n'
        RESULT=1
        return 0
    fi
    if ! docker_cmd kill -s TERM "$AGENT" >/dev/null 2>&1; then
        printf 'FAIL SIGTERM stops agent within 10 s: could not signal agent\n'
        RESULT=1
        return 0
    fi
    started=$(date +%s)
    ended=0
    while :; do
        now=$(date +%s)
        if [ $((now - started)) -ge 10 ]; then
            break
        fi
        running=$(docker_cmd inspect --format '{{.State.Running}}' "$AGENT" 2>/dev/null || true)
        if [ "$running" = false ]; then
            ended=1
            break
        fi
        sleep 1
    done
    if [ "$ended" != 1 ]; then
        printf 'FAIL SIGTERM stops agent within 10 s: still running\n'
        RESULT=1
    else
        check_agent_logs
        printf 'ok SIGTERM stops agent within 10 s\n'
    fi
    return 0
}

check_readonly_diff() {
    if [ "$READONLY_RANGE_OK" != 1 ]; then
        printf 'FAIL rust root file system read-only: range check did not pass\n'
        RESULT=1
        return 0
    fi
    if ! diff_output=$(docker_cmd diff "$AGENT" 2>"$SCRATCH/readonly-diff-error.log"); then
        printf 'FAIL rust root file system read-only: docker diff failed\n'
        RESULT=1
        return 0
    fi
    changed=$(printf '%s\n' "$diff_output" | awk '
        NF && !($0 == "C /" || $0 == "A /media" || $0 == "A /outside" || $0 == "A /certs")')
    if [ -n "$changed" ]; then
        printf 'FAIL rust root file system read-only: container filesystem changed: %s\n' \
            "$(printf '%s' "$changed" | tr '\n' ';')"
        RESULT=1
    else
        printf 'ok rust root file system read-only\n'
    fi
    return 0
}

check_stats() {
    name=$1
    expected=$2
    output=${3:-}
    target=${4:-$AGENT}
    running=$(docker_cmd inspect --format '{{.State.Running}}' "$target" 2>/dev/null || true)
    if [ "$running" != true ]; then
        printf 'FAIL %s: agent is not running\n' "$name"
        RESULT=1
        return 0
    fi
    if [ -n "$output" ]; then
        set -- --output "$output"
    else
        set --
    fi
    deadline=$(($(date +%s) + ${STATS_WAIT:-45}))
    while :; do
        if stats_json=$(docker_cmd exec "$target" /kino-donor stats --json 2>"$SCRATCH/stats-error.log"); then
            if stats_result=$(docker_cmd exec "$RUNNER" python3 /scenario.py stats \
                --stats-json "$stats_json" --expect "$expected" --name "$name" "$@"); then
                printf '%s\n' "$stats_result"
                return 0
            fi
        elif grep -q '^usage: ' "$SCRATCH/stats-error.log"; then
            printf 'FAIL %s: agent has no stats command\n' "$name"
            RESULT=1
            return 0
        else
            stats_result="FAIL $name: stats --json failed"
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            printf '%s\n' "$stats_result"
            RESULT=1
            return 0
        fi
        sleep 1
    done
}

check_stats_connection() {
    check_stats 'rust stats serving' serving
    if ! docker_cmd stop -t 5 "$HUB" >/dev/null 2>&1; then
        printf 'FAIL rust stats not connected: hub did not stop\n'
        RESULT=1
        return 0
    fi
    check_stats 'rust stats not connected' not_connected
    if ! restart_hub; then
        printf 'FAIL rust stats serving again: hub did not restart\n'
        RESULT=1
        return 0
    fi
    check_stats 'rust stats serving again' serving
}

ffmpeg_runs() {
    docker_cmd top "$AGENT" -eo pid,comm 2>/dev/null | grep -q ' ffmpeg$'
}

wait_ffmpeg() {
    deadline=$(($(date +%s) + $2))
    while :; do
        if ffmpeg_runs; then found=yes; else found=no; fi
        if [ "$found" = "$1" ]; then
            return 0
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            return 1
        fi
        sleep 1
    done
}

check_pause() {
    slow=1
    docker_cmd exec -d "$RUNNER" sh /detached.sh slow-subs extract \
        --hub https://hub:8443 --ca /certs/ca.crt || slow=0
    if [ "$slow" = 0 ] || ! wait_ffmpeg yes 20; then
        printf 'FAIL rust pause ends ffmpeg: no ffmpeg was running\n'
        RESULT=1
        slow=0
    fi
    if ! docker_cmd exec "$AGENT" /kino-donor pause >/dev/null 2>&1; then
        printf 'FAIL rust pause: pause command failed\n'
        RESULT=1
        return 0
    fi
    if [ "$slow" = 1 ]; then
        if wait_ffmpeg no 10; then
            printf 'ok rust pause ends ffmpeg\n'
        else
            printf 'FAIL rust pause ends ffmpeg: still running after 10 s\n'
            RESULT=1
        fi
    fi
    scenario pause --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json
}

check_returning() {
    attempts=0
    while :; do
        attempts=$((attempts + 1))
        look_at_return
        if [ "$rounds" -gt 0 ] || [ "$attempts" -ge 4 ]; then
            break
        fi
        # The agent waits a random time of up to a minute. A short one is over before the second look.
        stop_agent || die 'active hours: could not stop agent for another look'
    done
    printf '%s\n' "$returning"
    case "$returning" in ok*) ;; *) RESULT=1 ;; esac
    if [ "$rounds" -gt 0 ] && [ -z "$problem" ]; then
        printf 'ok rust returning: healthy, no request to the hub, over after %s s (look %s)\n' \
            "$(($(date +%s) - returning_since))" "$attempts"
    else
        printf 'FAIL rust returning: %s\n' "${problem:-over before it could be checked, $attempts times}"
        RESULT=1
    fi
    check_stats 'rust stats serving in active hours' serving
    scenario serve --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json \
        --label 'rust active hours: '
}

look_at_return() {
    restart_hub || die 'active hours: hub did not restart'
    window=$(docker_cmd exec "$RUNNER" python3 -c '
import time
start = (int(time.time()) + 25) // 60 * 60 + 60
clock = lambda at: time.strftime("%H:%M", time.gmtime(at))
print(clock(start) + "-" + clock(start + 72000))') || die 'active hours: no window'
    create_agent 0 1000 "$window" || die 'could not start active-hours agent'
    check_stats 'rust stats outside hours' outside_hours
    returning=$(STATS_WAIT=100; check_stats 'rust stats returning' returning)
    returning_since=$(date +%s)
    rounds=0
    problem=
    while :; do
        healthy=yes
        docker_cmd exec "$AGENT" /kino-donor healthcheck >/dev/null 2>&1 || healthy=no
        seen=$(docker_cmd exec "$RUNNER" python3 /scenario.py unseen \
            --hub https://hub:8443 --ca /certs/ca.crt) || true
        if ! docker_cmd exec "$AGENT" /kino-donor stats 2>/dev/null | grep -q 'reason: returning'; then
            break
        fi
        rounds=$((rounds + 1))
        [ "$healthy" = yes ] || problem='not healthy'
        case "$seen" in ok*) ;; *) problem=$seen ;; esac
        if [ $(($(date +%s) - returning_since)) -gt 70 ]; then
            problem='still returning after 70 s'
            break
        fi
        sleep 1
    done
}

check_log_events() {
    if ! docker_cmd logs "$AGENT" 2>&1 | docker_cmd exec -i "$RUNNER" python3 /scenario.py log \
        --manifest /fixtures/manifest.json; then
        RESULT=1
    fi
    return 0
}

create_agent() {
    daily=$1
    rate=${2:-1000}
    hours=${3:-}
    AGENT_NUMBER=$((AGENT_NUMBER + 1))
    if [ "$MODE" = python ]; then
        docker_cmd create --name "$AGENT" --network "$NET" --network-alias agent \
            --volume "$MEDIA_VOL:/media:ro" --volume "$OUTSIDE_VOL:/outside:ro" --volume "$STATE_VOL:/state" \
            --volume "$CERT_VOL:/certs:ro" \
            -e HUB_URL=https://hub:8443 -e DONOR_TOKEN="$TOKEN" \
            -e SSL_CERT_FILE=/certs/ca.crt -e PROBE_CACHE=/state/probe.json \
            -e ALLOWLIST_CACHE=/state/allowlist.json -e STATE_DIR=/state \
            -e MOVIES_DIR=/media/movies -e TV_DIR=/media/tv -e EXCLUDE_DIRS=excluded \
            -e POOL_SIZE=8 -e MAX_ACTIVE_TRANSFERS=8 -e MAX_SUB_EXTRACTIONS=2 \
            -e HEARTBEAT_INTERVAL_SEC=10 -e RESCAN_INTERVAL_SEC=86400 \
            -e MTIME_CHECK_INTERVAL_SEC=3600 -e CATALOG_REFRESH_INTERVAL_SEC=300 \
            -e POOL_BACKOFF_BASE_SEC=0.2 -e POOL_BACKOFF_MAX_SEC=2 \
            -e AUTH_REVOKED_RETRY_SEC=5 -e PROBE_CACHE_FLUSH_EVERY=1 \
            -e PLEDGED_MBPS="$rate" -e RATE_LIMIT_ENABLED=1 -e LOG_LEVEL=INFO \
            --entrypoint python3 "$TOOLS_IMAGE" /donor_agent.py >/dev/null || return 1
        docker_cmd cp "$DONOR_AGENT" "$AGENT:/donor_agent.py" || return 1
    else
        set -- \
            --read-only \
            --cap-drop ALL \
            --security-opt no-new-privileges \
            --user 1000:1000 \
            --tmpfs /tmp:size=96m,nr_inodes=1024,noexec,nosuid,nodev \
            --memory 448m \
            --memory-swap 448m \
            --cpus 2.0 \
            --pids-limit 128
        if [ "${E2E_TRIGGERS:-0}" = 1 ]; then
            set -- "$@" -e JELLYFIN_DB=/outside/server/jellyfin.db \
                -e WEBHOOK_PORT=8099 -e WEBHOOK_TOKEN="$TOKEN-webhook"
        fi
        docker_cmd create --name "$AGENT" --network "$AGENT_NET" --network-alias agent \
            "$@" \
            --volume "$MEDIA_VOL:/media:ro" --volume "$OUTSIDE_VOL:/outside:ro" --volume "$STATE_VOL:/state" \
            --volume "$CERT_VOL:/certs:ro" \
            -e HUB_URL=https://hub:8443 -e DONOR_TOKEN="$TOKEN" \
            -e HUB_CA_FILE=/certs/ca.crt -e STATE_DIR=/state -e TMPDIR=/tmp \
            -e HUB_RELAY="$HUB_RELAY" -e PARANOID_MODE="$PARANOID_MODE" \
            -e CHILD_MEMORY_LIMIT_MB=320 \
            -e MOVIES_DIR=/media/movies -e TV_DIR=/media/tv -e EXCLUDE_DIRS=excluded \
            -e POOL_SIZE=8 -e MAX_ACTIVE_TRANSFERS=8 -e MAX_SUB_EXTRACTIONS=2 \
            -e HEARTBEAT_INTERVAL_SEC=10 -e RESCAN_INTERVAL_SEC=86400 \
            -e MTIME_CHECK_INTERVAL_SEC=3600 -e CATALOG_REFRESH_INTERVAL_SEC=300 \
            -e POOL_BACKOFF_BASE_SEC=0.2 -e POOL_BACKOFF_MAX_SEC=2 \
            -e AUTH_REVOKED_RETRY_SEC=5 -e PROBE_CACHE_FLUSH_EVERY=1 \
            -e PLEDGED_MBPS="$rate" -e RATE_LIMIT_ENABLED=1 -e LOG_LEVEL=INFO \
            -e DAILY_LIMIT_GB="$daily" -e MONTHLY_LIMIT_GB=0 -e TZ=UTC \
            -e ACTIVE_HOURS="$hours" \
            --entrypoint /kino-donor "$IMAGE" run >/dev/null || return 1
    fi
    docker_cmd start "$AGENT" >/dev/null || return 1
}

start_relay() {
    docker_cmd network create --internal \
        --opt com.docker.network.bridge.gateway_mode_ipv4=isolated \
        --opt com.docker.network.bridge.gateway_mode_ipv6=isolated "$ISOLATED_NET" >/dev/null || return 1
    docker_cmd create --name "$RELAY" --network "$ISOLATED_NET" --network-alias relay \
        --read-only --cap-drop ALL --security-opt no-new-privileges --user 1000:1000 \
        --memory 128m --memory-swap 128m --pids-limit 160 \
        -e HUB_URL=https://hub:8443 "$IMAGE" relay >/dev/null || return 1
    docker_cmd network connect "$NET" "$RELAY" || return 1
    docker_cmd start "$RELAY" >/dev/null || return 1
    AGENT_NET=$ISOLATED_NET
    HUB_RELAY=relay
    PARANOID_MODE=true
}

read_compose() {
    COMPOSE_ARGS=$(env -u PLEDGED_MBPS -u MAX_ACTIVE_TRANSFERS -u DAILY_LIMIT_GB \
        -u MONTHLY_LIMIT_GB -u ACTIVE_HOURS -u TZ \
        docker compose --env-file /dev/null -f "$SCRIPT_DIR/../../compose.yaml" config --format json \
        | docker_cmd exec -i "$RUNNER" python3 /compose_args.py) || return 1
    [ -n "$COMPOSE_ARGS" ]
}

# shellcheck disable=SC2016 # The shell in the container expands it.
make_secret() {
    docker_cmd volume create "$SECRET_VOL" >/dev/null || return 1
    docker_cmd run --rm --name "$SECRET_HELPER" --network none \
        --volume "$SECRET_VOL:/secret" -e E2E_DONOR_TOKEN="$TOKEN" --entrypoint sh "$TOOLS_IMAGE" \
        -c 'umask 077; printf "%s\n" "$E2E_DONOR_TOKEN" > /secret/donor_token; chown 1000:1000 /secret/donor_token; chmod 0400 /secret/donor_token'
}

create_compose_agent() {
    name=$1
    state=$2
    shift 2
    while IFS= read -r argument; do
        set -- "$@" "$argument"
    done <<EOF
$COMPOSE_ARGS
EOF
    docker_cmd volume create "$state" >/dev/null || return 1
    docker_cmd create --name "$name" --network "$NET" "$@" \
        --mount "type=volume,source=$MEDIA_VOL,target=/media/movies,volume-subpath=movies,readonly" \
        --mount "type=volume,source=$MEDIA_VOL,target=/media/tv,volume-subpath=tv,readonly" \
        --volume "$state:/state" --volume "$SECRET_VOL:/run/secrets:ro" \
        "$IMAGE" >/dev/null || return 1
    docker_cmd start "$name" >/dev/null
}

process_of() {
    docker_cmd inspect --format '{{.State.Pid}} {{.State.StartedAt}}' "$1" 2>/dev/null
}

check_same_process() {
    age=$(($(date +%s) - $4))
    if [ "$age" -lt 30 ]; then
        sleep $((30 - age))
    fi
    restarts=$(docker_cmd inspect --format '{{.RestartCount}}' "$2" 2>/dev/null || true)
    running=$(docker_cmd inspect --format '{{.State.Running}}' "$2" 2>/dev/null || true)
    if [ "$running" = true ] && [ "$restarts" = 0 ] && [ "$(process_of "$2")" = "$3" ]; then
        printf 'ok %s\n' "$1"
    else
        printf 'FAIL %s: running=%s restarts=%s last exit=%s\n' "$1" "$running" "$restarts" \
            "$(docker_cmd inspect --format '{{.State.ExitCode}}' "$2" 2>/dev/null || true)"
        RESULT=1
    fi
    return 0
}

check_clean_stop() {
    docker_cmd stop -t 10 "$2" >/dev/null 2>&1 || true
    export_logs "$2" "$3"
    code=$(docker_cmd inspect --format '{{.State.ExitCode}}' "$2" 2>/dev/null || true)
    if [ "$code" = 0 ] && tail -n 1 "$SCRATCH/$3.log" | grep -q 'Donor agent stopped cleanly$'; then
        printf 'ok %s\n' "$1"
    else
        printf 'FAIL %s: exit code %s\n' "$1" "$code"
        RESULT=1
    fi
    if ! logs_have_token "$2"; then
        printf 'FAIL token absent from %s logs: token found or unreadable\n' "$3"
        RESULT=1
    fi
    return 0
}

start_stranger() {
    docker_cmd create --name "$STRANGER_HUB" --network "$NET" --network-alias stranger \
        --volume "$STRANGER_CERT_VOL:/certs" \
        -e E2E_DONOR_TOKEN="$TOKEN" -e E2E_CERT_DIR=/certs -e E2E_HUB_HOST=stranger \
        --entrypoint python3 "$TOOLS_IMAGE" /hub.py >/dev/null || return 1
    docker_cmd cp "$SCRIPT_DIR/hub.py" "$STRANGER_HUB:/hub.py" || return 1
    docker_cmd start "$STRANGER_HUB" >/dev/null || return 1
    wait_hub "$STRANGER_HUB" || return 1
    create_compose_agent "$STRANGER_AGENT" "$STRANGER_STATE_VOL" \
        --env=HUB_URL=https://stranger:8443 || return 1
    STRANGER_STARTED=$(date +%s)
    STRANGER_PROCESS=$(process_of "$STRANGER_AGENT")
}

check_stranger() {
    check_same_process 'unknown certificate: agent stays up' "$STRANGER_AGENT" \
        "$STRANGER_PROCESS" "$STRANGER_STARTED"
    export_logs "$STRANGER_AGENT" stranger
    if grep -Eiq '(WARN|ERROR) .*(certificate|connection)' "$SCRATCH/stranger.log"; then
        printf 'ok unknown certificate: refusal in the log\n'
    else
        printf 'FAIL unknown certificate: refusal in the log: no certificate or connection error\n'
        RESULT=1
    fi
    attempts=$(docker_cmd logs "$STRANGER_HUB" 2>&1 | grep -c 'mock hub connection failed' || true)
    if [ "$attempts" -gt 0 ]; then
        printf 'ok unknown certificate: agent reached the hub\n'
    else
        printf 'FAIL unknown certificate: agent reached the hub: no refused handshake\n'
        RESULT=1
    fi
    scenario unseen --hub https://stranger:8443 --ca /certs-stranger/ca.crt \
        --label 'unknown certificate: '
    wait_time=$((125 - $(date +%s) + STRANGER_STARTED))
    if [ "$wait_time" -gt 0 ]; then
        sleep "$wait_time"
    fi
    check_stats 'unknown certificate: stats not connected' not_connected '' "$STRANGER_AGENT"
    check_clean_stop 'unknown certificate: agent stops cleanly' "$STRANGER_AGENT" stranger
}

check_defaults() {
    label='compose defaults: '
    extra=movies/excluded/hidden.mkv
    restart_hub || die 'compose defaults: hub did not restart'
    create_compose_agent "$DEFAULTS_AGENT" "$DEFAULTS_STATE_VOL" \
        --env=HUB_URL=https://hub:8443 --env=HUB_CA_FILE=/certs/ca.crt \
        --volume="$CERT_VOL:/certs:ro" || die 'could not start the agent with compose defaults'
    defaults_started=$(date +%s)
    defaults_process=$(process_of "$DEFAULTS_AGENT")
    scenario initial --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json \
        --label "$label" --extra "$extra"
    check_stats "${label}stats serving" serving '' "$DEFAULTS_AGENT"
    if restart_hub; then
        scenario restart --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json \
            --label "$label" --wait 150
    else
        printf 'FAIL %shub restart: hub did not become healthy\n' "$label"
        RESULT=1
    fi
    if ! docker_cmd logs "$DEFAULTS_AGENT" 2>&1 | docker_cmd exec -i "$RUNNER" python3 /scenario.py log \
        --manifest /fixtures/manifest.json --label "$label" --extra "$extra"; then
        RESULT=1
    fi
    check_same_process "${label}agent stays up" "$DEFAULTS_AGENT" "$defaults_process" "$defaults_started"
    check_clean_stop "${label}agent stops cleanly" "$DEFAULTS_AGENT" defaults
}

stop_agent() {
    if ! docker_cmd inspect --format '{{.Id}}' "$AGENT" >/dev/null 2>&1; then
        return 0
    fi
    docker_cmd stop -t 5 "$AGENT" >/dev/null 2>&1 || true
    check_agent_logs
    if docker_cmd rm "$AGENT" >/dev/null 2>&1; then
        return 0
    fi
    return 1
}

create_metrics_helpers() {
    docker_cmd create --name "$CGROUP_HELPER" --cgroupns host --user 0:0 \
        --volume /sys/fs/cgroup:/sys/fs/cgroup:ro \
        --entrypoint sh "$TOOLS_IMAGE" -c 'while :; do sleep 3600; done' >/dev/null || return 1
    docker_cmd cp "$SCRIPT_DIR/metrics.py" "$CGROUP_HELPER:/metrics.py" || return 1
    docker_cmd start "$CGROUP_HELPER" >/dev/null || return 1

    docker_cmd create --name "$FD_HELPER" --pid "container:$AGENT" \
        --cap-add SYS_PTRACE --user 0:0 \
        --entrypoint sh "$TOOLS_IMAGE" -c 'while :; do sleep 3600; done' >/dev/null || return 1
    docker_cmd cp "$SCRIPT_DIR/metrics.py" "$FD_HELPER:/metrics.py" || return 1
    docker_cmd start "$FD_HELPER" >/dev/null || return 1
    return 0
}

metric_field() {
    printf '%s\n' "$metrics_text" | awk -F= -v key="$1" '$1 == key { print $2; exit }'
}

read_metrics() {
    agent_id=$(docker_cmd inspect --format '{{.Id}}' "$AGENT" 2>/dev/null) || {
        printf 'FAIL soak metrics: could not inspect agent\n'
        RESULT=1
        return 1
    }
    if ! metrics_text=$(docker_cmd exec "$CGROUP_HELPER" python3 /metrics.py cgroup "$agent_id" 2>"$SCRATCH/cgroup-error.log"); then
        printf 'FAIL soak metrics: cgroup values unreadable\n'
        RESULT=1
        return 1
    fi
    METRIC_TOTAL=$(metric_field memory_total)
    METRIC_ANON=$(metric_field memory_anon)
    METRIC_PEAK=$(metric_field memory_peak)
    METRIC_CPU=$(metric_field cpu_usage)
    METRIC_CACHE=$(metric_field memory_cache)
    for metric_value in "$METRIC_TOTAL" "$METRIC_ANON" "$METRIC_PEAK" "$METRIC_CPU" "$METRIC_CACHE"; do
        case "$metric_value" in
            ''|*[!0-9]*)
                printf 'FAIL soak metrics: invalid cgroup value\n'
                RESULT=1
                return 1
                ;;
        esac
    done
    METRIC_USED=$((METRIC_TOTAL - METRIC_CACHE))
    return 0
}

read_open_files() {
    if ! open_count=$(docker_cmd exec "$FD_HELPER" python3 /metrics.py fd 2>"$SCRATCH/fd-error.log"); then
        printf 'FAIL soak open files: /proc/1/fd unreadable\n'
        RESULT=1
        return 1
    fi
    case "$open_count" in
        ''|*[!0-9]*)
            printf 'FAIL soak open files: invalid descriptor count\n'
            RESULT=1
            return 1
            ;;
    esac
    OPEN_COUNT=$open_count
    return 0
}

read_rss() {
    if ! metrics_text=$(docker_cmd exec "$FD_HELPER" python3 /metrics.py rss 2>"$SCRATCH/rss-error.log"); then
        printf 'FAIL soak RSS: /proc/1/status unreadable\n'
        RESULT=1
        return 1
    fi
    METRIC_RSS=$(metric_field rss)
    METRIC_HWM=$(metric_field rss_peak)
    for metric_value in "$METRIC_RSS" "$METRIC_HWM"; do
        case "$metric_value" in
            ''|*[!0-9]*)
                printf 'FAIL soak RSS: invalid value\n'
                RESULT=1
                return 1
                ;;
        esac
    done
    return 0
}

judge_rss() {
    if [ "$MODE" = python ]; then
        printf 'ok soak %s: %s bytes (budget %s, not judged for Python)\n' "$1" "$2" "$3"
    elif [ "$2" -lt "$3" ]; then
        printf 'ok soak %s: %s bytes (budget %s)\n' "$1" "$2" "$3"
    else
        printf 'FAIL soak %s: %s bytes (budget %s)\n' "$1" "$2" "$3"
        RESULT=1
    fi
}

make_library() {
    run_delay_helper "python3 -c '
import os
for number in range($LIBRARY):
    show = \"Example Show %03d\" % (number // 20)
    folder = \"/media/tv/\" + show + \"/Season 01\"
    os.makedirs(folder, exist_ok=True)
    os.link(\"/media/movies/film.mkv\", \"%s/%s - S01E%02d.mkv\" % (folder, show, number % 20 + 1))
'"
}

progress_value() {
    printf '%s\n' "$1" | awk -v column="$2" 'NF >= column { print $column; exit }'
}

show_soak_log() {
    docker_cmd exec "$RUNNER" cat /fixtures/soak-load.log > "$SCRATCH/soak-load.log" 2>/dev/null || true
}

run_delay_helper() {
    script=$1
    docker_cmd create --name "$DELAY_HELPER" --network none \
        --volume "$MEDIA_VOL:/media" --entrypoint sh "$TOOLS_IMAGE" -c "$script" >/dev/null || return 1
    docker_cmd start "$DELAY_HELPER" >/dev/null || return 1
    rc=$(docker_cmd wait "$DELAY_HELPER") || return 1
    docker_cmd rm -f "$DELAY_HELPER" >/dev/null 2>&1 || true
    [ "$rc" = 0 ]
}

# shellcheck disable=SC2016 # The shell in the container expands it.
make_delay_files() {
    run_delay_helper 'mkdir -p /media/movies/scan-delay
i=0
while [ "$i" -lt 3000 ]; do
    ln /media/movies/film.mkv "/media/movies/scan-delay/$i.mkv" || exit 1
    i=$((i + 1))
done'
}

# shellcheck disable=SC2016 # The shell in the container expands it.
clear_delay_files() {
    run_delay_helper 'if [ -d /media/movies/scan-delay ]; then
i=0
while [ "$i" -lt 3000 ]; do
    if [ -e "/media/movies/scan-delay/$i.mkv" ]; then
        unlink "/media/movies/scan-delay/$i.mkv" || exit 1
    fi
    i=$((i + 1))
done
rmdir /media/movies/scan-delay || exit 1
fi'
}

run_soak() {
    soak_seconds=${E2E_SOAK_SECONDS:-300}
    streams=${E2E_SOAK_STREAMS:-8}
    case "$soak_seconds" in
        ''|*[!0-9]*) die 'soak seconds must be a positive integer' ;;
    esac
    case "$streams" in
        ''|*[!0-9]*) die 'soak streams must be a positive integer' ;;
    esac
    if [ "$soak_seconds" -le 0 ] || [ "$streams" -le 0 ] || [ "$streams" -gt 64 ]; then
        die 'soak seconds must be positive and streams must be 1..64'
    fi
    if ! create_metrics_helpers; then
        die 'could not start metric helpers'
    fi
    if ! read_metrics; then
        exit 1
    fi
    if ! read_open_files; then
        exit 1
    fi
    idle_total=$METRIC_TOTAL
    idle_anon=$METRIC_ANON
    idle_used=$METRIC_USED
    peak_used=$METRIC_USED
    peak_total=$METRIC_PEAK
    peak_anon=$METRIC_ANON
    open_start=$OPEN_COUNT
    if ! read_rss; then
        exit 1
    fi
    idle_rss=$METRIC_RSS
    idle_hwm=$METRIC_HWM
    cpu_start=$METRIC_CPU
    printf 'ok soak setup: idle total=%s anon=%s bytes\n' "$idle_total" "$idle_anon"
    if ! docker_cmd exec -d "$RUNNER" sh /detached.sh soak-load soak \
        --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json \
        --fixtures /fixtures --duration "$soak_seconds" --streams "$streams"; then
        die 'could not start soak load'
    fi
    started=$(date +%s)
    while :; do
        now=$(date +%s)
        if [ $((now - started)) -ge "$soak_seconds" ]; then
            break
        fi
        if docker_cmd exec "$RUNNER" test -f /fixtures/soak-load.rc >/dev/null 2>&1; then
            printf 'FAIL soak load: finished before duration\n'
            show_soak_log
            exit 1
        fi
        sleep 5
        if ! read_metrics; then
            exit 1
        fi
        total=$METRIC_TOTAL
        anon=$METRIC_ANON
        if [ "$total" -gt "$peak_total" ]; then peak_total=$total; fi
        if [ "$METRIC_PEAK" -gt "$peak_total" ]; then peak_total=$METRIC_PEAK; fi
        if [ "$anon" -gt "$peak_anon" ]; then peak_anon=$anon; fi
        if [ "$METRIC_USED" -gt "$peak_used" ]; then peak_used=$METRIC_USED; fi
        progress=$(docker_cmd exec "$RUNNER" cat /fixtures/soak-progress 2>/dev/null || true)
        bytes=$(progress_value "$progress" 1)
        printf 'soak sample: total=%s anon=%s transferred=%s\n' "$total" "$anon" "$bytes"
    done
    count=0
    while [ "$count" -lt 90 ]; do
        if docker_cmd exec "$RUNNER" test -f /fixtures/soak-load.rc >/dev/null 2>&1; then
            break
        fi
        sleep 1
        count=$((count + 1))
    done
    if ! docker_cmd exec "$RUNNER" test -f /fixtures/soak-load.rc >/dev/null 2>&1; then
        printf 'FAIL soak load: did not finish\n'
        show_soak_log
        exit 1
    fi
    if ! docker_cmd exec "$RUNNER" test -f /fixtures/soak-done >/dev/null 2>&1; then
        printf 'FAIL soak load: completion marker is missing\n'
        show_soak_log
        exit 1
    fi
    if ! load_rc=$(docker_cmd exec "$RUNNER" cat /fixtures/soak-load.rc 2>/dev/null); then
        printf 'FAIL soak load: exit status is unreadable\n'
        show_soak_log
        exit 1
    fi
    if ! progress=$(docker_cmd exec "$RUNNER" cat /fixtures/soak-progress 2>/dev/null); then
        printf 'FAIL soak load: progress is unreadable\n'
        show_soak_log
        exit 1
    fi
    final_bytes=$(progress_value "$progress" 1)
    final_requests=$(progress_value "$progress" 2)
    errors=$(progress_value "$progress" 3)
    for progress_number in "$final_bytes" "$final_requests" "$errors" "$load_rc"; do
        case "$progress_number" in
            ''|*[!0-9]*)
                printf 'FAIL soak load: invalid progress or exit status\n'
                show_soak_log
                exit 1
                ;;
        esac
    done
    if ! read_metrics; then
        exit 1
    fi
    if ! read_open_files; then
        exit 1
    fi
    if ! read_rss; then
        exit 1
    fi
    cpu_end=$METRIC_CPU
    final_total=$METRIC_TOTAL
    final_anon=$METRIC_ANON
    final_peak=$METRIC_PEAK
    open_end=$OPEN_COUNT
    if [ "$final_total" -gt "$peak_total" ]; then peak_total=$final_total; fi
    if [ "$final_peak" -gt "$peak_total" ]; then peak_total=$final_peak; fi
    if [ "$final_anon" -gt "$peak_anon" ]; then peak_anon=$final_anon; fi
    if [ "$METRIC_USED" -gt "$peak_used" ]; then peak_used=$METRIC_USED; fi
    if [ "$load_rc" -ne 0 ] || [ "$errors" -ne 0 ] || [ "$final_bytes" -le 0 ] || [ "$final_requests" -le 0 ]; then
        printf 'FAIL soak load: rc=%s bytes=%s requests=%s errors=%s\n' \
            "$load_rc" "$final_bytes" "$final_requests" "$errors"
        show_soak_log
        exit 1
    fi
    if [ "$cpu_end" -le "$cpu_start" ]; then
        printf 'FAIL soak CPU: usage counter did not advance\n'
        exit 1
    fi
    printf 'ok soak load\n'
    cpu_delta=$((cpu_end - cpu_start))
    cpu_per=$(awk -v cpu="$cpu_delta" -v bytes="$final_bytes" 'BEGIN { printf "%.3f", (cpu / 1000000.0) / (bytes / 100000000.0) }')
    printf 'ok soak idle memory: total=%s anon=%s bytes\n' "$idle_total" "$idle_anon"
    printf 'ok soak peak memory: total=%s anon=%s bytes high-water=%s\n' "$peak_total" "$peak_anon" "$final_peak"
    printf 'ok soak memory without file cache: idle=%s peak=%s bytes\n' "$idle_used" "$peak_used"
    printf 'ok soak RSS: idle=%s end=%s high-water before load=%s after load=%s bytes\n' \
        "$idle_rss" "$METRIC_RSS" "$idle_hwm" "$METRIC_HWM"
    judge_rss "idle RSS, $LIBRARY extra files" "$idle_rss" "$RSS_IDLE_LIMIT"
    judge_rss "peak RSS, $streams streams" "$METRIC_HWM" "$RSS_PEAK_LIMIT"
    printf 'ok soak CPU per 100 MB/s: %s CPU seconds\n' "$cpu_per"
    printf 'ok soak open files: start=%s end=%s\n' "$open_start" "$open_end"
    return 0
}

if [ "$MODE" = python ]; then
    if [ -z "$DONOR_AGENT" ] || [ ! -f "$DONOR_AGENT" ]; then
        die "donor agent not found: $DONOR_AGENT"
    fi
    TOOLS_BASE=$IMAGE
else
    TOOLS_BASE=${E2E_TOOLS_BASE:-python:3.12-alpine@sha256:3ed2b2d6f92e4b4fce1ae0ea0e6759f05799626387ec288962e947565ab7d3dc}
fi

# shellcheck disable=SC2016 # Docker expands it.
printf '%s\n' \
    'ARG BASE_IMAGE' \
    'FROM ${BASE_IMAGE}' \
    'RUN apk add --no-cache ffmpeg openssl' \
    | docker_cmd build -f - -t "$TOOLS_IMAGE" --build-arg "BASE_IMAGE=$TOOLS_BASE" "$SCRIPT_DIR" \
    || die 'could not build the tools image'

docker_cmd volume create "$MEDIA_VOL" >/dev/null || die 'could not create media volume'
docker_cmd volume create "$CERT_VOL" >/dev/null || die 'could not create certificate volume'
docker_cmd volume create "$STATE_VOL" >/dev/null || die 'could not create state volume'
docker_cmd volume create "$FIX_VOL" >/dev/null || die 'could not create fixtures volume'
docker_cmd volume create "$STRANGER_CERT_VOL" >/dev/null || die 'could not create certificate volume'
docker_cmd volume create "$OUTSIDE_VOL" >/dev/null || die 'could not create outside volume'
docker_cmd network create --internal "$NET" >/dev/null || die 'could not create isolated network'

docker_cmd create --name "$MEDIA" --network none \
    --volume "$MEDIA_VOL:/media" --volume "$FIX_VOL:/fixtures" --volume "$STATE_VOL:/state" \
    --volume "$OUTSIDE_VOL:/outside" --entrypoint sh "$TOOLS_IMAGE" /media.sh >/dev/null || die 'could not create media container'
docker_cmd cp "$SCRIPT_DIR/media.sh" "$MEDIA:/media.sh" || die 'could not copy media generator'
docker_cmd start "$MEDIA" >/dev/null || die 'could not start media generator'
media_rc=$(docker_cmd wait "$MEDIA") || die 'media generator did not finish'
[ "$media_rc" = 0 ] || die "media generator exited $media_rc"
if [ "$LIBRARY" -gt 0 ]; then
    make_library || die 'could not create the library'
fi

docker_cmd create --name "$HUB" --network "$NET" --network-alias hub \
    --volume "$CERT_VOL:/certs" --volume "$FIX_VOL:/fixtures:ro" \
    -e E2E_DONOR_TOKEN="$TOKEN" -e E2E_CERT_DIR=/certs -e E2E_HUB_HOST=hub \
    --entrypoint python3 "$TOOLS_IMAGE" /hub.py >/dev/null || die 'could not create hub container'
docker_cmd cp "$SCRIPT_DIR/hub.py" "$HUB:/hub.py" || die 'could not copy mock hub'
docker_cmd start "$HUB" >/dev/null || die 'could not start mock hub'
wait_hub || die 'mock hub did not become healthy'

docker_cmd create --name "$RUNNER" --network "$NET" --network-alias runner \
    --volume "$CERT_VOL:/certs:ro" --volume "$FIX_VOL:/fixtures" \
    --volume "$STRANGER_CERT_VOL:/certs-stranger:ro" \
    --entrypoint sh "$TOOLS_IMAGE" -c 'while :; do sleep 3600; done' >/dev/null || die 'could not create scenario container'
docker_cmd cp "$SCRIPT_DIR/scenario.py" "$RUNNER:/scenario.py" || die 'could not copy scenario'
docker_cmd cp "$SCRIPT_DIR/compose_args.py" "$RUNNER:/compose_args.py" || die 'could not copy the compose reader'
docker_cmd cp "$SCRIPT_DIR/detached.sh" "$RUNNER:/detached.sh" || die 'could not copy detached runner'
docker_cmd start "$RUNNER" >/dev/null || die 'could not start scenario container'

if [ "$MODE" = rust ] && [ "${E2E_SOAK:-0}" != 1 ]; then
    read_compose || die 'could not read compose.yaml'
    make_secret || die 'could not create the token file'
    start_stranger || die 'could not start the agent with an unknown certificate'
fi

if [ "${E2E_RELAY:-0}" = 1 ]; then
    start_relay || die 'could not start the relay'
fi
create_agent 0 || die 'could not start donor agent'
if ! docker_cmd exec "$RUNNER" python3 /scenario.py ready --library "$LIBRARY" \
    --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json; then
    die 'donor agent did not become ready'
fi

if [ "${E2E_SOAK:-0}" = 1 ]; then
    run_soak
else
    scenario initial --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json

    if [ "$MODE" = rust ]; then
        if docker_cmd exec "$RUNNER" python3 /scenario.py readonly \
            --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json; then
            READONLY_RANGE_OK=1
        else
            RESULT=1
        fi
    fi

    if restart_hub; then
        scenario restart --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json
    else
        printf 'FAIL hub restart: hub did not become healthy\n'
        RESULT=1
    fi

    if [ "$MODE" = rust ]; then
        check_stats 'rust stats running' running
        check_stats_connection
        scenario version --hub https://hub:8443 --ca /certs/ca.crt \
            --agent-version "$(docker_cmd exec "$AGENT" /kino-donor version 2>/dev/null || true)"
        check_pause
        check_stats 'rust offline by owner' owner

        if ! restart_hub; then
            printf 'FAIL rust resume: hub did not restart\n'
            RESULT=1
        elif docker_cmd exec "$AGENT" /kino-donor resume >/dev/null 2>&1; then
            scenario resume --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json
        else
            printf 'FAIL rust resume: resume command failed\n'
            RESULT=1
        fi

        check_log_events
        stop_agent || die 'could not stop agent for restart check'
        make_delay_files || die 'could not add first-scan delay files'
        if ! restart_hub; then
            die 'rust restart before first scan: hub did not restart'
        fi
        create_agent 0 || die 'could not restart donor agent'
        scenario early --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json

        stop_agent || die 'could not stop agent for quota check'
        clear_delay_files || die 'could not remove first-scan delay files'
        if ! restart_hub; then
            die 'rust daily quota cuts transfer: hub did not restart'
        fi
        create_agent 0.1 || die 'could not start quota agent'
        check_stats 'rust stats quota running' running /fixtures/quota-prior-day-bytes
        if ! docker_cmd exec "$RUNNER" python3 /scenario.py ready \
            --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json; then
            die 'quota agent did not become ready'
        fi
        if docker_cmd exec "$RUNNER" test -f /fixtures/quota-prior-day-bytes >/dev/null 2>&1; then
            scenario quota --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json \
                --quota-limit 100000000 --prior-day-bytes-file /fixtures/quota-prior-day-bytes
        else
            printf 'FAIL rust daily quota cuts transfer: prior stats unavailable\n'
            RESULT=1
        fi
        check_stats 'rust stats quota' daily_quota

        stop_agent || die 'could not stop agent for active-hours check'
        check_returning
    else
        printf 'ok rust pause (skipped for Python)\n'
        printf 'ok rust resume (skipped for Python)\n'
        printf 'ok rust daily quota (skipped for Python)\n'
        printf 'ok rust restart before first scan (skipped for Python)\n'
        printf 'ok rust root file system read-only (skipped for Python)\n'
    fi

    stop_agent || die 'could not stop agent before SIGTERM check'
    create_agent 0 10 || die 'could not start SIGTERM agent'
    if ! docker_cmd exec "$RUNNER" python3 /scenario.py ready \
        --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json; then
        die 'SIGTERM agent did not become ready'
    fi
    if ! docker_cmd exec -d "$RUNNER" sh /detached.sh sigterm-transfer transfer \
        --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json \
        --fixtures /fixtures; then
        die 'could not start live transfer'
    fi
    check_sigterm
    if [ "$MODE" = rust ]; then
        check_readonly_diff
    fi
    check_token_logs
    if [ "$MODE" = rust ]; then
        check_defaults
        check_stranger
    fi
fi

cleanup
trap - EXIT
if [ "$CLEANUP_FAILED" = 1 ]; then
    RESULT=1
fi
exit "$RESULT"
