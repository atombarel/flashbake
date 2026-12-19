#!/bin/sh
# Exercise the optional gateway with an installed Buildx and BuildKit.
# No registry, image pull, Docker socket or RUN command is needed.
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
work=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-gateway-XXXXXXXX")
cleanup() {
    if [ "$(uname -s)" = Linux ] && [ "$(id -u)" -ne 0 ] && [ -d "$work/store" ]; then
        unshare --map-root-user --map-auto -- rm -rf "$work/store"
    fi
    rm -rf "$work"
}
trap cleanup EXIT
export FLASHBAKE_CACHE="$work/store"
unset DOCKER_HOST DOCKER_CONTEXT FLASHBAKE_OFFLINE
cd "$work"
mkdir app consumer
echo portable >app/input
printf 'FROM scratch AS portable\nCOPY input /input\n' >app/Dockerfile
FLASHBAKE_ENGINE=buildkit "$bin" build --call targets app >targets
grep -q portable targets
FLASHBAKE_ENGINE=buildkit "$bin" build --check app
FLASHBAKE_ENGINE=buildkit "$bin" build --call=build --platform linux/arm64,linux/amd64 \
    --provenance=mode=max -t example:test -t example:alias app
for arch in arm64 amd64; do
    "$bin" inspect --platform "linux/$arch" example:test >config
    grep -q "\"architecture\": \"$arch\"" config
    "$bin" inspect --platform "linux/$arch" example:alias | cmp config -
done
# Directory-mode OCI is a Buildx export option. Auto must run it before
# consuming stdin, or replay the original Dockerfile if it has already read it.
FLASHBAKE_ENGINE=auto "$bin" build --platform linux/amd64 -f - \
    --provenance=false -o type=oci,tar=false,dest=layout app <app/Dockerfile
test -s layout/index.json
printf 'FROM scratch\nCOPY --from=imported /input /result\n' >consumer/Dockerfile
FLASHBAKE_ENGINE=native FLASHBAKE_OFFLINE=1 "$bin" build --platform linux/amd64 \
    --build-context "imported=oci-layout://$work/layout" -o out consumer
cmp app/input out/result
echo "BuildKit compatibility and native OCI context passed"
