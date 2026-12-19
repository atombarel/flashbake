#!/bin/sh
# A private, anonymous loopback registry for exercising push, pull and FROM.
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
registry=$(command -v docker-registry || command -v registry)
work=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-registry-XXXXXXXX")
pid=
cleanup() {
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT
cd "$work"
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
addr="127.0.0.1:$port"
cat >config.yml <<EOF
version: 0.1
storage:
  filesystem:
    rootdirectory: $work/registry
http:
  addr: $addr
EOF
"$registry" serve config.yml >registry.log 2>&1 &
pid=$!
i=0
while ! curl --noproxy '*' -sf "http://$addr/v2/" >/dev/null; do
    i=$((i + 1))
    if [ "$i" -gt 50 ] || ! kill -0 "$pid" 2>/dev/null; then
        cat registry.log >&2
        exit 1
    fi
    sleep 0.1
done
mkdir ctx
echo hello >ctx/message
printf 'FROM scratch\nCOPY message /message\nCMD ["/message"]\n' >ctx/Dockerfile
export FLASHBAKE_ENGINE=native FLASHBAKE_CACHE="$work/source" NO_PROXY=127.0.0.1,localhost
unset DOCKER_HOST DOCKER_CONTEXT FLASHBAKE_OFFLINE
tag="$addr/local/test:v1"
"$bin" build -t "$tag" --push ctx
"$bin" push "$tag"
export FLASHBAKE_CACHE="$work/second"
"$bin" pull "$tag"
echo "FROM $tag" >ctx/Dockerfile
FLASHBAKE_OFFLINE=1 "$bin" build -o dest ctx
cmp ctx/message dest/message
echo "registry round trip passed"
