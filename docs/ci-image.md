# Flashbake CI pod image

The [CI pod image workflow](../.github/workflows/ci-image.yml) targets
`ghcr.io/atombarel/flashbake:<version>-ci` for Linux amd64 and arm64.
For example, publishing GitHub release `v0.1.0` would produce
`ghcr.io/atombarel/flashbake:0.1.0-ci`. Check the successful workflow
summary for the actual reference and pin its multi-platform digest in
`FLASHBAKE_CI_IMAGE` in the [GitLab example](../ci/gitlab-ci.yml).

**Use a fresh, disposable container as root for trusted jobs only.**
The first uncached pod RUN replaces the container root. Commands have the
job's privileges and may access its secrets. Keep the workspace on a mount,
use a fresh store, and never mount the Docker socket. See
[pod mode](pod-mode.md) for the runtime checks and exclusions.

The scratch image includes static Flashbake, BusyBox, CA certificates and
the pod marker under `/flashbake`. It defaults to `sh` with no entrypoint.
Use `flashbake build` from the job shell. The initial filesystem also has
`/kaniko/executor` linked to `/flashbake/bin/flashbake`. The CLI determines
which Kaniko options work. Only rely on that link at startup because
`/kaniko` can disappear during a build.

Each Linux runner uses the freshly compiled Flashbake executable to build
its own image with the native engine. Docker starts a disposable pod from the
pinned v0.1.0 image with the new executable mounted read-only as its entrypoint.
The build has no Docker socket or privileged mode. Docker loads the resulting
archive for smoke tests. Podman
assembles the two original Flashbake archives for publication.

## Verify before release

Run **CI pod image** manually in Actions to build both native images,
run the offline smoke test on each and inspect the combined manifest.
Manual runs skip registry login and push. The runners need access to the
Ubuntu arm64 and amd64 hosted runner pools.

For a local check on native Linux with Docker, Rust, musl-tools and CMake,
run from the repository root in Bash or Zsh.

```sh
target="$(uname -m)-unknown-linux-musl"
rustup target add "$target"
env "CC_${target//-/_}=musl-gcc" cargo build --release --locked --target "$target"
mkdir -p target/pod-image
cp "target/$target/release/flashbake" target/pod-image/
ci/build-pod.sh flashbake:ci-local target/ci.tar
docker load -i target/ci.tar
version=$(cargo pkgid | sed 's/.*[@#]//')
ci/smoke-pod.sh flashbake:ci-local "$version"
```

The test checks the version, executor link and pod environment, then builds
a scratch stage with a real RUN and checks its output and OCI archive.
It runs without network, host mounts or elevated container privileges.

## Release

Publish a GitHub release whose tag is `v` followed by the exact Cargo
package version. A tag push alone does nothing. Prerelease suffixes must
also match. The workflow loads the two tested archives, checks the platform
list, and pushes one versioned manifest using the repository token with
`packages: write`. It creates no rolling tags. For an existing GHCR package,
grant the repository write access. After the first publication, verify
package visibility before configuring anonymous pulls.
