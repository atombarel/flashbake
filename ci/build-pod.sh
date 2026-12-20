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
mkdir "$work/context"
cp ci/Dockerfile.pod "$work/context/Dockerfile"
cp target/pod-image/flashbake "$work/context/flashbake"
# Stream the completed archive back so the runner owns it even on Linux.
docker run --rm -e FLASHBAKE_ENGINE=native -e FLASHBAKE_RUNTIME=pod \
    -v "$work/context:/ctx:ro" --entrypoint /flashbake/bin/sh "$bootstrap" -ec '
        /ctx/flashbake build -o type=docker,dest=/flashbake/image.tar "$@" /ctx >&2
        /flashbake/bin/cat /flashbake/image.tar
    ' sh -t "$image" "$@" >"$work/image.tar"
mv "$work/image.tar" "$archive"
