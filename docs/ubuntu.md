# Ubuntu 26.04 and 24.04

Flashbake targets Linux amd64 and arm64. The Ubuntu package installs the static executable at `/usr/bin/flashbake`, an AppArmor profile and the runtime dependencies. Installation requires an administrator. Run builds as an ordinary user.

## Install from the release

```sh
set -eu
name=flashbake-linux-$(dpkg --print-architecture).deb
url=https://github.com/atombarel/flashbake/releases/download/v0.1.3
mkdir -p target/ubuntu
curl -fsSL "$url/$name" -o "target/ubuntu/$name"
curl -fsSL "$url/SHA256SUMS" -o target/ubuntu/SHA256SUMS
(cd target/ubuntu && grep -F "  $name" SHA256SUMS | sha256sum -c -)
sudo apt install "./target/ubuntu/$name"
```

No APT repository is required. Run the following build from the Flashbake checkout.

## Verify the runtime

```sh
command -v flashbake
grep "^$(id -un):" /etc/subuid /etc/subgid
/usr/bin/flashbake build --no-cache -o type=oci,dest=target/ubuntu-test.tar examples/multistage
```

Check for `runtime: crun`. A copy in `~/.local/bin` can shadow the packaged binary. Use the absolute path or a symlink. Ensure the build user has subordinate UID and GID ranges for images with multiple owners. OverlayFS and private mounts must also be available.

## Security and removal

The package uses Ubuntu's [AppArmor user namespace exception](https://documentation.ubuntu.com/release-notes/24.04/). It attaches an unconfined profile with the `userns,` permission to the root-owned executable. It grants no host root identity and changes no sysctl. The permission can be inherited by child processes, including `unshare`. The profile does not confine arbitrary build code. Use trusted runners and tool paths. Keep untrusted jobs isolated in disposable VMs.

Standalone `unshare --user --mount true` may still fail. This is expected. Use `sudo apt remove flashbake` to unload the package profile and remove the binary. Put local profile additions in `/etc/apparmor.d/local/flashbake`.
