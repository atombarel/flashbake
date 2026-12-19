#!/bin/sh
# Smoke-test the shipped examples without Docker. Passing --docker also checks
# each image's default command on the caller's disposable local Docker engine.
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
work=$(mktemp -d /var/tmp/flashbake-samples-XXXXXXXX)
repo=$(basename "$work" | tr '[:upper:]' '[:lower:]')
docker_check=false
case "${1:-}" in
    --docker) docker_check=true ;;
    '') ;;
    *) echo "Usage: $0 [--docker]" >&2; exit 1 ;;
esac
cleanup() {
    if "$docker_check"; then
        for name in hello multistage extended node npm; do
            docker image rm "$repo:$name" >/dev/null 2>&1 || true
        done
    fi
    if [ "$(uname -s)" = Linux ] && [ "$(id -u)" -ne 0 ] && [ -d "$work/store" ]; then
        unshare --map-root-user --map-auto -- rm -rf "$work/store"
    fi
    rm -rf "$work"
}
trap cleanup EXIT
export FLASHBAKE_ENGINE=native FLASHBAKE_CACHE="$work/store"
unset FLASHBAKE_OFFLINE
"$bin" pull alpine:3.22
"$bin" pull node:24-alpine
export FLASHBAKE_OFFLINE=1
mkdir "$work/check"
for name in hello multistage extended node npm; do
    tag="$repo:$name"
    "$bin" build --network=none --iidfile "$work/id" -q -t "$tag" "examples/$name" >"$work/quiet"
    test "$(cat "$work/quiet")" = "$(cat "$work/id")"
    # Expand these commands inside the image, never in the test driver.
    # shellcheck disable=SC2016
    case "$name" in
        hello) check='test "$(cat /message)" = bonjour' ;;
        multistage) check='test "$(cat message)" = "bonjour monde" && test "$(stat -c %u:%g:%a message)" = 1000:1000:444' ;;
        extended) check='test "$(cat /message)" = cached && test ! -f /var/cache/flashbake/message' ;;
        node) check='test "$(id -u)" = 1000 && node index.js' ;;
        npm) check='test "$(node index.js)" = "local module 1000" && test ! -e /app/node_modules && test "$(stat -c %u:%g index.js)" = 1000:1000' ;;
    esac
    printf 'FROM %s\nRUN %s\n' "$tag" "$check" >"$work/check/Dockerfile"
    "$bin" build --network=none -q "$work/check" >/dev/null
    if "$docker_check"; then
        "$bin" save "$tag" -o "$work/image.tar"
        docker image load -i "$work/image.tar" >/dev/null
        actual=$(docker run --rm --network none --pull=never "$tag")
        case "$name/$actual" in
            "hello/bonjour"|"multistage/bonjour monde"|"extended/cached"|"npm/local module 1000"|node/Node\ v*\ uid\ 1000) ;;
            *) echo "unexpected output for $name: $actual" >&2; exit 1 ;;
        esac
    fi
    echo "$name passed"
done
