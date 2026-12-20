# Flashbake

[Français](README.fr.md) · [Benchmarks](benchmarks/README.md) · [Documentation](#documentation)

**Build container images from the Dockerfiles you already have, fast, with no Docker daemon and no privileged CI runner.**

Flashbake is one binary. It reads a Dockerfile, executes it and pushes a standard OCI image to any registry. It runs inside an ordinary Kubernetes pod, where Docker-in-Docker needs `privileged: true` and rootless BuildKit cannot start.

- **It runs where Docker cannot.** `RUN` instructions work in a default, unprivileged CI container: no daemon, no Docker socket, no user namespaces required.
- **It is fast.** Across six workloads on Kubernetes, Flashbake wins every measured scenario: a first build is up to 6 times faster than BuildKit, Kaniko or Docker-in-Docker, a rebuild after a source change 3 to 40 times faster, and an unchanged rebuild with a registry cache 2 to 5 times faster than the best of them.
- **Your Dockerfile stays as it is.** Multi-stage builds, `RUN --mount`, `COPY --link`, heredocs and build arguments are supported, with the flags of `docker build`.
- **The result is standard.** OCI images, registry push, OCI and Docker archives, multi-platform indexes, SBOM and provenance attestations.

> **Status.** Version 0.1.0, experimental. Tested on Linux amd64 and arm64. On macOS, Flashbake builds images whose Dockerfile has no `RUN`.

## How fast is it?

Six workloads, built and pushed on a Kubernetes cluster. Every build runs alone in a new pod, as on an ephemeral CI runner. The times are the median of three builds, in seconds. Flashbake and Kaniko ran in default unprivileged pods. BuildKit and Docker-in-Docker needed privileged pods on this cluster.

### First build, nothing cached

| Workload | Flashbake | BuildKit | Kaniko | Docker-in-Docker |
|---|---:|---:|---:|---:|
| Node.js with `npm ci` | **2.9** | 7.0 | 7.0 | 7.4 |
| Go, multi-stage to distroless | **7.1** | 22.4 | 25.7 | 19.5 |
| Python with `pip` | **2.8** | 5.7 | 5.7 | 6.3 |
| Debian with `apt-get` | **14.8** | 16.8 | 19.0 | 19.9 |
| Prebuilt Node.js app, `COPY` only | **7.9** | 49.8 | 56.1 | 62.3 |
| Static site, multi-stage | **0.21** | 0.70 | 0.70 | 0.91 |

### After a source change, with the cache in the registry

| Workload | Flashbake | BuildKit | Kaniko | Docker-in-Docker |
|---|---:|---:|---:|---:|
| Node.js with `npm ci` | **0.15** | 4.9 | 4.1 | 7.2 |
| Go, multi-stage to distroless | **7.3** | 21.2 | 25.7 | 19.8 |
| Python with `pip` | **0.09** | 3.2 | 2.7 | 6.3 |
| Debian with `apt-get` | **0.10** | 4.1 | 6.8 | 20.1 |
| Prebuilt Node.js app, `COPY` only | **3.9** | 53.7 | 63.6 | 60.8 |
| Static site, multi-stage | **0.21** | 0.68 | 0.69 | 0.91 |

### Nothing changed, with the cache in the registry

| Workload | Flashbake | BuildKit | Kaniko | Docker-in-Docker |
|---|---:|---:|---:|---:|
| Node.js with `npm ci` | **0.07** | 0.33 | 4.0 | 7.1 |
| Go, multi-stage to distroless | **0.16** | 0.45 | 14.9 | 19.5 |
| Python with `pip` | **0.06** | 0.29 | 2.9 | 5.9 |
| Debian with `apt-get` | **0.06** | 0.21 | 6.8 | 20.2 |
| Prebuilt Node.js app, `COPY` only | **3.7** | 7.2 | 63.6 | 61.2 |
| Static site, multi-stage | **0.06** | 0.20 | 0.36 | 0.89 |

Docker-in-Docker has no cache between pods, so its column is the same build in the three tables. In the first table BuildKit also exports its cache. With `COPY --link` on both instructions, BuildKit builds the prebuilt Node.js app in 28.6 s the first time and 25.0 s after a source change.

Measured on 20 December 2026 at commit `83686fa` (competitor rows from the same node at `d73cc73`): one Kubernetes node (RKE2, containerd), 12 cores, 32 GB, network volume on SSD, no CPU limit. [All 444 builds, methods and how to reproduce](benchmarks/README.md).

### Tradeoffs and limits

- **Debian with `apt-get`, first build.** Flashbake is only 12% ahead of BuildKit: the time is `apt-get` itself.
- **The registry cache is not completely free.** On the Go example, a source change invalidates compilation and re-exports the compressed stage cache: 7.3 s with the cache versus 7.0 s without.
- **Compression level vs speed.** On the prebuilt Node.js app, Flashbake pushes 324 MB of layers (down from 445 MB after deduplicating unchanged `COPY` files) versus Docker-in-Docker's 310 MB (BuildKit `--link` 416 MB, Kaniko 463 MB), because Flashbake defaults to gzip level 2.
- **A warm, long-lived Docker daemon.** These numbers are for throwaway CI pods. On a workstation that keeps its daemon and local cache, Docker rebuilds some projects faster.

## Quick start

Build Flashbake with a current Rust toolchain, a C compiler and CMake, then build the smallest [example](examples/hello/Dockerfile).

```sh
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"

flashbake build -t demo:hello -o type=oci,dest=hello.tar examples/hello
flashbake inspect demo:hello
```

This example has no `RUN`, so it works on Linux and macOS without any other tool. To publish an image, run `flashbake build --push -t registry.example.com/team/app:1.0 .` Flashbake reads registry credentials from the Docker client configuration (`~/.docker/config.json` or `$DOCKER_CONFIG`).

## Common setups

### Build images in Kubernetes CI without a privileged pod

This replaces a Docker-in-Docker service or a Kaniko job. Build the CI image once from [ci/Dockerfile.pod](ci/Dockerfile.pod) (see [Build from source](#build-from-source)) and push it to your registry. The GitLab job then needs no service, no socket and no special runner setting.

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

The job container must run as root with the default capabilities, which is the default for a Kubernetes pod. The job writes the registry credentials after the build, so they are not on disk while the Dockerfile commands run. If your base image is private, write them before the build. A [complete job](ci/gitlab-ci.yml) is included. Read [Is it safe?](#is-it-safe) before you enable this for a project.

### Reuse work between throwaway CI jobs

A new runner starts with an empty disk. Store the build cache in your registry, next to the image.

```sh
flashbake build --push -t "$IMAGE" \
  --cache-from type=registry,ref="$CI_REGISTRY_IMAGE/cache" \
  --cache-to type=registry,ref="$CI_REGISTRY_IMAGE/cache",mode=max .
```

Unchanged steps are skipped and unchanged layers are not uploaded again. Local directories, S3 and the GitHub Actions cache are accepted too. In an unprivileged CI container, set `FLASHBAKE_POD_CACHE_WRITE=1` to allow the cache export, and do it on protected branches only: a job that can write the cache can change what later jobs build.

### Keep your `docker build` commands

Flashbake answers to the name `docker`. Put a link to it first in your `PATH`, and existing scripts keep working.

```sh
mkdir -p ~/.local/lib/flashbake
ln -s "$(command -v flashbake)" ~/.local/lib/flashbake/docker
export PATH="$HOME/.local/lib/flashbake:$PATH"

docker build -t app:dev .
```

`docker build`, `docker buildx build` and `docker image build` go to Flashbake. Every other command goes to the real Docker client. If a Docker engine is present, the image is loaded into it, so `docker run app:dev` works afterwards.

### Build on a Linux machine without root

On a workstation, a virtual machine or a runner that allows user namespaces, each `RUN` executes in its own sandboxed container under your ordinary account.

```sh
sudo apt-get install -y crun uidmap util-linux
flashbake build -t app:dev .
```

### Build for several platforms, or export files

```sh
# One image index for two architectures
flashbake build --platform linux/amd64,linux/arm64 --push -t registry.example.com/team/app:1.0 .

# An OCI archive, an archive for `docker load`, or the files of the final stage
flashbake build -o type=oci,dest=image.tar .
flashbake build -o type=docker,dest=image.tar -t app:dev .
flashbake build -o type=local,dest=out .
```

A `RUN` for another architecture needs QEMU (`binfmt_misc`) on the machine and the sandboxed runtime. Inside an unprivileged CI container, build one platform per job.

## How `RUN` works without privileges

Flashbake chooses a runtime at the first `RUN` that is not in the cache.

| Runtime | Chosen when | What a `RUN` executes in |
|---|---|---|
| Sandboxed | The kernel allows user and mount namespaces: workstations, virtual machines, pods with `hostUsers: false` | A separate OCI container started with `crun`, one per instruction |
| In place | Namespaces are forbidden, and Flashbake runs as root in a disposable container built from the CI image | The file system of the job container itself |

The in-place runtime follows the model of Kaniko. Flashbake replaces the root file system of the job container with the file system of the build stage, runs the command as an ordinary process, then records the files that changed as an OCI layer. Its own files live under `/flashbake` and are never touched. Outside its CI image, Flashbake refuses this runtime unless you set `FLASHBAKE_RUNTIME=pod` and `FLASHBAKE_POD_EPHEMERAL=1`. It always refuses to run on a machine whose first process is `systemd` or `init`.

If neither runtime is available, the build stops with an explanation. Dockerfiles without `RUN` need no runtime at all.

## Is it safe?

With the in-place runtime, a `RUN` instruction has the same power as the script of the CI job: it runs in the same container and can reach the same token and variables. That is less isolation than Docker gives to each `RUN`, and much more than a privileged runner gives to the whole job.

| Setup | What a malicious `RUN` can reach |
|---|---|
| Privileged runner, Docker-in-Docker | The node, then the other pods on it |
| Mounted Docker socket | The node |
| **Flashbake, in place** | The job container: its token, variables and registry credentials |
| **Flashbake, sandboxed** | The sandbox of that `RUN` |

Use the in-place runtime for Dockerfiles and base images you trust as much as the job script, in a container that is destroyed after the job. Do not use it for merge requests from forks or for a multi-tenant build service. For those, use the sandboxed runtime.

## Compatibility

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

`flashbake build --check` validates a Dockerfile without running it. Flashbake can also hand a build to BuildKit when it meets syntax it does not support and BuildKit is installed. Set `FLASHBAKE_ENGINE=native` to get an error instead.

## Limits

- **Experimental.** Version 0.1.0 targets trusted, single-user environments.
- **In-place runtime.** One platform per job. No CPU or memory limit per `RUN` (`--memory`, `--cpus` and `--device` are refused; the limits of the container apply). `RUN` instructions of different stages run one after the other. `RUN --mount` is emulated: a cache mount is a directory moved in and out, a bind mount is a copy.
- **macOS.** A development host only. `RUN` needs Linux.
- **Windows images.** Flashbake writes their layers but cannot run their commands.
- **Not bit-identical to BuildKit.** Image content is equivalent, but digests, history and timestamps differ. Flashbake has its own cache keys and cannot read a BuildKit cache.
- **Local store.** It grows until you run `flashbake prune`.

## Documentation

- [Practical guide](docs/guide.fr.md): installation, Docker shim, CI image, compression, memory settings, tests (in French)
- [Engine reference](docs/native.md): platforms, registries, contexts, mounts, shared cache, exports (in French)
- [In-place runtime](docs/pod-mode.md): design, security model, differences from Docker (in French)
- [Benchmarks](benchmarks/README.md): methods, raw data, reproduction scripts

## Build from source

```sh
# The binary, on Linux or macOS
cargo build --release --locked

# The static binary and the CI image, on Linux
target="$(uname -m)-unknown-linux-musl"
rustup target add "$target"
env "CC_$(echo "$target" | tr - _)=musl-gcc" cargo build --release --locked --target "$target"
mkdir -p target/pod-image
cp "target/$target/release/flashbake" target/pod-image/
docker build -t flashbake:ci -f ci/Dockerfile.pod target/pod-image

# Tests
cargo test --release --locked
python3 scripts/test-pod.py flashbake:ci   # in-place runtime, in throwaway containers
./scripts/test-linux.sh                    # sandboxed runtime, on Linux
```

The static build needs `musl-tools`. The test of the CI image uses Docker only to create the throwaway containers.
