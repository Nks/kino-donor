#!/usr/bin/env bash
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
check_name=${CHECK_NAME:-kino-donor-check}
context=${DOCKER_CONTEXT:-$(docker context show)}
image="${check_name}-lint-image"
container="${check_name}-lint-$$"

cleanup() {
    docker --context "$context" rm -f "$container" >/dev/null 2>&1 || true
}
trap cleanup EXIT

docker --context "$context" build -t "$image" - < "$root/scripts/lint.Dockerfile"
docker --context "$context" run -d --name "$container" --network none --entrypoint tail \
    "$image" -f /dev/null >/dev/null

# Git leaves out ignored files such as a token. Without COPYFILE_DISABLE a Mac adds files of its own.
(cd "$root" && git ls-files -z --cached --others --exclude-standard \
    | COPYFILE_DISABLE=1 tar --null -T - -cf -) \
    | docker --context "$context" exec -i "$container" tar -xf - -C /src

status=0
lint() {
    printf '== %s\n' "$1"
    shift
    docker --context "$context" exec "$container" "$@" || status=1
}

lint shellcheck find . -name '*.sh' -exec shellcheck {} +
lint hadolint find . -name '*Dockerfile' -exec hadolint {} +
lint actionlint actionlint
lint zizmor zizmor --offline --pedantic --strict-collection --no-progress .
lint ruff ruff check --no-cache .
[[ "$status" == 0 ]]
