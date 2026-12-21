# Flashbake

[Français](README.fr.md) · [Benchmarks](benchmarks/README.md) · [Documentation](#documentation)

**A fast OCI image builder for the Dockerfiles you already have. One binary, no Docker daemon, no privileged runner.**

Flashbake reads a Dockerfile, executes it and pushes a standard OCI image to any registry. An ordinary, unprivileged Kubernetes pod is enough. In that same pod, Docker-in-Docker would need `privileged: true` and rootless BuildKit does not start.

- **Fast.** The lowest median time in all 24 scenarios measured against BuildKit, Kaniko and Docker-in-Docker: up to 6× faster on a first build, 3× to 40× after a source change, 2× to 5× when nothing changed. It also has the lowest peak memory on every workload.
- **Unprivileged.** `RUN` works in a default CI container: no daemon, no Docker socket, no user namespaces.
- **Compatible.** Multi-stage builds, `RUN --mount`, `COPY --link`, heredocs, build arguments and the flags of `docker build`. It even answers to the name `docker`.
- **Standard.** Registry push, OCI and Docker archives, multi-platform indexes, registry cache, SBOM and provenance.

> **Status:** 0.1.2, experimental. Tested on Linux amd64 and arm64.

## Benchmarks

Seconds to build and push: **Flashbake** against the fastest of BuildKit, Kaniko and Docker-in-Docker on the same Dockerfile. Each build runs alone in a new Kubernetes pod, as on an ephemeral CI runner. Median of three builds.

| Workload | First build | After a source change | Nothing changed |
|---|---:|---:|---:|
| Node.js with `npm ci` | **2.9** vs 7.0 | **0.15** vs 4.1 | **0.07** vs 0.33 |
| Go, multi-stage to distroless | **7.1** vs 19.5 | **7.3** vs 19.8 | **0.16** vs 0.45 |
| Python with `pip` | **2.8** vs 5.7 | **0.09** vs 2.7 | **0.06** vs 0.29 |
| Debian with `apt-get` | **14.8** vs 16.8 | **0.10** vs 4.1 | **0.06** vs 0.21 |
| Prebuilt Node.js app, `COPY` only | **7.9** vs 49.8 | **3.9** vs 53.7 | **3.7** vs 7.2 |
| Static site, multi-stage | **0.21** vs 0.70 | **0.21** vs 0.68 | **0.06** vs 0.20 |

For the last two columns, the build cache is stored in the registry. Flashbake and Kaniko ran in default unprivileged pods; BuildKit and Docker-in-Docker needed privileged ones. With `COPY --link` added to the Dockerfile, BuildKit builds the prebuilt Node.js app in 28.6 s, then 25.0 s after a source change.

Measured on 20 December 2026 at commit `83686fa`, on one node with 12 cores and 32 GB (RKE2, containerd). These numbers are for throwaway CI pods: on a workstation that keeps a warm daemon and a local cache, Docker rebuilds some projects faster. [All 444 builds, the method, the caveats and how to reproduce](benchmarks/README.md).

## Quick start

**Ubuntu 26.04 and 24.04** — For builds with `RUN`, use the [Ubuntu package](docs/ubuntu.md). It installs `crun`, `uidmap` and the AppArmor profile for `/usr/bin/flashbake`. The script below installs only the executable.

Install the Linux binary (Intel or ARM64) in `~/.local/bin`. The installer verifies the SHA-256 checksum and version before replacing an existing binary.

```sh
curl -fsSL https://github.com/atombarel/flashbake/releases/latest/download/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
flashbake --version
```

To pin a version, replace `latest/download` with `download/v0.1.2`. You can also download the [binaries and checksums](https://github.com/atombarel/flashbake/releases/latest) separately.

```sh
git clone https://github.com/atombarel/flashbake.git
cd flashbake
flashbake build -t demo:hello -o type=oci,dest=hello.tar examples/hello
flashbake inspect demo:hello

# Build and push. Credentials come from ~/.docker/config.json or $DOCKER_CONFIG
flashbake build --push -t registry.example.com/team/app:1.0 .
```

The [example](examples/hello/Dockerfile) has no `RUN`, so it works on Linux with nothing else installed.

## GitHub Actions

```yaml
- uses: docker/login-action@v3
  with:
    registry: ghcr.io
    username: ${{ github.actor }}
    password: ${{ secrets.GITHUB_TOKEN }}
- uses: atombarel/flashbake@v0.1.2
  with:
    push: true
    tags: ghcr.io/${{ github.repository }}:${{ github.sha }}
    cache-from: type=gha
    cache-to: type=gha,mode=max
```

The inputs have the names of `docker/build-push-action`, and no builder needs to start first. `RUN` executes in a sandbox on Linux runners. To run `flashbake` in your own steps, use `atombarel/flashbake/setup@v0.1.2`, which installs it and checks the runner. Read [GitHub Actions](docs/github-actions.md).

## Kubernetes CI without a privileged pod

This replaces a Docker-in-Docker service or a Kaniko job. Set `FLASHBAKE_CI_IMAGE` to `ghcr.io/atombarel/flashbake:0.1.2-ci`. The GitLab job then needs no service, no socket and no special runner setting.

```yaml
build-image:
  image:
    name: "$FLASHBAKE_CI_IMAGE"   # the image built from ci/Dockerfile.pod
    entrypoint: [""]
  variables:
    IMAGE: "$CI_REGISTRY_IMAGE:$CI_COMMIT_SHA"
  script:
    - flashbake build -t "$IMAGE" .
    - export DOCKER_CONFIG="$(mktemp -d)"
    - auth="$(printf '%s:%s' "$CI_REGISTRY_USER" "$CI_REGISTRY_PASSWORD" | base64 -w0)"
    - printf '{"auths":{"%s":{"auth":"%s"}}}' "$CI_REGISTRY" "$auth" > "$DOCKER_CONFIG/config.json"
    - flashbake push "$IMAGE"
```

The job container must run as root with the default capabilities, which is the default for a Kubernetes pod. The credentials are written after the build, so they are not on disk while the Dockerfile commands run; write them first if your base image is private. A [complete job](ci/gitlab-ci.yml) is included. Read [Runtimes and security](#runtimes-and-security) before you enable this for a project.

A new runner starts with an empty disk, so keep the build cache in the registry, next to the image:

```sh
flashbake build --push -t "$IMAGE" \
  --cache-from type=registry,ref="$CI_REGISTRY_IMAGE/cache" \
  --cache-to type=registry,ref="$CI_REGISTRY_IMAGE/cache",mode=max .
```

Unchanged steps are skipped and unchanged layers are not uploaded again. A local directory, S3 and the GitHub Actions cache work too. In an unprivileged CI container, the cache export needs `FLASHBAKE_POD_CACHE_WRITE=1`. Set it on protected branches only: a job that can write the cache can change what later jobs build.

## Drop-in for `docker build`

Flashbake answers to the name `docker`. Put a link to it first in your `PATH`, and existing scripts keep working.

```sh
mkdir -p ~/.local/lib/flashbake
ln -s "$(command -v flashbake)" ~/.local/lib/flashbake/docker
export PATH="$HOME/.local/lib/flashbake:$PATH"

docker build -t app:dev .
```

`docker build`, `docker buildx build` and `docker image build` go to Flashbake, every other command to the real Docker client. If a Docker engine is present, the image is loaded into it, so `docker run app:dev` works afterwards.

## More recipes

```sh
# Without root on a Linux machine: each RUN gets its own sandboxed container
sudo apt install "./flashbake-linux-$(dpkg --print-architecture).deb"
flashbake build -t app:dev .

# One image index for two architectures
flashbake build --platform linux/amd64,linux/arm64 --push -t registry.example.com/team/app:1.0 .

# An OCI archive, an archive for `docker load`, or the files of the final stage
flashbake build -o type=oci,dest=image.tar .
flashbake build -o type=docker,dest=image.tar -t app:dev .
flashbake build -o type=local,dest=out .

# Validate a Dockerfile without running it
flashbake build --check .
```

A `RUN` for another architecture needs QEMU (`binfmt_misc`) and the sandboxed runtime. In an unprivileged CI container, build one platform per job.

## Runtimes and security

Flashbake picks a runtime at the first `RUN` that is not in the cache. Dockerfiles without `RUN` need none.

| Runtime | Picked when | A `RUN` executes in | A malicious `RUN` can reach |
|---|---|---|---|
| Sandboxed | The kernel allows user and mount namespaces: workstations, virtual machines, pods with `hostUsers: false` | Its own OCI container, started with `crun` | That sandbox |
| In place | Namespaces are forbidden, and Flashbake runs as root in a disposable container built from the CI image | The file system of the job container itself, as with Kaniko | The job container: its token, variables and registry credentials |

For comparison, a privileged Docker-in-Docker runner or a mounted Docker socket gives a malicious `RUN` the node.

In place, Flashbake replaces the root file system of the job container with that of the build stage, runs the command as an ordinary process, then records the changed files as an OCI layer. Its own files stay under `/flashbake`. A `RUN` therefore has the same power as the job script. Use this runtime for Dockerfiles and base images you trust as much as that script, in a container that is destroyed after the job. For merge requests from forks or a multi-tenant build service, use the sandboxed runtime.

Outside its CI image, Flashbake refuses the in-place runtime unless you set `FLASHBAKE_RUNTIME=pod` and `FLASHBAKE_POD_EPHEMERAL=1`. It always refuses it on a machine whose first process is `systemd` or `init`. If no runtime is available, the build stops with an explanation.

## What is supported

| Area | Supported |
|---|---|
| Contexts | Directory, standard input, tar archive, Git, HTTP(S), `--build-context`, `.dockerignore` |
| Stages | `FROM`, `scratch`, `--target`, `COPY --from`, `ONBUILD`, independent stages in parallel |
| Files | `COPY` and `ADD` with `--chown`, `--chmod`, `--link`, `--exclude`, `--parents`, `--checksum`, heredocs, archives, URLs, Git |
| Commands | `RUN` in shell, JSON or heredoc form, `SHELL`, `USER`, `--network`, mounts of type `cache`, `secret`, `ssh`, `bind` and `tmpfs` |
| Configuration | `ARG`, `ENV`, `LABEL`, `WORKDIR`, `ENTRYPOINT`, `CMD`, `EXPOSE`, `VOLUME`, `HEALTHCHECK`, `STOPSIGNAL` |
| Outputs | Registry, local store, OCI archive, Docker archive, local directory, Docker engine (`--load`), annotations, SBOM, provenance |
| Cache | `--cache-from` and `--cache-to` with a registry, a directory, S3 or GitHub Actions |
| Platforms | Linux amd64, arm64, arm/v7, 386, ppc64le, s390x, riscv64. Windows images: file and configuration instructions only |
| Registries | Docker credentials, mirrors, private certificates, retries, cross-repository blob mounts |

When Flashbake meets syntax it does not support and BuildKit is installed, it hands the build to BuildKit. Set `FLASHBAKE_ENGINE=native` to get an error instead.

## Limits

- **Experimental.** Version 0.1.2 targets trusted, single-user environments.
- **In-place runtime.** One platform per job. No CPU or memory limit per `RUN`: `--memory`, `--cpus` and `--device` are refused, and the limits of the container apply. `RUN` instructions of different stages run one after the other. `RUN --mount` is emulated: a cache mount is a directory moved in and out, a bind mount is a copy.
- **macOS and Windows.** macOS is a development host only: `RUN` needs Linux. Flashbake writes the layers of Windows images but cannot run their commands.
- **Not bit-identical to BuildKit.** Image content is equivalent, but digests, history and timestamps differ. Flashbake has its own cache keys and cannot read a BuildKit cache.
- **Local store.** It grows until you run `flashbake prune`.

## Documentation

[GitHub Actions](docs/github-actions.md) · [CI image releases](docs/ci-image.md) · [Cloud authentication](docs/cloud-auth.md) · [Kaniko CLI migration](docs/kaniko.md) · [Snapshots and path exclusions](docs/snapshots.md)

- [Dockerfile compatibility](compat/README.md) · [Live project results](https://atombarel.github.io/flashbake/) · BuildKit and native Flashbake on Linux amd64 and arm64
- [Benchmarks](benchmarks/README.md): every result, the method, raw data, reproduction scripts
- [Practical guide](docs/guide.fr.md): installation, Docker shim, CI image, compression, memory settings, tests
- [Engine reference](docs/native.md): platforms, registries, contexts, mounts, shared cache, exports
- [In-place runtime](docs/pod-mode.md): design, security model, differences from Docker

## Build from source

```sh
# The binary, on Linux
cargo build --release --locked

# The static binary and the CI image, on Linux (needs musl-tools and Docker)
target="$(uname -m)-unknown-linux-musl"
rustup target add "$target"
env "CC_$(echo "$target" | tr - _)=musl-gcc" cargo build --release --locked --target "$target"
mkdir -p target/pod-image
cp "target/$target/release/flashbake" target/pod-image/
ci/build-pod.sh flashbake:ci target/ci.tar
docker load -i target/ci.tar

# Tests
cargo test --release --locked
python3 scripts/test-pod.py flashbake:ci   # in-place runtime, in throwaway Docker containers
./scripts/test-linux.sh                    # sandboxed runtime, on Linux
```

## Contributing and security

Report a Dockerfile that BuildKit builds and Flashbake does not with the [incompatibility form](https://github.com/atombarel/flashbake/issues/new?template=dockerfile-incompatibility.yml). Read [CONTRIBUTING.md](CONTRIBUTING.md) to build, test and add a compatibility case. Report vulnerabilities privately, as described in [SECURITY.md](SECURITY.md).

## License

Flashbake is licensed under the [Apache License 2.0](LICENSE). See [NOTICE](NOTICE).
