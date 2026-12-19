#!/bin/sh
# Install the optional standalone BuildKit / Buildx pair into an empty,
# user-owned directory. Does not install Docker or change shell config.
set -eu
[ "$(uname -s):$(uname -m)" = Linux:x86_64 ] || {
    echo 'Only Linux x86-64 is supported by this installer.' >&2
    exit 1
}
dest=${1:-"$HOME/.local/lib/flashbake/buildkit-0.35.2-buildx-0.39.1"}
if [ -e "$dest" ]; then
    echo "$dest already exists. Choose a new directory." >&2
    exit 1
fi
for command in curl tar sha256sum rootlesskit newuidmap newgidmap; do
    command -v "$command" >/dev/null || { echo "Missing $command" >&2; exit 1; }
done
mkdir -p "$(dirname "$dest")"
work=$(mktemp -d "$(dirname "$dest")/.flashbake-tools.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
curl -fLSs --proto '=https' --retry 3 -o "$work/buildkit.tgz" \
  https://github.com/moby/buildkit/releases/download/v0.35.2/buildkit-v0.35.2.linux-amd64.tar.gz
curl -fLSs --proto '=https' --retry 3 -o "$work/docker-buildx" \
  https://github.com/docker/buildx/releases/download/v0.39.1/buildx-v0.39.1.linux-amd64
(
    cd "$work"
    sha256sum -c - <<'EOF'
4c4f173e211d644cc02b04f6af5701d570888edcc28509e2b2835fa1cff49b67  buildkit.tgz
903090816da68f8bc1a2ff5346dd163a5adacfce4548d003c75df42cd47a9bf4  docker-buildx
EOF
    tar xzf buildkit.tgz bin/buildkitd bin/buildkit-runc
    chmod 0755 docker-buildx
    mv docker-buildx bin/docker-buildx
    bin/buildkitd --version
    bin/docker-buildx version
)
mv -T "$work/bin" "$dest"
printf 'Installed compatibility tools in %s\n' "$dest"
printf 'Add this directory to PATH and set FLASHBAKE_BUILDX to %s/docker-buildx.\n' "$dest"
