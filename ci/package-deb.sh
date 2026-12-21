#!/bin/sh
# Usage: ci/package-deb.sh VERSION STATIC_BINARY
set -eu
version=$1
case "$(LC_ALL=C file -Lb "$2")" in
    "ELF 64-bit LSB "*x86-64,*) arch=amd64 ;;
    "ELF 64-bit LSB "*aarch64,*) arch=arm64 ;;
    *) echo "Expected a Linux amd64 or arm64 executable" >&2; exit 1 ;;
esac
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
install -Dm755 "$2" "$root/usr/bin/flashbake"
install -Dm644 packaging/ubuntu/flashbake "$root/etc/apparmor.d/flashbake"
install -d "$root/DEBIAN"
install -m755 packaging/ubuntu/postinst packaging/ubuntu/prerm "$root/DEBIAN/"
cat > "$root/DEBIAN/control" <<CONTROL
Package: flashbake
Version: $version
Architecture: $arch
Maintainer: Flashbake <atombarel@users.noreply.github.com>
Depends: apparmor (>= 4), crun, uidmap, util-linux, ca-certificates
Description: Daemonless OCI image builder with rootless RUN support
Homepage: https://github.com/atombarel/flashbake
CONTROL
dpkg-deb --root-owner-group --build "$root" "flashbake-linux-$arch.deb"
