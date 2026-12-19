#!/bin/sh
# Exercise both direct key loading and forwarding of a live OpenSSH agent.
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
work=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-ssh-XXXXXXXX")
cleanup() {
    if [ -n "${agent:-}" ]; then kill "$agent" || true; wait "$agent" || true; fi
    rm -rf "$work"
}
trap cleanup EXIT
export FLASHBAKE_ENGINE=native FLASHBAKE_OFFLINE=1
export FLASHBAKE_CACHE="$work/this/cache/directory/is/deliberately/longer/than/a/Unix/domain/socket/path/allows"
cd "$work"
ssh-keygen -q -t ed25519 -N '' -f identity
export SSH_AUTH_SOCK="$work/forwarded"
ssh-agent -D -a "$SSH_AUTH_SOCK" >/dev/null &
agent=$!
i=0
while ! test -S "$SSH_AUTH_SOCK"; do
    i=$((i + 1))
    test "$i" -lt 100
    sleep .05
done
ssh-add -q identity
before=$(stat -c '%u:%g:%a' "$SSH_AUTH_SOCK")
fingerprint=$(ssh-add -l | awk '{print $2}')
# Use the host's ssh-add and only its runtime libraries as an offline fixture.
mkdir -p ctx/root/etc
echo 'root:x:0:0:root:/root:/bin/sh' >ctx/root/etc/passwd
client=$(command -v ssh-add)
cp --parents -L "$client" ctx/root
ldd "$client" | awk '{for(i=1;i<=NF;i++) if($i ~ /^\//) print $i}' |
while read -r lib; do cp --parents -L "$lib" ctx/root; done
cat >ctx/Dockerfile <<EOF
FROM scratch
COPY root /
RUN --mount=type=ssh,required=true,mode=0600 ["$client","-l"]
EOF
for ssh in default default="$work/identity"; do
    "$bin" build --network=none --no-cache --ssh "$ssh" -o type=local,dest=result ctx 2>log || { cat log; exit 1; }
    grep -Fq "$fingerprint" log
    test ! -e result/run/buildkit/ssh_agent.0
done
# A remote worker takes its socket from the transport. Keep the agent off
# the controller and verify that a local private key cannot be sent instead.
cat >worker <<'SCRIPT'
#!/bin/sh
exec env FLASHBAKE_CACHE="$PEER_STORE" SSH_AUTH_SOCK="$PEER_AGENT" "$PEER_BIN" "$@"
SCRIPT
chmod +x worker
(
    export PEER_BIN="$bin" PEER_STORE="$work/peer" PEER_AGENT="$SSH_AUTH_SOCK"
    export FLASHBAKE_WORKER="$work/worker"
    unset SSH_AUTH_SOCK
    "$bin" build --network=none --no-cache --ssh default -o peer-result ctx 2>log || { cat log; exit 1; }
    grep -Fq "$fingerprint" log
    test ! -e peer-result/run/buildkit/ssh_agent.0
    test -z "$(ls -A "$PEER_STORE/v2/work")"
    if "$bin" build --network=none --ssh default="$work/identity" ctx 2>log; then exit 1; fi
    grep -q 'agent forwarded by the transport' log
)
test "$(stat -c '%u:%g:%a' "$SSH_AUTH_SOCK")" = "$before"
test -z "$(ls -A "$FLASHBAKE_CACHE/v2/work")"
echo "SSH forwarding and private agent passed (uid $(id -u))"
