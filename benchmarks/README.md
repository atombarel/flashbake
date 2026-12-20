# Building and pushing images on Kubernetes

[Français](README.fr.md) · [Reproduce](kubernetes/README.md) · [Results and ranges](kubernetes/results.json)

Flashbake had the lowest median for all six source changes. With no changes, BuildKit with a registry cache was fastest for npm, Go, Python and Debian. Flashbake with a registry cache was fastest for prebuilt Node.js and the static site.

Each build ran alone in a fresh pod with no CPU quota. **Bold** marks the lowest median in each column. The first three rows use default cache settings. The remaining rows use a registry cache.

## Packaging a prebuilt Node.js app (COPY only)

Median seconds per build and push · 3 samples per cell.

| Engine | Cold | Source changed | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 62.30 | 60.76 | 61.24 | 60.74 |
| Kaniko | 56.06 | 55.94 | 55.55 | 56.36 |
| Flashbake | **9.78** | 9.35 | 7.46 | 9.82 |
| BuildKit + registry cache | 49.85 | 53.67 | 7.21 | 52.75 |
| BuildKit + registry cache + `COPY --link` | 28.58 | 24.96 | 7.27 | 28.99 |
| Kaniko + registry cache | 63.69 | 63.56 | 63.64 | 63.61 |
| Flashbake + registry cache | 9.96 | **7.00** | **3.94** | **8.28** |

Ubuntu 24.04 with Node.js 22 and build tools, about 597 MB unpacked. The context included 425 MB of restored dependencies in 32,186 files. The Dockerfile copies `node_modules`, then the whole context. The dependency edit changes a marker in that tree. BuildKit’s best source-change result used `COPY --link` on both instructions.

## Node.js with npm ci

Median seconds per build and push · 3 samples per cell.

| Engine | Cold | Source changed | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 7.44 | 7.18 | 7.06 | 6.93 |
| Kaniko | 6.96 | 7.16 | 6.98 | 7.05 |
| Flashbake | **2.29** | 2.30 | 2.26 | **2.29** |
| BuildKit + registry cache | 7.02 | 4.93 | **0.33** | 5.93 |
| Kaniko + registry cache | 7.11 | 4.14 | 4.03 | 7.01 |
| Flashbake + registry cache | 2.32 | **0.75** | 0.72 | 2.39 |

Node.js 22 slim installs the locked Express, Axios and Lodash tree before copying the server. The dependency change adds Chalk.

## Go multi-stage to distroless

Median seconds per build and push · 3 samples per cell.

| Engine | Cold | Source changed | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 19.54 | 19.83 | 19.47 | 19.76 |
| Kaniko | 25.67 | 25.96 | 25.50 | 25.66 |
| Flashbake | **7.36** | **7.17** | 7.15 | **7.48** |
| BuildKit + registry cache | 22.40 | 21.18 | **0.45** | 21.29 |
| Kaniko + registry cache | 25.70 | 25.66 | 14.90 | 25.63 |
| Flashbake + registry cache | 8.16 | 8.07 | 1.55 | 8.00 |

Go 1.24 compiles two small files with CGO disabled. Only the executable enters the distroless image. Either edit invalidates compilation.

## Python with pip

Median seconds per build and push · 3 samples per cell.

| Engine | Cold | Source changed | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 6.30 | 6.34 | 5.88 | 6.23 |
| Kaniko | 5.66 | 5.67 | 5.66 | 5.86 |
| Flashbake | 2.67 | 2.65 | 2.62 | **2.69** |
| BuildKit + registry cache | 5.70 | 3.16 | **0.29** | 5.41 |
| Kaniko + registry cache | 5.67 | 2.75 | 2.87 | 5.89 |
| Flashbake + registry cache | **2.65** | **0.55** | 0.52 | 2.79 |

Python 3.12 slim installs Requests and then copies the script. The dependency change adds Click.

## Debian with apt-get

Median seconds per build and push · 3 samples per cell.

| Engine | Cold | Source changed | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 19.93 | 20.11 | 20.19 | 19.96 |
| Kaniko | 18.96 | 18.73 | 18.65 | 19.19 |
| Flashbake | **14.77** | 14.79 | 14.88 | **15.21** |
| BuildKit + registry cache | 16.80 | 4.08 | **0.21** | 16.72 |
| Kaniko + registry cache | 19.26 | 6.76 | 6.82 | 19.82 |
| Flashbake + registry cache | 14.93 | **1.30** | 1.27 | 15.73 |

Debian bookworm-slim installs Git, curl, certificates and Python, then copies a revision file. The dependency change adds jq.

## Static site

Median seconds per build and push · 3 samples per cell.

| Engine | Cold | Source changed | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 0.91 | 0.91 | 0.89 | 0.87 |
| Kaniko | 0.70 | 0.70 | 0.70 | 0.71 |
| Flashbake | **0.21** | **0.20** | 0.18 | **0.20** |
| BuildKit + registry cache | 0.70 | 0.68 | 0.20 | 0.66 |
| Kaniko + registry cache | 0.73 | 0.69 | 0.36 | 0.76 |
| Flashbake + registry cache | 0.23 | 0.24 | **0.11** | 0.24 |

Alpine concatenates CSS and HTML in a real RUN. The final image starts from scratch. The two edits change HTML and CSS respectively.

![Source change by engine](kubernetes/source.svg)

## Method

On 20 December 2026 we ran 444 builds on one Linux amd64 RKE2 node with 12 CPUs, 32 GB RAM, containerd and a single-replica Longhorn SSD volume. Each pod requested 500 millicores and had an 8 GiB memory ceiling. No artificial I/O limit was applied. The largest observed memory peak was about 4 GB.

The clock starts inside the pod immediately before the build command and stops after push and cache export. Pod readiness and daemon startup are separate metrics. Each repetition uses its own repository and runs cold, source edit, identical rebuild, then dependency edit. Context files receive a best-effort page-cache eviction request before each build. Bases were mirrored once to an in-namespace registry. Package installs still used the network.

| Configuration | Execution and storage across all workloads |
|---|---|
| Docker-in-Docker | Privileged fresh daemon, Docker build then push, no cache import. Docker and containerd state on Longhorn. |
| BuildKit | Privileged fresh standalone daemon, buildctl with push and registry cache in max mode. State on Longhorn. User namespace creation was denied in an ordinary pod. |
| Flashbake | Default capabilities and RuntimeDefault seccomp. Store on Longhorn. COPY-only needs no root extraction. RUN executes in place on the local container layer. Registry cache in max mode for the cached rows. |
| Kaniko | Same unprivileged pod settings. Unpacks locally even for COPY-only. Temporary files and /kaniko on Longhorn. Cached rows use a separate cache repository and full snapshots. COPY caching was left at its default. |

All contexts, registry data and mounted temporary directories used Longhorn. On the first large Kaniko build the writable layer grew by 1.107 GB while node filesystem free space changed by less than 0.3 MB. This storage difference matters when comparing engines.

### Versions and verification

- Flashbake 0.1.0 at `d73cc734124f04fb77e87e7fa69c813018e73760`. A post-run rebuild from the commit matched the measured binary’s SHA-256 `f85c9cc87774d01e890fa85f907bdb9eb6dde8c39eddd19f3ec74ed529a911cf`.
- Docker Engine and CLI 29.10.2, buildx 0.39.1. Standalone buildkitd and buildctl 0.35.2.
- Chainguard Kaniko `3673df7a4880953bf5274f588b7f09da3f2f00af`. Anonymous image access returned HTTP 403, so we built the unmodified executor from source with Go 1.26.8. The daemon image tags were checked separately after the series.

We fetched every output’s config and layers and checked their sizes, digests and uncompressed layer IDs. We compared selected application paths by content, type, link target, mode and numeric ownership. The link variant changes the copied Dockerfile. Ignoring just its contents produced matching application hashes. Debian had empty versus absent entrypoints, and the static site had root versus unset working directories. This checks selected paths and config fields, not complete filesystem or runtime equivalence.

### Why builds ran one at a time

One calibration per row paired a separate cold Docker build on a second PVC with a measured build. Every slowdown exceeded the 5% threshold. These runs are excluded from the reference.

| Prebuilt Node.js | Solo median (s) | Paired (s) | Change |
|---|---:|---:|---:|
| Docker cold | 62.30 | 69.49 | +11.5% |
| BuildKit source edit | 53.67 | 70.60 | +31.5% |
| Flashbake source edit | 9.35 | 13.24 | +41.6% |
| Flashbake cached repeat | 3.94 | 5.72 | +45.2% |

## Secondary comparison · 4-CPU job limit

Packaging a prebuilt Node.js app (COPY only). Separate earlier series, without Kaniko or the link variant.

Median seconds per build and push · 5 samples per cell.

| Engine | Cold | Source changed | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| Docker-in-Docker | 62.62 | 60.72 | 61.28 | 61.56 |
| Flashbake | 12.32 | 11.70 | 9.21 | 12.17 |
| BuildKit + registry cache | 50.42 | 54.49 | 7.39 | 53.28 |
| Flashbake + registry cache | **12.23** | **8.38** | **5.29** | **9.79** |

## What the numbers miss

- Faster packaging cost space. On the prebuilt Node.js source edit Flashbake produced 445 MB of compressed layers versus Docker’s 310 MB. Both COPY steps included dependencies. Flashbake sent 121 MB versus Docker’s 106 MB and received 204 MB without cache versus 1 MB with cache.
- A registry cache can cost more than it saves. For a Go source edit, Flashbake took 8.07 s with cache and 7.17 s without. BuildKit’s unchanged Go build took 0.45 s versus 1.55 s for cached Flashbake.
- Three samples on one shared node cannot predict another cluster. Page-cache eviction was advisory. Disk counters cover writes charged to the job’s Longhorn device at command exit. They omit local root writes, registry writes and delayed writeback. Network counters include all pod traffic.
- [Raw records](kubernetes/raw/) and [summary statistics](kubernetes/results.json) include min/max, startup, CPU time, memory, traffic and image size where recorded. The earlier 4-CPU series lacks separate CPU and daemon timings. [Reproduction and comparison guide](kubernetes/README.md).
