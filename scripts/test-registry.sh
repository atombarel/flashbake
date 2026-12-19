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
"$bin" build -t "$tag" --push --cache-from "$addr/cache/steps:v1" --cache-to type=inline --cache-to "type=registry,ref=$addr/cache/steps:v1,mode=max" ctx
for source in "$addr/cache/steps:v1" "$tag"; do
    FLASHBAKE_CACHE="$(mktemp -d "$work/steps-XXXXXXXX")" "$bin" build --cache-from "$source" ctx 2>hit.log || { cat hit.log; exit 1; }
    grep -q 'CACHED COPY' hit.log
done
"$bin" push "$tag"
# Both image exporter and push subcommand must leave a digest-only reference
# reachable without accidentally publishing a mutable tag.
untagged="$addr/local/by-digest:unpublished"
"$bin" build --metadata-file meta.json --platform linux/arm64,linux/amd64 \
    -o "type=image,name=$untagged,push=true,push-by-digest=true" ctx
"$bin" push --push-by-digest "$untagged"
digest=$(python3 -c 'import json; print(json.load(open("meta.json"))["containerimage.digest"])')
curl --noproxy '*' -fsS -H 'Accept: application/vnd.oci.image.index.v1+json' \
    "http://$addr/v2/local/by-digest/manifests/$digest" > index.json
python3 - "$digest" <<'PYTHON'
import hashlib, json, sys
from pathlib import Path
data = Path("index.json").read_bytes()
assert "sha256:" + hashlib.sha256(data).hexdigest() == sys.argv[1]
assert len(json.loads(data)["manifests"]) == 2
PYTHON
test "$(curl --noproxy '*' -sS -o /dev/null -w '%{http_code}' \
    -H 'Accept: application/vnd.oci.image.index.v1+json' \
    "http://$addr/v2/local/by-digest/manifests/unpublished")" = 404
export FLASHBAKE_CACHE="$work/second"
"$bin" pull "$tag"
echo "FROM $tag" >ctx/Dockerfile
FLASHBAKE_OFFLINE=1 "$bin" build -o dest ctx
cmp ctx/message dest/message
# Reuse a layer from another repository, then publish an index by tag.
export FLASHBAKE_CACHE="$work/source"
printf 'FROM scratch\nARG TARGETPLATFORM\nLABEL target=$TARGETPLATFORM\nCOPY message /message\n' >ctx/Dockerfile
multi="$addr/local/multi:v2"
"$bin" build --platform linux/arm/v6,linux/arm/v7,linux/amd64,windows\(10.0.20348.1\)/amd64 \
    -o "type=registry,name=$multi" ctx
grep -q 'mount=sha256' registry.log
export FLASHBAKE_CACHE="$work/selected"
"$bin" pull --no-unpack --platform linux/arm/v6,linux/arm/v7 \
    --platform 'windows(10.0.20348.1)/amd64' "$multi"
if "$bin" pull --no-unpack --platform 'windows(10.0.14393.1)/amd64' "$multi" 2>/dev/null; then
    echo "selected wrong Windows version" >&2
    exit 1
fi
printf 'FROM %s\n' "$multi" >ctx/Dockerfile
FLASHBAKE_OFFLINE=1 "$bin" build --platform linux/arm/v6,linux/arm/v7 -t check ctx
for variant in v6 v7; do
    "$bin" inspect --platform "linux/arm/$variant" check | grep -q "\"target\": \"linux/arm/$variant\""
done
export FLASHBAKE_CACHE="$work/source"
"$bin" push --oci-mediatypes=false "$multi"
curl --noproxy '*' -fsS -H 'Accept: application/vnd.docker.distribution.manifest.list.v2+json' \
    "http://$addr/v2/local/multi/manifests/v2" | grep -q 'application/vnd.docker.distribution.manifest.v2+json'
export FLASHBAKE_CACHE="$work/mirror"
FLASHBAKE_REGISTRY_MIRRORS="unreachable.invalid=$addr" "$bin" pull --platform=linux/arm/v6 --no-unpack unreachable.invalid/local/multi:v2
echo "registry round trip passed"
