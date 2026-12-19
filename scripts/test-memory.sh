#!/bin/sh
# Exercise real cgroup v2 limits without changing the caller's cgroup.
# Usage as root on a disposable systemd machine: test-memory.sh USER
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
user=${1:?Pass a non-root account}
test "$(id -u)" = 0
test "$(id -u "$user")" != 0
test -e /sys/fs/cgroup/memory.max
work=$(mktemp -d /var/tmp/flashbake-cgroup-XXXXXXXX)
trap 'rm -rf "$work"' EXIT
chmod 0755 "$work"
install -d -o "$user" -m 0700 "$work/base"
runuser -u "$user" -- env FLASHBAKE_CACHE="$work/base" "$bin" pull --no-unpack node:24-alpine
for limit in 192 1024; do
    dest="$work/$limit"
    install -d -o "$user" -m 0700 "$dest" "$dest/v2"
    cp -al "$work/base/v2/bases" "$work/base/v2/blobs" "$dest/v2/"
    systemd-run --quiet --collect --wait --pipe \
        -p "User=$user" -p "MemoryMax=${limit}M" -p MemorySwapMax=0 \
        --setenv=FLASHBAKE_ENGINE=native --setenv=FLASHBAKE_OFFLINE=1 \
        --setenv=FLASHBAKE_SNAPSHOTTER=tmpfs --setenv=FLASHBAKE_TIMINGS=1 --setenv="FLASHBAKE_CACHE=$dest" \
        "$bin" build --network=none -o "type=oci,dest=$dest/app.tar" "$PWD/examples/node" \
        >"$work/$limit.log" 2>&1 || { cat "$work/$limit.log"; exit 1; }
    echo "MemoryMax=${limit}M"
    grep 'snapshot tmpfs' "$work/$limit.log"
    budget=$(awk '/snapshot tmpfs limit/ { print $5 }' "$work/$limit.log")
    test "$budget" -gt 0
    test "$budget" -le "$((limit / 2))"
done
grep -q 'snapshot on disk' "$work/192.log"
if grep -q 'snapshot on disk' "$work/1024.log"; then
    echo "Unexpected fallback to disk with 1 GiB available" >&2
    exit 1
fi
cmp "$work/192/app.tar" "$work/1024/app.tar"
echo 'cgroup memory integration passed'
