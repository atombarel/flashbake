#!/bin/sh
# Native integration, including commands inside real rootless containers.
set -eu
cd "$(dirname "$0")/.."
features=$(realpath scripts/test-run-features.sh)
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
[ "$(uname -s)" = Linux ]
work=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-native-XXXXXXXX")
cleanup() {
    if [ "$(id -u)" -ne 0 ] && [ -d "$work/store" ]; then
        unshare --map-root-user --map-auto -- rm -rf "$work/store" "$work/direct" "$work/peer"
    fi
    rm -rf "$work"
}
trap cleanup EXIT
export FLASHBAKE_ENGINE=native FLASHBAKE_CACHE="$work/store"
unset DOCKER_HOST DOCKER_CONTEXT BUILDKIT_HOST FLASHBAKE_OFFLINE
unset FLASHBAKE_SNAPSHOTTER FLASHBAKE_TMPFS_MIB
"$bin" pull --no-unpack alpine:3.22
export FLASHBAKE_OFFLINE=1
for d in steps images indexes snapshots; do
    test -z "$(ls -A "$FLASHBAKE_CACHE/v2/$d")"
done
test "$(find "$FLASHBAKE_CACHE/v2/blobs/sha256" -type f | wc -l)" = 2
cd "$work"
cp -R store direct
"$bin" pull alpine:3.22
set -- store/v2/snapshots/*
test "$#" = 1
test -f "$1/etc/alpine-release"
test -f "store/v2/indexes/${1##*/}"
base_inode=$(stat -c %i "$1/etc/alpine-release")
for d in steps images; do
    test -z "$(ls -A "store/v2/$d")"
done
# A complete pull needs neither a registry nor a worker on the next invocation.
PATH=/nonexistent "$bin" pull --unpack alpine:3.22
mkdir ctx
# Build from blobs alone, including a parent stage with no RUN.
(
    export FLASHBAKE_CACHE="$work/direct"
    printf 'FROM alpine:3.22\nLABEL demo=ok\n' >ctx/Dockerfile
    PATH=/nonexistent "$bin" build -q ctx >/dev/null
    test -z "$(ls -A direct/v2/snapshots)"
    printf 'FROM alpine:3.22 AS parent\nCOPY input /input\nFROM parent\nRUN cat /input > /result\n' >ctx/Dockerfile
    echo first >ctx/input
    "$bin" build --network=none -q ctx >/dev/null
    base="direct/v2/snapshots/${1##*/}/etc/alpine-release"
    inode=$(stat -c %i "$base")
    echo second >ctx/input
    "$bin" build --network=none --no-cache -q -o type=local,dest=updated ctx >/dev/null
    test "$(cat updated/result)" = second
    test "$(stat -c %i "$base")" = "$inode"
)
printf 'abc\n' >ctx/input
cat >ctx/Dockerfile <<'EOF'
FROM alpine:3.22
ARG TEXT=one
COPY input /input
RUN --network=host test ! -S /var/run/docker.sock && \
    awk 'END {exit (NR > 1)}' /proc/net/route && \
    echo step-log && echo "$TEXT:$(cat /input)" > /msg && rm /etc/alpine-release
RUN --mount=type=cache,sharing=locked,id=build,target=/work/cache \
    if test -f /work/cache/previous; then cp /work/cache/previous /previous; fi && \
    cp /msg /work/cache/previous
RUN test ! -f /work/cache/previous && test ! -e /etc/alpine-release
CMD ["cat", "/msg"]
EOF
build() {
    "$bin" build --network=none -t check:current "$@" ctx
}
build -o type=oci,dest=- >first.tar 2>first.log || { cat first.log; exit 1; }
grep -qx step-log first.log
test "$(tar tf first.tar | head -n1)" = oci-layout
test "$(grep -c 'BUILT RUN' first.log)" = 3
build -o type=oci,dest=second.tar 2>second.log
cmp first.tar second.tar
test "$(grep -c 'CACHED RUN' second.log)" = 3
# RUN cache entries respect the output encoding and remain reusable per level.
build -o type=oci,dest=level6.tar,compression-level=6 2>level6.log
test "$(grep -c 'BUILT RUN' level6.log)" = 3
build -o type=oci,dest=level2.tar,compression-level=2 2>level2.log
test "$(grep -c 'CACHED RUN' level2.log)" = 3
cmp first.tar level2.tar
build --no-cache --build-arg TEXT=two -o type=local,dest=out 2>fresh.log
test "$(stat -c %i "$1/etc/alpine-release")" = "$base_inode"
test "$(cat out/msg)" = two:abc
test "$(cat out/previous)" = one:abc
test ! -e out/etc/alpine-release
test ! -e out/work/cache/previous
test "$(grep -c 'BUILT RUN' fresh.log)" = 3
printf 'xyz\n' >ctx/input
build --build-arg TEXT=three -o type=local,dest=third 2>changed.log
test "$(cat third/msg)" = three:xyz
test "$(grep -c 'BUILT RUN' changed.log)" = 3
"$bin" load -i first.tar -t roundtrip:test
cat >ctx/Dockerfile <<'EOF'
FROM roundtrip:test
RUN test ! -e /etc/alpine-release && test "$(cat /msg)" = one:abc
RUN mkdir /owned && chown 1000:1000 /owned
USER 1000:1000
RUN test "$(id -u)" = 1000 && touch /owned/file
EOF
build -q >id
"$bin" inspect check:current >before
"$bin" inspect "$(cat id)" | cmp - before
printf '\nRUN echo failure-marker >&2 && exit 9\n' >>ctx/Dockerfile
for n in 1 2; do
    if build -q >stdout 2>"failed-$n"; then
        echo "a failing RUN returned success" >&2
        exit 1
    fi
    grep -q '^failure-marker' "failed-$n"
    test "$(stat -c %u "failed-$n")" = "$(id -u)"
    test -w "failed-$n"
    test ! -s stdout
    "$bin" inspect check:current | cmp - before
done
cat >ctx/Parallel <<'EOF'
FROM alpine:3.22
RUN --mount=type=cache,id=concurrency,target=/var/cache/tmp,sharing=locked \
    mkdir /var/cache/tmp/busy && sleep 0.15 && rmdir /var/cache/tmp/busy
EOF
build --no-cache -q -f ctx/Parallel >first.id &
first_pid=$!
build --no-cache -q -f ctx/Parallel >second.id &
second_pid=$!
wait "$first_pid"
wait "$second_pid"
cmp first.id second.id
cat >ctx/Directory <<'EOF'
FROM alpine:3.22 AS compiler
RUN mkdir -p /app/dist && echo before > /app/dist/deleted && echo keep > /app/dist/file
RUN rm /app/dist/deleted && ln -s file /app/dist/alias && echo added > /app/dist/second
FROM alpine:3.22
WORKDIR /app
COPY --from=compiler /app/dist/ .
RUN test ! -f deleted && test "$(cat file alias second)" = "$(printf 'keep\nkeep\nadded')"
EOF
build -q -f ctx/Directory >/dev/null
build -q --no-cache -f ctx/Directory >direct.id
FLASHBAKE_SNAPSHOTTER=disk build -q --no-cache -f ctx/Directory >disk.id
cmp direct.id disk.id
{
    echo 'FROM alpine:3.22'
    i=1
    while [ "$i" -le 50 ]; do
        echo "RUN echo $i >> /lines"
        i=$((i + 1))
    done
    echo 'RUN true'
    echo 'RUN true'
    cat <<'EOF'
RUN test "$(wc -l < /lines)" = 50
EOF
} >ctx/Dockerfile
build --no-cache -q >/dev/null
sh "$features" "$bin"
test -z "$(ls -A "$FLASHBAKE_CACHE/v2/work")"
"$bin" inspect check:current >kept
"$bin" prune --all --dry-run
test -f "$1/etc/alpine-release"
"$bin" prune --all
for d in steps bases indexes snapshots mounts; do
    test -z "$(ls -A "$FLASHBAKE_CACHE/v2/$d")"
done
"$bin" inspect check:current | cmp - kept
printf 'FROM check:current\nRUN test "$(wc -l < /lines)" = 50\n' >ctx/Dockerfile
"$bin" build --network=none -q ctx >/dev/null
echo "native Linux integration passed (uid $(id -u))"
