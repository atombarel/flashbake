#!/bin/sh
# Run only on a test engine. All tags created here use a random repository.
set -eu
cd "$(dirname "$0")/.."
bin=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
work=$(mktemp -d "${TMPDIR:-/var/tmp}/flashbake-shim-XXXXXXXX")
repo=$(basename "$work" | tr '[:upper:]' '[:lower:]')
real=$(command -v docker)
cleanup() {
    "$real" image rm "$repo:base" "$repo:second" "$repo:child" "$repo:other" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT
"$real" image inspect alpine:3.22 >/dev/null 2>&1 || "$real" pull alpine:3.22
cd "$work"
mkdir shim parent child
ln -s "$bin" shim/docker
export PATH="$work/shim:$PATH" FLASHBAKE_ENGINE=native FLASHBAKE_OFFLINE=1 FLASHBAKE_CACHE="$work/cache"
cat >parent/Dockerfile <<'EOF'
FROM alpine:3.22
COPY --link message /message
CMD ["cat", "/message"]
EOF
cat >child/Dockerfile <<EOF
FROM $repo:base
RUN test -s /message
CMD ["cat", "/message"]
EOF
run() {
    docker run --rm --network none --pull=never "$1"
}
echo one >parent/message
id=$(docker build -q --iidfile iid -t "$repo:base" -t "$repo:second" parent)
test "$id" = "$(cat iid)"
test "$id" = "$(docker image inspect --format '{{.Id}}' "$repo:second")"
test "$(run "$id")" = one
docker buildx build --network=none -q -t "$repo:child" child >/dev/null
test "$(run "$repo:child")" = one
# Start with only Docker's base, including an actual RUN in the child.
FLASHBAKE_TIMINGS=1 FLASHBAKE_CACHE="$work/fresh" docker build --network=none -q -t "$repo:child" child >fresh.id 2>fresh.log || { cat fresh.log; exit 1; }
grep -q 'Docker base transfer' fresh.log
test "$(run "$(cat fresh.id)")" = one
FLASHBAKE_FULL_LOAD=1 FLASHBAKE_CACHE="$work/full" docker build --network=none -q -t "$repo:child" child >full.id
cmp fresh.id full.id
echo two >parent/message
docker build -q -t "$repo:other" parent >/dev/null
docker image tag "$repo:other" "$repo:base"
docker image build --network=none -q -t "$repo:child" child >/dev/null
test "$(run "$repo:child")" = two
echo one >parent/message
docker build -q -t "$repo:base" parent >/dev/null
test "$(run "$repo:base")" = one
docker image rm "$repo:second" >/dev/null
docker build -q -t "$repo:second" parent >/dev/null
test "$(run "$repo:second")" = one
id=$(docker build -q parent)
test "$(run "$id")" = one
echo "Docker shim integration passed"
