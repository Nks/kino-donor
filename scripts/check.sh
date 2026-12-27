#!/usr/bin/env bash
set -euo pipefail

script_dir=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
root=$(CDPATH='' cd -- "$script_dir/.." && pwd)
mode=${1:-all}
check_name=${CHECK_NAME:-kino-donor-check}
context=${DOCKER_CONTEXT:-$(docker context show)}
image="${check_name}-image"
container="${check_name}-${mode}-$$"
target_volume="${check_name}-target"
container_created=0
context_dir=$(mktemp -d "${CHECK_SCRATCH:-$script_dir}/${check_name}-context.XXXXXX")

cleanup() {
    if [[ "$container_created" == 1 ]]; then
        docker --context "$context" rm -f "$container" >/dev/null 2>&1 || true
    fi
    if [[ -n "${context_dir:-}" ]]; then
        rm -rf -- "$context_dir"
    fi
}
trap cleanup EXIT

case "$mode" in
    all|test|repeat|lock) ;;
    *)
        printf 'usage: %s all|test <filter>|repeat <n> <filter>|lock\n' "$0" >&2
        exit 2
        ;;
esac
if [[ "$mode" == test && $# -ne 2 ]]; then
    printf 'usage: %s test <filter>\n' "$0" >&2
    exit 2
fi
if [[ "$mode" == repeat && $# -ne 3 ]]; then
    printf 'usage: %s repeat <n> <filter>\n' "$0" >&2
    exit 2
fi
if [[ "$mode" == repeat && ! $2 =~ ^[1-9][0-9]*$ ]]; then
    printf 'repeat count must be a positive integer\n' >&2
    exit 2
fi
if [[ -n ${CHECK_CPUS:-} ]]; then
    if [[ ! $CHECK_CPUS =~ ^[1-9][0-9]*$ ]]; then
        printf 'CHECK_CPUS must be a positive integer\n' >&2
        exit 2
    fi
    cpus=$CHECK_CPUS
elif [[ "$mode" == repeat ]]; then
    cpus=1
else
    host_cpus=$(docker --context "$context" info --format '{{.NCPU}}' 2>/dev/null || true)
    if [[ $host_cpus =~ ^[1-9][0-9]*$ && $host_cpus -lt 16 ]]; then
        cpus=$host_cpus
    else
        cpus=16
    fi
fi

docker --context "$context" build -f - -t "$image" "$context_dir" < "$script_dir/check.Dockerfile"
docker --context "$context" run -d --name "$container" --user 1000:1000 --cpus "$cpus" \
    --volume kino-donor-cargo:/cargo --volume "$target_volume":/target \
    --env KINO_TEST_NO_LANDLOCK \
    "$image" tail -f /dev/null >/dev/null
container_created=1

# -m gives every copy new file times: cargo would otherwise take the program of another checkout
# that shares the target volume for up to date and test that one.
# Not an --exclude: bsdtar would match src/media as well.
(cd "$root" && GLOBIGNORE=./media && tar \
    --exclude='.git' --exclude='./.git' \
    --exclude='.claude' --exclude='./.claude' \
    --exclude='.claude-flow' --exclude='./.claude-flow' \
    --exclude='target' --exclude='*/target' \
    --exclude='.env*' --exclude='*/.env*' \
    --exclude='donor_token*' --exclude='*/donor_token*' \
    --exclude='webhook_token*' --exclude='*/webhook_token*' \
    --exclude='scripts/check-context.*' --exclude='scripts/kino-donor-*-context.*' \
    -cf - ./*) | docker --context "$context" exec -i "$container" tar -xmf - -C /src

run_cargo() {
    docker --context "$context" exec -w /src "$container" cargo "$@"
}

case "$mode" in
    all)
        status=0
        run_cargo fmt --all -- --check || status=1
        run_cargo clippy --all-targets --locked -- -D warnings || status=1
        run_cargo test --locked || status=1
        exit "$status"
        ;;
    test)
        run_cargo test --locked "$2"
        ;;
    repeat)
        for ((i = 0; i < $2; i++)); do
            run_cargo test --locked "$3"
        done
        ;;
    lock)
        run_cargo generate-lockfile
        docker --context "$context" exec "$container" tar -cf - -C /src Cargo.lock | tar -xf - -C "$root"
        ;;
esac
