#!/bin/sh
# Usage: ci/build-pod.sh IMAGE ARCHIVE [build flags...]
set -eu
image=$1
archive=$2
shift 2
# The pinned v0.1.0 image supplies only the disposable pod filesystem and
# CA bundle. Execute the new binary directly and package that same file.
bootstrap=ghcr.io/atombarel/flashbake@sha256:ba814566d348e9b8949dbc421b3c95b422e27b8616ab689bddb65ff4626b659e
work=$(mktemp -d "$PWD/target/pod-build.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/context" "$work/output"
cp ci/Dockerfile.pod "$work/context/Dockerfile"
cp target/pod-image/flashbake "$work/context/flashbake"
docker run --rm -e FLASHBAKE_ENGINE=native -e FLASHBAKE_RUNTIME=pod \
    -v "$work/context:/ctx:ro" -v "$work/output:/out" \
    --entrypoint /ctx/flashbake "$bootstrap" build -t "$image" \
    -o type=docker,dest=/out/image.tar "$@" /ctx
mv "$work/output/image.tar" "$archive"
