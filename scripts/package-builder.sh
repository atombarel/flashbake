#!/bin/sh
# Bootstrap the CI image with the Linux release executable. No Docker socket.
set -eu
cd "$(dirname "$0")/.."
test "$(uname -sm)" = "Linux x86_64"
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
out=${1:-dist/flashbake-builder-linux-amd64.tar}
mkdir -p "$(dirname "$out")"
ctx=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-builder-XXXXXXXX")
trap 'rm -rf "$ctx"' EXIT
install -m 0755 "$bin" "$ctx/flashbake"
cp ci/Dockerfile "$ctx/Dockerfile"
FLASHBAKE_ENGINE=native "$bin" build --platform linux/amd64 --provenance=false \
    -t flashbake-builder:0.1.4 -o "type=docker,dest=$out" "$ctx"
sha256sum "$out"
