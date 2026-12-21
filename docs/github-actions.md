# GitHub Actions

Flashbake has two actions, in the same way that Docker has `setup-buildx-action` and `build-push-action`:

- `atombarel/flashbake` builds a Dockerfile and pushes, loads or exports the image. Its inputs have the names of `docker/build-push-action`. It is the action listed on GitHub Marketplace.
- `atombarel/flashbake/setup` only installs Flashbake and prepares the runner, for workflows that run `flashbake` themselves.

Both run on Linux (amd64 and arm64) and macOS runners. On macOS, only Dockerfiles without `RUN` build. Pin the actions to a release tag: the tag also selects the Flashbake version.

## Build and push

```yaml
jobs:
  image:
    runs-on: ubuntu-24.04
    permissions:
      contents: read
      packages: write
    steps:
      - uses: actions/checkout@v4
      - uses: docker/login-action@v3
        with:
          registry: ghcr.io
          username: ${{ github.actor }}
          password: ${{ secrets.GITHUB_TOKEN }}
      - uses: atombarel/flashbake@v0.1.2
        with:
          push: ${{ github.event_name != 'pull_request' }}
          tags: ghcr.io/${{ github.repository }}:${{ github.sha }}
          cache-from: type=gha
          cache-to: type=gha,mode=max
```

The build action installs Flashbake if no earlier step did. Flashbake reads the credentials that `docker/login-action` writes to `~/.docker/config.json`. The tags and labels of `docker/metadata-action` work as they do with `docker/build-push-action`.

To switch from `docker/build-push-action`, remove `docker/setup-buildx-action` and replace `docker/build-push-action@v6` with `atombarel/flashbake@v0.1.2`. The `context`, `file`, `tags`, `labels`, `push`, `load`, `platforms`, `target`, `build-args`, `build-contexts`, `outputs`, `cache-from`, `cache-to`, `secrets`, `secret-files`, `secret-envs`, `ssh`, `provenance`, `sbom`, `annotations`, `no-cache` and `pull` inputs keep their meaning. The `imageid`, `digest` and `metadata` outputs too. Read [action.yml](../action.yml) for the full list.

## Run Flashbake yourself

```yaml
      - uses: atombarel/flashbake/setup@v0.1.2
      - run: flashbake build --push -t "ghcr.io/$GITHUB_REPOSITORY:$GITHUB_SHA" --cache-to type=gha,mode=max .
```

| Input | Default | Effect |
|---|---|---|
| `version` | the release of the action | A Flashbake version such as `0.1.1`, or `latest` |
| `prepare-runtime` | `true` | On Linux, install `crun` and `uidmap` if they are missing and allow unprivileged user namespaces, so that `RUN` executes in its sandbox |
| `docker-shim` | `false` | Send `docker build` and `docker buildx build` to Flashbake. Other `docker` commands still run Docker |
| `gha-cache` | `true` | Export `ACTIONS_RESULTS_URL` and `ACTIONS_RUNTIME_TOKEN`, so that `type=gha` works in `run` steps |

The outputs are `version`, `path` and `runtime` (`crun` or `none`).

The installer downloads the release binary, verifies it against `SHA256SUMS` and checks the version it reports. It keeps the binary in the tool cache of the runner, so a self-hosted runner downloads each version once.

## How RUN executes on a runner

On a GitHub-hosted Ubuntu runner, each `RUN` executes in its own `crun` container, in unprivileged user and mount namespaces. Ubuntu 24.04 restricts these namespaces with AppArmor, so the setup action sets `kernel.apparmor_restrict_unprivileged_userns=0` with `sudo`. The runner virtual machine is destroyed after the job.

A self-hosted runner without passwordless `sudo` must already have `crun` and unprivileged user namespaces. Otherwise the action warns, and only Dockerfiles without `RUN` build.

In a job that runs in a `container:`, namespaces are usually forbidden. The in-place runtime works there if the container is disposable and you trust the Dockerfile as much as the job script: set `FLASHBAKE_RUNTIME=pod` and `FLASHBAKE_POD_EPHEMERAL=1`, after you read [the in-place runtime](pod-mode.md).

## Security notes

- With `gha-cache: true`, every later step of the job can read the cache token. JavaScript actions receive this token in any case. Set `gha-cache: false` if the job runs code you do not trust after the setup step. The build action reads the token without exporting it.
- The secrets of the `secrets` input are written to files that only the runner user can read, in a directory removed after the build, and masked in the log.
- A workflow that runs for pull requests from forks gets a read-only `GITHUB_TOKEN`, so a push to GHCR fails there. Use `push: ${{ github.event_name != 'pull_request' }}`.

## Compared with Docker

`docker/build-push-action` needs a BuildKit builder, which `docker/setup-buildx-action` starts in a container. Flashbake is one process without a daemon, so there is no builder to start. Flashbake does not support every BuildKit feature: when it meets unsupported syntax and BuildKit is installed, as on GitHub-hosted runners, it hands the build to BuildKit. Set `FLASHBAKE_ENGINE=native` to get an error instead. See [What is supported](../README.md#what-is-supported).
