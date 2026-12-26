#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
SCRATCH=${E2E_SCRATCH:-/tmp/kd-e2e}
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

DOCKER_CONTEXT=${DOCKER_CONTEXT:-default}
PREFIX=${E2E_NAME:-kino-donor-e2e}
RUN_ID="$$-$(date +%s)"
BASE="$PREFIX-$RUN_ID"
HUB="$BASE-hub"
AGENT="$BASE-agent"
RUNNER="$BASE-runner"
MEDIA="$BASE-media"
NET="$BASE-net"
MEDIA_VOL="$BASE-media-data"
CERT_VOL="$BASE-certs"
STATE_VOL="$BASE-state"
FIX_VOL="$BASE-fixtures"
OUTSIDE_VOL="$BASE-outside"
TOOLS_IMAGE="$BASE-tools"
TOKEN="e2e-${RUN_ID}-token"
DONOR_AGENT=${E2E_DONOR_AGENT:-donor_agent.py}
STATUS=0
CLEANUP_FAILED=0
CLEANUP_DONE=0
HUB_CREATED=0
AGENT_CREATED=0
RUNNER_CREATED=0
MEDIA_CREATED=0
NET_CREATED=0
MEDIA_VOL_CREATED=0
CERT_VOL_CREATED=0
STATE_VOL_CREATED=0
FIX_VOL_CREATED=0
OUTSIDE_VOL_CREATED=0
TOOLS_CREATED=0

docker_cmd() {
    docker --context "$DOCKER_CONTEXT" "$@"
}

cleanup() {
    if [ "$CLEANUP_DONE" = 1 ]; then
        return
    fi
    CLEANUP_DONE=1
    if [ "$AGENT_CREATED" = 1 ]; then
        if docker_cmd rm -f "$AGENT" >/dev/null 2>&1; then AGENT_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$AGENT" >&2; fi
    fi
    if [ "$RUNNER_CREATED" = 1 ]; then
        if docker_cmd rm -f "$RUNNER" >/dev/null 2>&1; then RUNNER_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$RUNNER" >&2; fi
    fi
    if [ "$HUB_CREATED" = 1 ]; then
        if docker_cmd rm -f "$HUB" >/dev/null 2>&1; then HUB_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$HUB" >&2; fi
    fi
    if [ "$MEDIA_CREATED" = 1 ]; then
        if docker_cmd rm -f "$MEDIA" >/dev/null 2>&1; then MEDIA_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$MEDIA" >&2; fi
    fi
    if [ "$MEDIA_VOL_CREATED" = 1 ]; then
        if docker_cmd volume rm "$MEDIA_VOL" >/dev/null 2>&1; then MEDIA_VOL_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$MEDIA_VOL" >&2; fi
    fi
    if [ "$CERT_VOL_CREATED" = 1 ]; then
        if docker_cmd volume rm "$CERT_VOL" >/dev/null 2>&1; then CERT_VOL_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$CERT_VOL" >&2; fi
    fi
    if [ "$STATE_VOL_CREATED" = 1 ]; then
        if docker_cmd volume rm "$STATE_VOL" >/dev/null 2>&1; then STATE_VOL_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$STATE_VOL" >&2; fi
    fi
    if [ "$FIX_VOL_CREATED" = 1 ]; then
        if docker_cmd volume rm "$FIX_VOL" >/dev/null 2>&1; then FIX_VOL_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$FIX_VOL" >&2; fi
    fi
    if [ "$OUTSIDE_VOL_CREATED" = 1 ]; then
        if docker_cmd volume rm "$OUTSIDE_VOL" >/dev/null 2>&1; then OUTSIDE_VOL_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$OUTSIDE_VOL" >&2; fi
    fi
    if [ "$NET_CREATED" = 1 ]; then
        if docker_cmd network rm "$NET" >/dev/null 2>&1; then NET_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$NET" >&2; fi
    fi
    if [ "$TOOLS_CREATED" = 1 ]; then
        if docker_cmd image rm "$TOOLS_IMAGE" >/dev/null 2>&1; then TOOLS_CREATED=0; else CLEANUP_FAILED=1; printf 'FAIL cleanup: %s\n' "$TOOLS_IMAGE" >&2; fi
    fi
}

trap cleanup EXIT
trap 'exit 1' INT TERM

die() {
    printf 'FAIL setup: %s\n' "$*" >&2
    exit 1
}

scenario() {
    if docker_cmd exec "$RUNNER" python3 /scenario.py "$@"; then
        return 0
    fi
    STATUS=1
    return 0
}

wait_hub() {
    count=0
    while [ "$count" -lt 90 ]; do
        if docker_cmd exec "$HUB" python3 /hub.py --healthcheck >/dev/null 2>&1; then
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

stop_agent() {
    if [ "$AGENT_CREATED" != 1 ]; then
        return 0
    fi
    docker_cmd stop -t 5 "$AGENT" >/dev/null 2>&1 || true
    if docker_cmd rm "$AGENT" >/dev/null 2>&1; then
        AGENT_CREATED=0
        return 0
    fi
    return 1
}

create_agent() {
    daily=$1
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
            -e PLEDGED_MBPS=1000 -e RATE_LIMIT_ENABLED=1 -e LOG_LEVEL=INFO \
            --entrypoint python3 "$TOOLS_IMAGE" /donor_agent.py >/dev/null || return 1
        AGENT_CREATED=1
        docker_cmd cp "$DONOR_AGENT" "$AGENT:/donor_agent.py" || return 1
    else
        docker_cmd create --name "$AGENT" --network "$NET" --network-alias agent \
            --read-only --cap-drop ALL --security-opt no-new-privileges \
            --user 65532:65532 --tmpfs /tmp:size=32m,noexec,nosuid,nodev \
            --memory 128m --cpus 1.0 --pids-limit 128 \
            --volume "$MEDIA_VOL:/media:ro" --volume "$OUTSIDE_VOL:/outside:ro" --volume "$STATE_VOL:/state" \
            --volume "$CERT_VOL:/certs:ro" \
            -e HUB_URL=https://hub:8443 -e DONOR_TOKEN="$TOKEN" \
            -e HUB_CA_FILE=/certs/ca.crt -e STATE_DIR=/state -e TMPDIR=/tmp \
            -e MOVIES_DIR=/media/movies -e TV_DIR=/media/tv -e EXCLUDE_DIRS=excluded \
            -e POOL_SIZE=8 -e MAX_ACTIVE_TRANSFERS=8 -e MAX_SUB_EXTRACTIONS=2 \
            -e HEARTBEAT_INTERVAL_SEC=10 -e RESCAN_INTERVAL_SEC=86400 \
            -e MTIME_CHECK_INTERVAL_SEC=3600 -e CATALOG_REFRESH_INTERVAL_SEC=300 \
            -e POOL_BACKOFF_BASE_SEC=0.2 -e POOL_BACKOFF_MAX_SEC=2 \
            -e AUTH_REVOKED_RETRY_SEC=5 -e PROBE_CACHE_FLUSH_EVERY=1 \
            -e PLEDGED_MBPS=1000 -e RATE_LIMIT_ENABLED=1 -e LOG_LEVEL=INFO \
            -e DAILY_LIMIT_GB="$daily" -e MONTHLY_LIMIT_GB=0 -e TZ=UTC \
            --entrypoint /kino-donor "$IMAGE" run >/dev/null || return 1
        AGENT_CREATED=1
    fi
    docker_cmd start "$AGENT" >/dev/null || return 1
}

restart_agent() {
    daily=$1
    stop_agent || return 1
    create_agent "$daily"
}

check_token_logs() {
    found=0
    if docker_cmd logs "$AGENT" 2>&1 | grep -F -- "$TOKEN" >/dev/null 2>&1; then
        found=1
    fi
    if docker_cmd logs "$HUB" 2>&1 | grep -F -- "$TOKEN" >/dev/null 2>&1; then
        found=1
    fi
    if docker_cmd logs "$RUNNER" 2>&1 | grep -F -- "$TOKEN" >/dev/null 2>&1; then
        found=1
    fi
    if docker_cmd exec "$HUB" test -f /certs/requests.jsonl >/dev/null 2>&1; then
        if docker_cmd exec "$HUB" sh -c 'grep -F "$E2E_DONOR_TOKEN" /certs/requests.jsonl >/dev/null 2>&1'; then
            found=1
        fi
    fi
    if [ "$found" = 1 ]; then
        printf 'FAIL token absent from logs: token found\n'
        STATUS=1
    else
        printf 'ok token absent from logs\n'
    fi
    docker_cmd logs "$AGENT" 2>&1 | sed "s/$TOKEN/[redacted]/g" > "$SCRATCH/agent.log" || true
    docker_cmd logs "$HUB" 2>&1 | sed "s/$TOKEN/[redacted]/g" > "$SCRATCH/hub.log" || true
    docker_cmd logs "$RUNNER" 2>&1 | sed "s/$TOKEN/[redacted]/g" > "$SCRATCH/runner.log" || true
}

check_sigterm() {
    if [ "$AGENT_CREATED" != 1 ]; then
        printf 'FAIL SIGTERM stops agent within 10 s: agent is not running\n'
        STATUS=1
        return
    fi
    if ! docker_cmd kill -s TERM "$AGENT" >/dev/null 2>&1; then
        printf 'FAIL SIGTERM stops agent within 10 s: could not signal agent\n'
        STATUS=1
        return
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
        STATUS=1
    else
        printf 'ok SIGTERM stops agent within 10 s\n'
    fi
}

read_cgroup() {
    docker_cmd cp "$AGENT:$1" - 2>/dev/null || true
}

memory_total() {
    value=$(read_cgroup /sys/fs/cgroup/memory.current | tr -d '[:space:]')
    case "$value" in
        ''|*[!0-9]*)
            value=$(read_cgroup /sys/fs/cgroup/memory/memory.usage_in_bytes | tr -d '[:space:]')
            ;;
    esac
    case "$value" in
        ''|*[!0-9]*) printf '0' ;;
        *) printf '%s' "$value" ;;
    esac
}

memory_anon() {
    stat=$(read_cgroup /sys/fs/cgroup/memory.stat)
    if [ -z "$stat" ]; then
        stat=$(read_cgroup /sys/fs/cgroup/memory/memory.stat)
    fi
    printf '%s\n' "$stat" | awk '$1 == "anon" { print $2; found=1 } END { if (!found) print 0 }'
}

cpu_usage() {
    stat=$(read_cgroup /sys/fs/cgroup/cpu.stat)
    value=$(printf '%s\n' "$stat" | awk '$1 == "usage_usec" { print $2; found=1 } END { if (!found) print "" }')
    if [ -n "$value" ]; then
        printf '%s' "$value"
        return
    fi
    stat=$(read_cgroup /sys/fs/cgroup/cpu/cpuacct.usage)
    printf '%s\n' "$stat" | awk 'NF >= 2 { printf "%.0f", $2 / 1000; found=1 } END { if (!found) print 0 }'
}

open_files() {
    count=$(docker_cmd cp "$AGENT:/proc/1/fd" - 2>/dev/null | tar -tf - 2>/dev/null | grep -v '/$' | wc -l | tr -d '[:space:]')
    case "$count" in
        ''|*[!0-9]*) printf 'unknown' ;;
        *) printf '%s' "$count" ;;
    esac
}

progress_value() {
    printf '%s\n' "$1" | awk -v column="$2" 'NF >= column { print $column; exit }'
}

run_soak() {
    seconds=${E2E_SOAK_SECONDS:-300}
    streams=${E2E_SOAK_STREAMS:-8}
    case "$seconds" in
        ''|*[!0-9]*) die 'soak seconds must be a positive integer' ;;
    esac
    case "$streams" in
        ''|*[!0-9]*) die 'soak streams must be a positive integer' ;;
    esac
    if [ "$seconds" -le 0 ] || [ "$streams" -le 0 ] || [ "$streams" -gt 64 ]; then
        die 'soak seconds must be positive and streams must be 1..64'
    fi
    idle_total=$(memory_total)
    idle_anon=$(memory_anon)
    open_start=$(open_files)
    cpu_start=$(cpu_usage)
    printf 'ok soak setup: idle total=%s anon=%s bytes\n' "$idle_total" "$idle_anon"
    if ! docker_cmd exec -d "$RUNNER" python3 /scenario.py soak \
        --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json \
        --fixtures /fixtures --duration "$seconds" --streams "$streams" \
        > "$SCRATCH/soak-launch.log" 2>&1; then
        die 'could not start soak load'
    fi
    started=$(date +%s)
    peak_total=$idle_total
    peak_anon=$idle_anon
    while :; do
        now=$(date +%s)
        if [ $((now - started)) -ge "$seconds" ]; then
            break
        fi
        sleep 5
        total=$(memory_total)
        anon=$(memory_anon)
        if [ "$total" -gt "$peak_total" ]; then peak_total=$total; fi
        if [ "$anon" -gt "$peak_anon" ]; then peak_anon=$anon; fi
        progress=$(docker_cmd exec "$RUNNER" cat /fixtures/soak-progress 2>/dev/null || true)
        bytes=$(progress_value "$progress" 1)
        bytes=${bytes:-0}
        printf 'soak sample: total=%s anon=%s transferred=%s\n' "$total" "$anon" "$bytes"
    done
    count=0
    while [ "$count" -lt 40 ]; do
        if docker_cmd exec "$RUNNER" test -f /fixtures/soak-done >/dev/null 2>&1; then
            break
        fi
        sleep 1
        count=$((count + 1))
    done
    if ! docker_cmd exec "$RUNNER" test -f /fixtures/soak-done >/dev/null 2>&1; then
        printf 'FAIL soak load: did not finish\n'
        STATUS=1
    fi
    progress=$(docker_cmd exec "$RUNNER" cat /fixtures/soak-progress 2>/dev/null || true)
    final_bytes=$(progress_value "$progress" 1)
    final_bytes=${final_bytes:-0}
    errors=$(progress_value "$progress" 3)
    errors=${errors:-1}
    cpu_end=$(cpu_usage)
    open_end=$(open_files)
    final_total=$(memory_total)
    final_anon=$(memory_anon)
    if [ "$final_total" -gt "$peak_total" ]; then peak_total=$final_total; fi
    if [ "$final_anon" -gt "$peak_anon" ]; then peak_anon=$final_anon; fi
    if [ "$errors" -eq 0 ]; then
        printf 'ok soak load\n'
    else
        printf 'FAIL soak load: %s errors\n' "$errors"
        STATUS=1
    fi
    if [ "$final_bytes" -gt 0 ] && [ "$cpu_end" -ge "$cpu_start" ]; then
        cpu_per=$(awk -v cpu="$((cpu_end - cpu_start))" -v bytes="$final_bytes" 'BEGIN { printf "%.3f", (cpu / 1000000.0) / (bytes / 100000000.0) }')
    else
        cpu_per='n/a'
    fi
    printf 'ok soak idle memory: total=%s anon=%s bytes\n' "$idle_total" "$idle_anon"
    printf 'ok soak peak memory: total=%s anon=%s bytes\n' "$peak_total" "$peak_anon"
    printf 'ok soak CPU per 100 MB/s: %s CPU seconds\n' "$cpu_per"
    printf 'ok soak open files: start=%s end=%s\n' "$open_start" "$open_end"
}

[ -f "$DONOR_AGENT" ] || die "donor agent not found: $DONOR_AGENT"
if [ "$MODE" = python ]; then
    TOOLS_BASE=$IMAGE
else
    TOOLS_BASE=${E2E_TOOLS_BASE:-python:3.12-alpine}
fi

TOOLS_CREATED=1
printf '%s\n' \
    'ARG BASE_IMAGE=python:3.12-alpine' \
    'FROM ${BASE_IMAGE}' \
    'RUN apk add --no-cache ffmpeg openssl' \
    | docker_cmd build -f - -t "$TOOLS_IMAGE" --build-arg "BASE_IMAGE=$TOOLS_BASE" "$SCRIPT_DIR" \
    || die 'could not build the tools image'

docker_cmd volume create "$MEDIA_VOL" >/dev/null || die 'could not create media volume'
MEDIA_VOL_CREATED=1
docker_cmd volume create "$CERT_VOL" >/dev/null || die 'could not create certificate volume'
CERT_VOL_CREATED=1
docker_cmd volume create "$STATE_VOL" >/dev/null || die 'could not create state volume'
STATE_VOL_CREATED=1
docker_cmd volume create "$FIX_VOL" >/dev/null || die 'could not create fixtures volume'
FIX_VOL_CREATED=1
docker_cmd volume create "$OUTSIDE_VOL" >/dev/null || die 'could not create outside volume'
OUTSIDE_VOL_CREATED=1
docker_cmd network create --internal "$NET" >/dev/null || die 'could not create isolated network'
NET_CREATED=1

docker_cmd create --name "$MEDIA" --network none \
    --volume "$MEDIA_VOL:/media" --volume "$FIX_VOL:/fixtures" --volume "$STATE_VOL:/state" \
    --volume "$OUTSIDE_VOL:/outside" --entrypoint sh "$TOOLS_IMAGE" /media.sh >/dev/null || die 'could not create media container'
MEDIA_CREATED=1
docker_cmd cp "$SCRIPT_DIR/media.sh" "$MEDIA:/media.sh" || die 'could not copy media generator'
docker_cmd start "$MEDIA" >/dev/null || die 'could not start media generator'
media_rc=$(docker_cmd wait "$MEDIA") || die 'media generator did not finish'
[ "$media_rc" = 0 ] || die "media generator exited $media_rc"

docker_cmd create --name "$HUB" --network "$NET" --network-alias hub \
    --volume "$CERT_VOL:/certs" --volume "$FIX_VOL:/fixtures:ro" \
    -e E2E_DONOR_TOKEN="$TOKEN" -e E2E_CERT_DIR=/certs -e E2E_HUB_HOST=hub \
    --entrypoint python3 "$TOOLS_IMAGE" /hub.py >/dev/null || die 'could not create hub container'
HUB_CREATED=1
docker_cmd cp "$SCRIPT_DIR/hub.py" "$HUB:/hub.py" || die 'could not copy mock hub'
docker_cmd start "$HUB" >/dev/null || die 'could not start mock hub'
wait_hub || die 'mock hub did not become healthy'

docker_cmd create --name "$RUNNER" --network "$NET" --network-alias runner \
    --volume "$CERT_VOL:/certs:ro" --volume "$FIX_VOL:/fixtures" \
    --entrypoint sh "$TOOLS_IMAGE" -c 'while :; do sleep 3600; done' >/dev/null || die 'could not create scenario container'
RUNNER_CREATED=1
docker_cmd cp "$SCRIPT_DIR/scenario.py" "$RUNNER:/scenario.py" || die 'could not copy scenario'
docker_cmd start "$RUNNER" >/dev/null || die 'could not start scenario container'

create_agent 0 || die 'could not start donor agent'
if ! docker_cmd exec "$RUNNER" python3 /scenario.py ready \
    --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json; then
    die 'donor agent did not become ready'
fi

if [ "${E2E_SOAK:-0}" = 1 ]; then
    run_soak
else
    scenario initial --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json

    if restart_hub; then
        scenario restart --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json
    else
        printf 'FAIL hub restart: hub did not become healthy\n'
        STATUS=1
    fi
    check_token_logs

    if [ "$MODE" = rust ]; then
        if docker_cmd exec "$AGENT" /kino-donor pause >/dev/null 2>&1; then
            if docker_cmd exec "$RUNNER" python3 /scenario.py pause \
                --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json; then
                :
            else
                STATUS=1
            fi
        else
            printf 'FAIL rust pause: pause command failed\n'
            STATUS=1
        fi
        if ! restart_hub; then
            printf 'FAIL rust resume: hub did not restart\n'
            STATUS=1
        elif docker_cmd exec "$AGENT" /kino-donor resume >/dev/null 2>&1; then
            scenario resume --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json
        else
            printf 'FAIL rust resume: resume command failed\n'
            STATUS=1
        fi

        stop_agent || die 'could not stop agent for restart check'
        if restart_hub; then
            create_agent 0 || die 'could not restart donor agent'
            scenario early --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json
        else
            printf 'FAIL rust restart serves before first scan: hub did not restart\n'
            STATUS=1
        fi

        stop_agent || die 'could not stop agent for quota check'
        if restart_hub; then
            create_agent 0.1 || die 'could not start quota agent'
            scenario quota --hub https://hub:8443 --ca /certs/ca.crt --manifest /fixtures/manifest.json
        else
            printf 'FAIL rust daily quota cuts transfer: hub did not restart\n'
            STATUS=1
        fi
        readonly_root=$(docker_cmd inspect --format '{{.HostConfig.ReadonlyRootfs}}' "$AGENT" 2>/dev/null || true)
        if [ "$readonly_root" = true ]; then
            printf 'ok rust root file system read-only\n'
        else
            printf 'FAIL rust root file system read-only: inspect did not report true\n'
            STATUS=1
        fi
    else
        printf 'ok rust pause (skipped for Python)\n'
        printf 'ok rust resume (skipped for Python)\n'
        printf 'ok rust daily quota (skipped for Python)\n'
        printf 'ok rust restart before first scan (skipped for Python)\n'
        printf 'ok rust root file system read-only (skipped for Python)\n'
    fi
    check_sigterm
fi

cleanup
trap - EXIT
if [ "$CLEANUP_FAILED" = 1 ]; then
    STATUS=1
fi
exit "$STATUS"
