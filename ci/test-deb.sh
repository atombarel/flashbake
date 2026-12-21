#!/bin/sh
# Disposable Ubuntu runners only. The build itself must run as the runner user.
set -eu
test "$(id -u)" != 0
key=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
before=$(cat "$key")
restricted=false
if ! unshare --user --mount true 2>/dev/null; then restricted=true; fi
sudo apt-get update -qq
sudo apt-get install -y --no-install-recommends "./$1" busybox-static
test "$(/usr/bin/flashbake --version)" = "flashbake $2"
sudo grep -q '^flashbake (' /sys/kernel/security/apparmor/profiles
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
mkdir "$dir/context"
cp /bin/busybox "$dir/context/"
cat > "$dir/context/Dockerfile" <<'DOCKERFILE'
FROM scratch
COPY busybox /bin/busybox
RUN ["/bin/busybox","sh","-c","echo ok > /result"]
RUN ["/bin/busybox","grep","ok","/result"]
DOCKERFILE
FLASHBAKE_CACHE="$dir/cache" /usr/bin/flashbake build --no-cache -o "type=oci,dest=$dir/image.tar" "$dir/context"
test -s "$dir/image.tar"
test "$(cat "$key")" = "$before"
if "$restricted" && unshare --user --mount true 2>/dev/null; then
    echo "Unexpected namespace access outside Flashbake" >&2
    exit 1
fi
