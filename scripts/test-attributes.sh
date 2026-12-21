#!/bin/sh
# Linux-only privilege and filesystem checks using a disposable rootfs.
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
work=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-metadata-XXXXXXXX")
trap 'rm -rf "$work"' EXIT
cd "$work"
export FLASHBAKE_ENGINE=native FLASHBAKE_OFFLINE=1 FLASHBAKE_CACHE="$work/store"
mkdir -p ctx/tree
for tool in id getcap setcap; do
    file=$(command -v "$tool")
    cp -L "$file" "ctx/tree/$tool"
    ldd "$file" | awk '{for(i=1;i<=NF;i++) if($i ~ /^\//) print $i}' |
    while read -r lib; do cp --parents -L "$lib" ctx/tree; done
done
cp ctx/tree/id ctx/tree/program
chmod 4755 ctx/tree/id
ln ctx/tree/program ctx/tree/alias
mkfifo ctx/tree/pipe
# Some test environments restrict mknod even for uid 0.
mknod ctx/tree/char c 1 3 2>/dev/null || true
python3 -c 'import os;os.setxattr("ctx/tree/program","user.flashbake",b"\x00fixture\xff")'
cat >ctx/Dockerfile <<'EOF'
FROM scratch
COPY tree /
RUN ["/setcap", "cap_net_bind_service=ep", "/program"]
RUN ["/getcap", "/program"]
USER 123:321
RUN ["/id", "-u"]
EOF
"$bin" build --network=none --no-cache -o type=tar,dest=out.tar -o type=local,dest=local ctx 2>log || { cat log; exit 1; }
grep -q 'cap_net_bind_service=ep' log
# As in BuildKit, a setuid program elevates unless no-new-privileges is set.
grep -qx '0' log || { cat log; exit 1; }
"$bin" build --network=none --security-opt=no-new-privileges -t nosuid ctx 2>log || { cat log; exit 1; }
grep -qx '123' log || { cat log; exit 1; }
python3 - <<'PY'
import os, stat, tarfile
assert not os.stat("local/id").st_mode & 0o4000
assert "security.capability" not in os.listxattr("local/program")
assert os.getxattr("local/program", "user.flashbake") == b"\x00fixture\xff"
with tarfile.open('out.tar') as tar:
    entries = {item.name.removeprefix('./'):item for item in tar}
    assert entries['pipe'].isfifo()
    if os.path.exists("ctx/tree/char"):
        assert entries['char'].ischr() and (entries['char'].devmajor, entries['char'].devminor) == (1, 3)
        assert stat.S_ISCHR(os.stat('local/char').st_mode)
    assert entries['program'].pax_headers['SCHILY.xattr.user.flashbake'].encode('utf-8','surrogateescape') == b'\x00fixture\xff'
    assert 'SCHILY.xattr.security.capability' in entries['program'].pax_headers
    assert entries['id'].mode & 0o4000, entries['id']
PY
echo "Linux file capabilities, xattrs and setuid policy passed"
