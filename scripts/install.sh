#!/bin/sh
# The release job substitutes the version before publishing this script.
set -eu
install_flashbake() {
    version='@VERSION@'
    case "$(uname -s)" in
        Darwin) os=macos ;;
        Linux) os=linux ;;
        *) echo "Flashbake requires Linux or macOS" >&2; exit 1 ;;
    esac
    case "$(uname -m)" in
        arm64|aarch64) arch=arm64 ;;
        x86_64|amd64) arch=amd64 ;;
        *) echo "Unsupported CPU: $(uname -m)" >&2; exit 1 ;;
    esac
    name="flashbake-$os-$arch"
    url="https://github.com/atombarel/flashbake/releases/download/v$version"
    dest=${FLASHBAKE_INSTALL_DIR:-"$HOME/.local/bin"}
    case "$dest" in /*) ;; *) echo "Use an absolute installation directory" >&2; exit 1 ;; esac
    mkdir -p "$dest"
    if [ -d "$dest/flashbake" ]; then
        echo "$dest/flashbake is a directory" >&2
        exit 1
    fi
    tmp=$(mktemp -d "$dest/.flashbake.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    for file in SHA256SUMS "$name"; do
        curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 "$url/$file" -o "$tmp/$file"
    done
    (
        cd "$tmp"
        awk -v file="$name" '$2 == file { print $1 "  " file; n++ } END { exit n != 1 }' SHA256SUMS >check
        if command -v sha256sum >/dev/null 2>&1; then
            sha256sum -c check
        else
            shasum -a 256 -c check
        fi
        chmod 755 "$name"
        test "$(./"$name" --version)" = "flashbake $version"
        mv -f "$name" "$dest/flashbake"
    )
    echo "Installed Flashbake $version at $dest/flashbake"
    case ":${PATH:-}:" in
        *":$dest:"*) ;;
        *) echo "Add $dest to your PATH to run flashbake." ;;
    esac
}
install_flashbake
