#!/bin/sh
# Exercise the upstream Dockerfile frontend without a Docker daemon.
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
work=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-compat-XXXXXXXX")
loaded=false
cleanup() {
    if "$loaded"; then
        docker image rm "$tag" >/dev/null 2>&1 || true
    fi
    if [ "$(id -u)" -ne 0 ]; then
        unshare --map-root-user --map-auto -- rm -rf "$work"
    fi
    rm -rf "$work"
}
trap cleanup EXIT
export FLASHBAKE_ENGINE=auto FLASHBAKE_CACHE="$work/store"
unset FLASHBAKE_OFFLINE
case "${1:-}" in
    --docker) docker_check=true ;;
    '') docker_check=false; unset DOCKER_HOST DOCKER_CONTEXT ;;
    *) echo "Usage: $0 [--docker]" >&2; exit 1 ;;
esac
cd "$work"
mkdir app platforms
echo "test input" >sample
cat >app/Dockerfile <<'EOF'
FROM alpine:3.22
RUN --mount=type=secret,id=example,required=true \
    test "$(cat /run/secrets/example)" = "test input" && echo ok > /result
RUN test ! -f /run/secrets/example
CMD ["cat", "/result"]
EOF
"$bin" build --network=none --provenance=false --secret id=example,src=sample \
    -t flashbake-test:secret app
if "$docker_check"; then
    tag="$(basename "$work" | tr '[:upper:]' '[:lower:]'):secret"
    mkdir shim
    ln -s "$bin" shim/docker
    PATH="$work/shim:$PATH" docker build --network=none --provenance=false \
        --secret id=example,src=sample -t "$tag" app
    loaded=true
    test "$(docker run --network none --pull=never --rm "$tag")" = ok
    echo "Docker shim with BuildKit secret and automatic load passed"
fi
printf 'FROM flashbake-test:secret\n' >app/Dockerfile
FLASHBAKE_OFFLINE=1 "$bin" build -o result app
test "$(cat result/result)" = ok
test ! -e result/run/secrets/example
echo "portable payload" >platforms/file
printf 'FROM scratch\nCOPY file /file\n' >platforms/Dockerfile
"$bin" build --progress=plain --provenance=false --cache-to type=local,dest=external \
    -f - -o type=local,dest=first platforms <platforms/Dockerfile
test -s external/index.json
cmp platforms/file first/file
FLASHBAKE_CACHE="$work/second-store" "$bin" build --progress=plain --provenance=false \
    --cache-from type=local,src=external -o type=local,dest=second platforms \
    2>second.log || { cat second.log; exit 1; }
cmp first/file second/file
grep -q ' CACHED' second.log
"$bin" build --platform linux/amd64,linux/arm64 --provenance=false \
    -o type=oci,dest=both.tar platforms
for arch in amd64 arm64; do
    "$bin" load --platform "linux/$arch" -i both.tar -t "flashbake-test:$arch"
    "$bin" inspect "flashbake-test:$arch" | grep -q "\"architecture\": \"$arch\""
done
if "$bin" load -i both.tar -t flashbake-test:ambiguous 2>/dev/null; then
    echo "an ambiguous multi-arch import should have failed" >&2
    exit 1
fi
echo "standalone BuildKit integration passed"
