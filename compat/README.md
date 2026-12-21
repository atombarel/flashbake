# Dockerfile compatibility

[Open the live report](https://atombarel.github.io/flashbake/).

This suite compares Docker Buildx (BuildKit) and the native Flashbake engine directly.
It needs Python 3.12+ and curl, Docker with Buildx, and a release build of Flashbake. Use a
disposable Linux worker with crun, uidmap and working user namespaces for RUN.
On macOS, the COPY matrix and scratch cases run locally with Docker. RUN needs
a Linux worker. Only run trusted fixtures. A test builds images and runs code.

```sh
cargo build --locked --release
python3 -m unittest discover -s compat
python3 compat/run.py --list
python3 compat/run.py --quick
python3 compat/run.py --suite local --runtime both
python3 compat/run.py --suite dockerfile,core
python3 compat/run.py --suite official
python3 compat/run.py --case official-grafana
python3 compat/run.py --suite projects
python3 compat/run.py --case petclinic --case redis
python3 compat/run.py --case copy-link-4-0444-1000 --case stages
python3 compat/run.py --suite copy --quick --out target/check-copy
python3 compat/report.py target/check-copy --suite copy --quick --platform linux/arm64
```

Set the report platform to match the worker. Use a separate output directory per
shard and run the report once on their common parent. Each run replaces its
results.jsonl. Failed cases keep a log with the recipe, commands and diff in
BuildKit / Flashbake order. A nonzero status means a build, runtime probe or
comparison failed. A BuildKit failure leaves the native result unknown.

## Continuous integration

The `compat` job in `.github/workflows/ci.yml` runs on every push. It builds the
static release binary, then runs `--suite local --runtime both`: every case that
needs no upstream project, under crun and in pod mode. `local` is the union of
`dockerfile`, `core`, `web`, `services`, `scripts`, `compiled` and `managed`.
The same job runs `scripts/test-e2e.sh`, the registry, cache, Docker, SSH and
pod integration scripts. `E2E_ONLY="pod registry"` runs a subset.

The `dockerfile` cases live in `compat/synthetic.py`. Each one is a few lines of
Dockerfile, an optional fixture and an optional expected output. Add a case
there when you fix a divergence that a small Dockerfile reproduces.

Flashbake follows the BuildKit sandbox. A `RUN` keeps `CAP_NET_RAW` and
`CAP_MKNOD` and starts without `no_new_privileges`. A new hard link to a file of
a lower layer is written as a copy. Pod mode moves a cache mount from another
device onto the root device, ignores the `size` of a `tmpfs` with a
warning, and keeps loopback and `ip link` working under `--network=none`.

No case checks the differences that remain:

- Rootless crun cannot create device nodes.
- Under `--network=none`, a pod `RUN` has `no_new_privileges`. Without
  `CAP_SYS_ADMIN`, the kernel requires it to install the filter. `ip addr` also
  lists the interfaces of the job.
- In pod mode, a write through one name of a hard link changes every name,
  where OverlayFS copies up only the name written. Flashbake warns when a `RUN`
  changes such a file. Splitting the links before each `RUN` would change what
  the command sees: link counts, `cp -a` and `tar` output.
- Pod mode refuses a read-only cache mount.

## Coverage

| Group | Cases | Focus |
| --- | ---: | --- |
| official | 50 | Server images, databases, brokers, CMSs, analytics, toolchains and runtimes |
| projects | 15 | Pinned upstream applications, libraries and tools |
| dockerfile | 80 | One feature or filesystem edge case each: parsing, variables, image configuration, COPY/ADD sources, names, modes, links, archives, RUN layer changes, identity, mounts and stages |
| core | 13 | scratch, stages, .dockerignore, archive extraction, heredoc, symlinks, image configuration, mounts |
| web | 5 | Go to scratch, npm offline, Node and Python |
| services | 3 | PostgreSQL, Redis and nginx |
| scripts | 4 | Bun TypeScript, Ruby, PHP and Python bytecode |
| compiled | 2 | Rust Cargo cache mount and static C++ |
| managed | 2 | Java JAR and .NET publish |
| copy (opt-in) | 500 | 5 source forms × 5 destinations × 5 modes × 4 ownership options |

The official suite rebuilds the maintainers’ Dockerfiles unchanged. Grafana uses
its tgz-builder stages on Alpine. Prometheus receives prometheus and promtool
in its release layout. Both use platform-specific release archives verified by
SHA-256. The other 48 contexts come from Docker Official Images recipes pinned
by repository commit. See [services.json](services.json) for versions, inputs,
file selections and probes. The comparison uses the same prepared context for
both engines. It does not compare the image digest with a registry publication.
Downloads inside RUN still depend on upstream package mirrors.

The report links to each upstream Dockerfile. Search by product name or stack.
Use `python3 compat/run.py --suite official --list` for the full selection.
For a focused run, for example, use the following command.

```sh
python3 compat/run.py --case official-redis --case official-mongo --case official-nats
```

Runtime checks vary by application. Redis, Memcached, MongoDB, MariaDB and
Mosquitto exercise local reads and writes. HTTP probes check running services.
Language and build images run small programs or offline builds. CMS checks
can cover just the PHP bootstrap or required extensions. They do not model a
production deployment with an external database.

The headline counts unique projects. Each must pass on both platforms. Local
examples and conformance fixtures have their own score. The 500 generated COPY
combinations are available with `--suite copy` or an explicit case name and are
excluded from the default run. No score estimates compatibility across all Dockerfiles.

## Upstream projects

[projects.json](projects.json) records the source revision, archive SHA-256,
expected output, stack, runtime probe and comparison paths. A single verified
checkout is shared by the two builders. Archive validation failures appear
as `source-error`. Update the checksum only after reviewing the upstream change.
GitHub can regenerate archives, and a tag can move.

- gojq, yq and whoami use their upstream Dockerfiles without edits.
- Spring PetClinic runs with H2. Vue RealWorld builds with its pinned theme
  submodule. Both applications and whoami answer HTTP requests on a temporary
  loopback port.
- The FastAPI SQLModel example, Flaskr tutorial and Django exercise database
  operations. Flaskr runs its own tests during the build.
- Hugo generates a site, ripgrep searches its own sources and fzf filters
  input. Marked runs unit tests and converts Markdown to HTML.
- Redis starts over a Unix socket and increments a stored value. Zstandard
  round-trips its README. Lua executes a sorting program.

The [local recipes](projects/) define the build and verification commands
for the twelve projects without an upstream recipe in this suite. Some final
images intentionally start a functional test. They are test artifacts only.

To add a project, register the reviewed archive and test contract in the manifest.
Set `original` for a repository with a usable root Dockerfile. Otherwise add
`projects/NAME.Dockerfile`. CI distributes entries in manifest order across
eight jobs per platform, or four for the quick profile. Keep the heavy builds
in separate jobs. The report detects missing and duplicate results.

## Runtime profiles

The [unified report](https://atombarel.github.io/flashbake/) shows Docker
BuildKit, Flashbake crun and Flashbake pod side by side for each architecture.
Both verdicts use the same Docker result, context and reference probe. Scores
count strict matches per architecture for each mode. A project passes when both
modes match Docker on every architecture. The combined results.json identifies
each mode with `builder`.

Use `--runtime crun` (default), `--runtime pod` or `--runtime both` for builds.
With both, raw logs are split into crun/ and pod/. Combine them using
`python3 compat/report.py target/compat --runtime both --platform linux/arm64`
with one `--platform` per tested architecture.

The compatibility pod uses the same hostname as BuildKit and crun
(`buildkitsandbox`). PetClinic embeds this value in its JAR. Production pods
inherit their own hostname and may produce different bytes.

Pod mode runs the static CLI from ci/Dockerfile.pod inside a fresh Docker
container per case, without privileged mode or a Docker socket. This tests the
in-place pod executor under Docker defaults. It does not test Kubernetes
scheduling or admission policies. The workspace is read-only and the only
writable bind mount is a dedicated export directory. The host loads the image
archive. Only run trusted builds. Never run the pod executor on the host.

To prepare a local pod image on Linux with musl-tools and cmake installed, run

```sh
target="$(uname -m)-unknown-linux-musl"
rustup target add "$target"
env "CC_${target//-/_}=musl-gcc" cargo build --locked --release --target "$target"
mkdir -p target/pod-image
cp "target/$target/release/flashbake" target/pod-image/
docker buildx build --load -t fb-pod:test -f ci/Dockerfile.pod target/pod-image
python3 compat/run.py --runtime pod --case official-grafana
```

## What is compared

Both engines use the same local build context, native platform, no step cache,
and no provenance. Projects use the default build network for dependencies.
Local fixtures disable the build network except public-nginx. Its nginx -t opens an IP socket, which pod network isolation forbids. All engines use the default network and a temporary copy configured for unprivileged port 18080 for this case. Pulls can still use the network. The runner
forces FLASHBAKE_ENGINE=native. Docker loads both images under unique temporary
tags. The runner compares selected image configuration, then exports each
stopped container and reads its tar stream without extracting it. It compares
paths, entry types, numeric ownership, modes, link targets and SHA-256 contents.
Timestamp-based Python caches under `__pycache__` have their four-byte
source mtime zeroed for comparison. Source sizes, bytecode and hash-based
cache headers remain part of the digest.
An empty entrypoint list and a missing entrypoint both mean no executable is set.
The standard arm64 variant v8 is equivalent to an omitted variant. Timestamps,
layer boundaries, history, extended attributes and volume contents are outside
the comparison. Docker export reflects Docker's merged view. Some examples
scope file checks to application directories to exclude unrelated mutable
system files. The report records the selected paths. The runtime probe checks each image independently.
Only cases with a port perform live HTTP probes.

For scoped checks we also skip the shared prefix of uncompressed layer digests
and collect paths from both remaining layer lists. Whiteouts include the
removed subtree and opaque markers include all descendants. The comparison
reads final exported entries on both sides, so intermediate files removed
during a build do not count. The archives still require disk space and a
sequential scan. Only selected file contents are hashed. If no base layer is
shared, the selection can cover the entire image.

The report groups extra differences by addition, removal, type, owner/mode,
link and content. Outside the declared scope, missing or added entries and
metadata changes directly under standard bin and sbin directories block CI.
Other extra differences are diagnostic and retained in the logs. Rust toolchain
component lists are compared in sorted order, including duplicates.

When only regular file contents differ in an official image, a second uncached
BuildKit build tests reproducibility. A `variable` result means the same paths
also changed between reference builds. It remains outside the passing score.
Only the explicitly listed Redis and Apache HTTP Server binaries can give a
nonblocking warning, and only after both runtime probes passed and BuildKit
independently varied on every differing path. This does not prove equivalence. A missing path, metadata change or configuration
difference always counts as a difference.

Base tags can move. Check the build logs and resolved bases before attributing
a difference to the builder. Times include image loading, inspection, export
and cleanup. Use the separate benchmarks for performance measurements.

## GitHub Actions

The workflow uses standard Ubuntu x64 and ARM64 runners. It pins the
multi-platform BuildKit 0.33.1 image by digest. Older frontends such as 0.20.2
handle modes on newly created COPY parents differently. To reproduce the CI
reference locally, use a dedicated builder for the duration of a run.

```sh
docker buildx create --name fb-reference --driver docker-container \
  --driver-opt image=moby/buildkit:v0.33.1@sha256:cec9f139f45e93c5c69c60f8b07cfad9f43f4ef6b6a6cd917527fea5ff2e3dea
BUILDX_BUILDER=fb-reference python3 compat/run.py --quick
docker buildx rm fb-reference
```

The workflow builds Flashbake once per architecture. Both profiles are manual. The quick profile runs Prometheus,
Traefik, four projects and 29 fixtures per architecture. The full profile runs all
50 official recipes, 15 projects and 29 fixtures per architecture. Each
official recipe runs in a separate job. Start a full run with
`gh workflow run compatibility.yml --ref main` or append `-f quick=true` for smoke coverage.

To recheck selected fixes on both architectures and runtimes without replacing Pages, run
`gh workflow run compatibility.yml --ref main -f cases=official-jetty,petclinic,public-nginx`.
Use names from `python3 compat/run.py --list`. Leave quick disabled for named cases.

Open the workflow summary or download **compatibility-report** for index.html
and results.json. Failed jobs retain logs for five days. A missing shard is a
failure even if every available case passed. The report still runs after a
comparison failure.

GitHub Pages publishes the latest main report, including failed comparisons.
Set the repository variable COMPAT_PAGES to false to suspend publishing.
Only full dispatches on main publish. Pushes and pull requests do not start this workflow. Logs stay in Actions.
