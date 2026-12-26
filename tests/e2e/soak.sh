#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
IMAGE=${1:-}
if [ -z "$IMAGE" ]; then
    printf 'usage: %s <image> [seconds] [streams]\n' "$0" >&2
    exit 2
fi
SOAK_DURATION=${2:-300}
STREAMS=${3:-8}
if [ -n "${E2E_AGENT_MODE:-}" ]; then
    MODE=$E2E_AGENT_MODE
else
    case "$IMAGE" in
        python:3.12-alpine) MODE=python ;;
        *) MODE=rust ;;
    esac
fi
E2E_SOAK=1
E2E_SOAK_SECONDS=$SOAK_DURATION
E2E_SOAK_STREAMS=$STREAMS
export E2E_SOAK E2E_SOAK_SECONDS E2E_SOAK_STREAMS
exec sh "$SCRIPT_DIR/run.sh" "$IMAGE" "$MODE"
