#!/bin/sh
# Usage: ci/package-cli.sh VERSION DIRECTORY
set -eu
version=$1
dir=$2
sed "s/@VERSION@/$version/g" scripts/install.sh >"$dir/install.sh"
sh -n "$dir/install.sh"
cd "$dir"
shasum -a 256 flashbake-linux-amd64 flashbake-linux-arm64 \
    flashbake-linux-amd64.deb flashbake-linux-arm64.deb install.sh >SHA256SUMS
shasum -a 256 -c SHA256SUMS
