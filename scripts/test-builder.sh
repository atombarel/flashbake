#!/bin/sh
# Run a second build inside the CI image without giving it a Docker socket.
# The optional Docker check imports only a uniquely tagged copy of the image.
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
archive=$(realpath "${1:-dist/flashbake-builder-linux-amd64.tar}")
case "${2:-}" in
    --docker) docker_check=true ;;
    '') docker_check=false ;;
    *) echo "Usage: $0 [image.tar [--docker]]" >&2; exit 1 ;;
esac
work=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-ci-XXXXXXXX")
tag="$(basename "$work" | tr '[:upper:]' '[:lower:]'):test"
loaded=false
cleanup() {
    if "$loaded"; then
        docker image rm "$tag" >/dev/null 2>&1 || true
    fi
    if [ "$(uname -s)" = Linux ] && [ "$(id -u)" -ne 0 ] && [ -d "$work/store" ]; then
        unshare --map-root-user --map-auto -- rm -rf "$work/store"
    fi
    rm -rf "$work"
}
trap cleanup EXIT
cd "$work"
export FLASHBAKE_ENGINE=native FLASHBAKE_OFFLINE=1 FLASHBAKE_CACHE="$work/store"
"$bin" load --platform linux/amd64 -i "$archive" -t "$tag"
mkdir testctx
cat >testctx/check.sh <<'EOF'
#!/bin/sh
set -eu
test "$(id -u)" = 1000
test ! -S /var/run/docker.sock
test "$(readlink -f "$(command -v docker)")" = "$(command -v flashbake)"
command -v crun >/dev/null
command -v unshare >/dev/null
test -z "$(command -v dockerd || true)"
mkdir project
echo "from the CI image" >project/message
printf 'FROM scratch\nCOPY message /message\n' >project/Dockerfile
FLASHBAKE_ENGINE=native FLASHBAKE_OFFLINE=1 docker build -q --network=none \
    -t inner:test -o type=oci,dest=- project
EOF
cat >testctx/Dockerfile <<'EOF'
ARG BUILDER
FROM ${BUILDER} AS job
COPY --chmod=755 check.sh /check.sh
RUN /check.sh > /home/flashbake/output.tar
FROM scratch
COPY --from=job /home/flashbake/output.tar /output.tar
EOF
"$bin" build --network=none --build-arg "BUILDER=$tag" -o native testctx
"$bin" load -i native/output.tar -t inner:portable
mkdir readback
echo "FROM inner:portable" >readback/Dockerfile
"$bin" build -o actual readback
test "$(cat actual/message)" = "from the CI image"
echo "CI image built a valid OCI archive without Docker"
if "$docker_check"; then
    "$bin" save "$tag" -o tagged.tar
    docker image load -i tagged.tar >/dev/null
    loaded=true
    docker run --rm -i --pull=never --network none --read-only --cap-drop=ALL \
        --security-opt=no-new-privileges --tmpfs /tmp:rw,noexec,nosuid,nodev,mode=1777 \
        -e FLASHBAKE_CACHE=/tmp/cache -w /tmp "$tag" sh -s <testctx/check.sh >container.tar
    cmp native/output.tar container.tar
    echo "Read-only Docker job produced the same archive with no capabilities"
fi
