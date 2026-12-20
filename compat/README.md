# Dockerfile compatibility

This suite compares Docker Buildx (BuildKit) and the native Flashbake engine directly.
It needs Python 3.11+, Docker with Buildx, and a release build of Flashbake. Use a
disposable Linux worker with crun, uidmap and working user namespaces for RUN.
On macOS, the COPY matrix and scratch cases run locally with Docker. RUN needs
a Linux worker. Only run trusted fixtures. A test builds images and runs code.

```sh
cargo build --locked --release
python3 -m unittest discover -s compat
python3 compat/run.py --list
python3 compat/run.py --quick
python3 compat/run.py --suite compiled
python3 compat/run.py --case copy-link-4-0444-1000 --case stages
python3 compat/run.py --suite copy --quick --out target/check-copy
python3 compat/report.py target/check-copy --suite copy --quick --platform linux/arm64
```

Set the report platform to match the worker. Use a separate output directory per
shard and run the report once on their common parent. Each run replaces its
results.jsonl. Failed cases keep a log with the recipe, commands and diff in
BuildKit / Flashbake order. A nonzero status means a build, runtime probe or
comparison failed. A BuildKit failure leaves the native result unknown.

## Coverage

| Group | Cases | Focus |
| --- | ---: | --- |
| core | 12 | scratch, stages, .dockerignore, archive extraction, heredoc, symlinks, image configuration, mounts |
| web | 5 | Go to scratch, npm offline, Node and Python |
| services | 3 | PostgreSQL, Redis and nginx |
| scripts | 4 | Bun TypeScript, Ruby, PHP and Python bytecode |
| compiled | 2 | Rust Cargo cache mount and static C++ |
| managed | 2 | Java JAR and .NET publish |
| copy | 500 | 5 source forms × 5 destinations × 5 modes × 4 ownership options |

These are 20 small application and feature fixtures, 8 focused scratch cases
and 500 generated COPY combinations. They do not measure market-wide
compatibility. Add a directory under cases and register a Case in catalog.py.
Include an expected runtime output for executable images. Prefer lockfiles,
offline builds and deterministic artifacts. New suite names must also be added
to the workflow matrix. The report detects missing and duplicate results.

## What is compared

Both engines use the same local build context, native platform, no step cache,
no build network and no provenance. Pulls can still use the network. The runner
forces FLASHBAKE_ENGINE=native. Docker loads both images under unique temporary
tags. The runner compares selected image configuration, then exports each
stopped container and reads its tar stream without extracting it. It compares
paths, entry types, numeric ownership, modes, link targets and SHA-256 contents.
The standard arm64 variant v8 is equivalent to an omitted variant. Timestamps,
layer boundaries, history, extended attributes and volume contents are outside
the comparison. Docker export reflects Docker's merged view. Some examples
scope file checks to application directories to exclude unrelated mutable
system files. The report records the selected paths. Smoke probes check a
known output or version on each engine. They do not test service availability.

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

The workflow builds Flashbake
once per architecture. Pull requests run 53 cases per architecture including
a deterministic 25-case COPY sample. Pushes to main run all 528 per architecture,
splitting COPY into five jobs per architecture. Manual runs offer both profiles.
There is no schedule, external service or persistent reference store.

Open the workflow summary or download **compatibility-report** for index.html
and results.json. Failed jobs retain logs for five days. A missing shard is a
failure even if every available case passed. The report still runs after a
comparison failure.

Optional publishing uses GitHub Pages from GitHub Actions. If this repository
has no other site, select GitHub Actions as the Pages source and set the
repository variable COMPAT_PAGES=true. Only pushes to main can publish.
Publishing replaces the site with the latest report. Logs stay in Actions.
