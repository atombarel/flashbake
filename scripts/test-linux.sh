#!/bin/sh
# Native integration, including commands inside real rootless containers.
set -eu
cd "$(dirname "$0")/.."
# Never opt a host into destructive pod execution. Use only the marked
# disposable CI image, or launch the separate Docker integration suite.
if ! unshare --user --mount true 2>/dev/null; then
    if [ -f /flashbake/.pod-root ]; then
        export FLASHBAKE_RUNTIME=pod
        for example in extended node npm multistage public/golang; do
            flashbake build --no-cache "examples/$example"
        done
        exit 0
    fi
    exec python3 scripts/test-pod.py "${FLASHBAKE_POD_IMAGE:-fb-pod:test}"
fi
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
# The probe above chose crun; cached builds below run with PATH=/nonexistent.
export FLASHBAKE_ENGINE=native FLASHBAKE_RUNTIME=crun FLASHBAKE_CACHE="$work/store"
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
# Retaining an upper must agree with extracting its normalized tar. Include
# a whiteout, cache mount, symlink, opaque directory and a FROM descendant.
cat >ctx/Reuse <<'EOF'
FROM alpine:3.22 AS parent
RUN mkdir -p /tree/old && echo old >/tree/old/file && echo first >/first
RUN --mount=type=cache,target=/workspace/cache \
    rm -rf /tree && mkdir /tree && echo new >/tree/new && rm /etc/alpine-release && \
    echo cached >/workspace/cache/temp && ln -s first /alias
FROM parent
RUN test ! -e /etc/alpine-release && test ! -e /tree/old && test ! -e /workspace/cache/temp && \
    test "$(cat /tree/new /alias)" = "$(printf 'new\nfirst')" && \
    test "$(stat -c %Y /first)" = 1 && test "$(stat -c %Y /alias)" = 1 && \
    test "$(stat -c %Y /tree)" = 1 && \
    echo untouched >/a && ln /a /b
RUN echo changed >/a && test "$(cat /b)" = untouched
EOF
FLASHBAKE_RUN_TMPFS=1 FLASHBAKE_TMPFS_MIB=96 FLASHBAKE_TIMINGS=1 \
    build -q --no-cache -f ctx/Reuse -o type=oci,dest=ram.tar >ram.id 2>ram.log || { cat ram.log; exit 1; }
if grep -q 'RUN upper in tmpfs' ram.log; then
    grep -q 'retained RUN snapshot' ram.log
    # Once a command has started, exhausting its upper must not rerun it
    # on disk. A cache mount records side effects even from a failed RUN.
    cat >ctx/Overflow <<'EOF'
FROM alpine:3.22
RUN --mount=type=cache,id=overflow,target=/cache \
    echo once >>/cache/attempts && dd if=/dev/zero of=/fill bs=1M count=48
EOF
    if FLASHBAKE_RUN_TMPFS=1 FLASHBAKE_TMPFS_MIB=40 FLASHBAKE_TIMINGS=1 \
        build -q --no-cache -f ctx/Overflow >overflow.id 2>overflow.log; then
        echo "a full writable tmpfs did not stop the build" >&2
        exit 1
    fi
    grep -q 'RUN upper in tmpfs' overflow.log
    grep -q 'No space left on device' overflow.log
    test ! -s overflow.id
    cat >ctx/Attempts <<'EOF'
FROM alpine:3.22
RUN --mount=type=cache,id=overflow,target=/cache test "$(cat /cache/attempts)" = once
EOF
    FLASHBAKE_SNAPSHOTTER=disk build -q --no-cache -f ctx/Attempts >/dev/null
fi
FLASHBAKE_RUN_TMPFS=1 FLASHBAKE_TMPFS_MIB=1 FLASHBAKE_TIMINGS=1 \
    build -q --no-cache -f ctx/Reuse -o type=oci,dest=small.tar >small.id 2>small.log
! grep -q 'RUN upper in tmpfs' small.log
FLASHBAKE_SNAPSHOTTER=disk build -q --no-cache -f ctx/Reuse -o type=oci,dest=disk.tar >disk.id
cmp ram.tar small.tar
cmp ram.tar disk.tar
# A second command can use the normalized upper while a large tar is
# being committed. A write in that command must not change the first layer.
cat >ctx/Overlap <<'EOF'
FROM alpine:3.22
RUN dd if=/dev/zero of=/first bs=1M count=3 2>/dev/null && echo before >> /first
RUN cp /first /copy && echo after >/first
RUN test "$(tail -c 7 /copy)" = before && test "$(cat /first)" = after
EOF
FLASHBAKE_RUN_TMPFS=1 FLASHBAKE_TMPFS_MIB=96 FLASHBAKE_TIMINGS=1 \
    build --no-cache -f ctx/Overlap -o type=oci,dest=overlap.tar 2>overlap.log || { cat overlap.log; exit 1; }
if grep -q 'retained RUN snapshot' overlap.log; then
    grep -q 'overlap RUN commit' overlap.log
fi
(PATH=/nonexistent; build -f ctx/Overlap -o type=oci,dest=cached.tar) 2>cached.log || { cat cached.log; exit 1; }
test "$(grep -c 'CACHED RUN' cached.log)" = 3
FLASHBAKE_SNAPSHOTTER=disk build --no-cache -f ctx/Overlap -o type=oci,dest=serial.tar 2>serial.log
cmp overlap.tar serial.tar
cmp overlap.tar cached.tar
sed -i '3,$d' ctx/Overlap
cat >>ctx/Overlap <<'EOF'
RUN echo failed-once >&2 && exit 42
RUN echo should-not-run >&2
EOF
if build --no-cache -f ctx/Overlap >failed.id 2>overlap-failed.log; then
    exit 1
fi
test "$(grep -cx failed-once overlap-failed.log)" = 1
! grep -q 'should-not-run' overlap-failed.log
test ! -s failed.id
# Independent branches must retain distinct roots, including when a shared
# cache mount has to serialize their commands inside one build.
cat >ctx/Branches <<'EOF'
FROM alpine:3.22 AS left
RUN --mount=type=cache,id=branches,target=/cache,sharing=locked \
    mkdir /cache/lock && echo left >/artifact && sleep 0.05 && rmdir /cache/lock
FROM alpine:3.22 AS right
RUN --mount=type=cache,id=branches,target=/cache,sharing=locked \
    mkdir /cache/lock && echo right >/artifact && sleep 0.05 && rmdir /cache/lock
FROM alpine:3.22
COPY --from=left /artifact /left
COPY --from=right /artifact /right
RUN test "$(cat /left /right)" = "$(printf 'left\nright')"
EOF
build -q --no-cache -f ctx/Branches >branches.id
(PATH=/nonexistent; build -q -f ctx/Branches) | cmp - branches.id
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
