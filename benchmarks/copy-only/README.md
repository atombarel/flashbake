# Fresh-job Node image pushes without RUN

> Historical results. The current default verifies COPY destinations with a catalog and preserves both COPY layers. These timings describe the previous shortcut.

The job already has its dependencies. The timed command starts after cache restoration, with a preloaded engine image and a local registry containing the base. Every measurement starts a fresh container and, for the Docker variants, a fresh daemon. Docker provides the test harness and runs the competitors. Flashbake uses no Docker socket or daemon.

```dockerfile
FROM <registry>/base/ubuntu-node:v1
COPY node_modules ./node_modules
COPY . .
ENV NODE_ENV=production
LABEL job=copy-only
USER 10001:10001
```

The [base recipe](Dockerfile.base) combines Ubuntu 24.04, the Linux arm64 Node 22 binary, and a 440 MiB random file to model a large private runtime. Its four layers total 686,871,040 bytes uncompressed and 539,130,275 bytes compressed. Random padding models transfer volume but has fewer inodes and costs more to compress than typical Ubuntu files. The [npm fixture](package.json) includes Next, React, Jest, Nest, webpack, AWS SDK and Material UI. The restored tree occupied 400,388,751 bytes with 32,186 regular files before adding the small dependency version marker. No npm install runs in a timed job.

## Measurements

On the limited disk, **an app-only edit took 4.60 s with cold source files**, versus 46.69 s with DinD and 49.62 s with registry-cached BuildKit. Flashbake read 404 MB from the device and sent 112 KB. The unchanged image required only 25.6 KB of total network traffic. A dependency edit still required a full 116.6 MB upload. In that case DinD sent less data (103.2 MB). Flashbake traded compression ratio for elapsed time.

The first limited Flashbake pass hit the page cache for every file. To measure block I/O too, a second series explicitly evicted regular file pages in the fixture volume before each job with POSIX_FADV_DONTNEED. Use **cold files** for a conservative comparison. The competitors ran with normal kernel caching and their job clients read 404–558 MB from disk on seven of eight limited builds. The BuildKit dependency edit read only 2 MB on the client. No global cache flush was performed.

### Unthrottled

| Engine | Cold | App change | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| DinD | 29.83 s | 28.85 s | 28.82 s | 30.36 s |
| BuildKit | 32.13 s | 25.33 s | 6.17 s | 21.99 s |
| Flashbake | 1.60 s | 0.49 s | 0.43 s | 1.53 s |

All byte columns in decimal MB. Writes show block writes sampled at exit and process dirty bytes separately.

| Engine | Change | RX | TX | Block writes | Dirty | Attached s | Removal s |
|---|---|---:|---:|---:|---:|---:|---:|
| DinD | cold | 540.218 | 643.412 | 2965.230 | 3458.744 | 30.04 | 2.35 |
| DinD | app | 540.690 | 103.257 | 2970.411 | 3463.893 | 29.03 | 2.63 |
| DinD | repeat | 540.486 | 103.264 | 2970.436 | 3463.361 | 28.99 | 3.10 |
| DinD | dependencies | 539.833 | 103.219 | 2964.722 | 3458.159 | 30.53 | 2.63 |
| BuildKit | cold | 540.772 | 1105.845 | 2565.226 | 2949.280 | 32.29 | 2.35 |
| BuildKit | app | 643.305 | 206.434 | 2661.675 | 3040.797 | 25.48 | 1.99 |
| BuildKit | repeat | 746.317 | 0.242 | 1132.630 | 1303.220 | 6.40 | 0.77 |
| BuildKit | dependencies | 539.896 | 206.336 | 2559.590 | 2954.371 | 22.17 | 2.06 |
| Flashbake | cold | 0.053 | 116.651 | 0.000 | 116.613 | 1.74 | 0.16 |
| Flashbake | app | 0.020 | 0.112 | 0.000 | 0.238 | 0.62 | 0.06 |
| Flashbake | repeat | 0.015 | 0.010 | 0.000 | 0.119 | 0.55 | 0.06 |
| Flashbake | dependencies | 0.145 | 116.587 | 0.000 | 116.527 | 1.66 | 0.22 |

### Limited block I/O

| Engine | Cold | App change | Unchanged | Dependencies changed |
|---|---:|---:|---:|---:|
| DinD | 51.94 s | 46.69 s | 52.31 s | 47.75 s |
| BuildKit | 50.99 s | 49.62 s | 15.96 s | 43.80 s |
| Flashbake, warm files | 1.47 s | 0.49 s | 0.45 s | 1.44 s |
| Flashbake, cold files | 5.59 s | 4.60 s | 4.55 s | 5.73 s |

All byte columns in decimal MB. Writes show block writes sampled at exit and process dirty bytes separately.

| Engine | Change | RX | TX | Block writes | Dirty | Attached s | Removal s |
|---|---|---:|---:|---:|---:|---:|---:|
| DinD | cold | 540.652 | 643.386 | 2933.047 | 3460.329 | 52.10 | 3.01 |
| DinD | app | 540.268 | 103.262 | 2964.611 | 3463.021 | 46.85 | 3.77 |
| DinD | repeat | 540.963 | 103.268 | 2929.865 | 3458.740 | 52.46 | 2.90 |
| DinD | dependencies | 539.823 | 103.181 | 2964.349 | 3454.444 | 47.91 | 1.59 |
| BuildKit | cold | 540.322 | 1154.615 | 2559.607 | 2940.133 | 51.24 | 1.65 |
| BuildKit | app | 643.351 | 206.533 | 2661.736 | 3037.528 | 49.86 | 2.39 |
| BuildKit | repeat | 746.354 | 0.291 | 1166.561 | 1306.513 | 16.10 | 0.61 |
| BuildKit | dependencies | 539.871 | 206.367 | 2559.357 | 2942.849 | 43.95 | 2.05 |
| Flashbake, warm files | cold | 0.141 | 116.676 | 0.000 | 116.646 | 1.58 | 0.06 |
| Flashbake, warm files | app | 0.020 | 0.112 | 0.000 | 0.221 | 0.62 | 0.06 |
| Flashbake, warm files | repeat | 0.015 | 0.010 | 0.000 | 0.135 | 0.58 | 0.06 |
| Flashbake, warm files | dependencies | 0.129 | 116.576 | 0.000 | 116.527 | 1.57 | 0.07 |
| Flashbake, cold files | cold | 0.142 | 116.680 | 0.000 | 116.630 | 5.77 | 0.09 |
| Flashbake, cold files | app | 0.020 | 0.112 | 0.000 | 0.221 | 4.74 | 0.06 |
| Flashbake, cold files | repeat | 0.015 | 0.010 | 0.000 | 0.135 | 4.69 | 0.06 |
| Flashbake, cold files | dependencies | 0.141 | 116.578 | 0.000 | 116.527 | 5.88 | 0.07 |


**Process seconds** are Docker State.FinishedAt minus State.StartedAt on the job container for all engines. The job shell runs the build and push, then reads counters. Setup includes daemon startup and container creation. Attached time includes process time and Docker client overhead. Removal is separate and occurs after the job. The harness costs are secondary and should never be added to attached time to estimate engine performance. [Raw rows](results.jsonl) include setup, attached and teardown seconds.

* **DinD** runs `docker build` with the default BuildKit backend, then `docker push`. There is no imported cache.
* **BuildKit** runs `docker buildx build --push --provenance=false` with the integrated Docker driver, containerd snapshotter, and registry cache in max mode. It is a fresh DinD service with registry caching, not a standalone buildkitd benchmark.
* **Flashbake** runs `flashbake build --push` with the same cache policy. The job is unprivileged with default Docker capabilities and no linked service. The CI image requires `FLASHBAKE_POD_CACHE_WRITE=1` for trusted cache writers.
* Each series writes a unique destination repository and a separate cache tag there. Cold exports without importing, app changes only server.js, repeat keeps the same contents, and dependencies changes one marker in node_modules. The registry persists and can deduplicate content across repositories. The context is a shared Linux volume. File contents can be page-cached between jobs.
* Traffic is received and transmitted bytes on eth0 summed over client and service. This includes protocol overhead and excludes the local Unix socket between Docker client and daemon. Disk figures use cgroup v2 io.stat wbytes at job completion, summed over those containers. They exclude the registry, delayed writeback and teardown. A zero can mean no writeback yet. Raw write_bytes is an additional /proc/1/io dirty-byte counter, including reaped children. Neither counter measures physical storage consumed.
* The Linux arm64 machine was OrbStack with 10 logical CPUs and about 8 GB RAM. Docker host 29.8.2, DinD 29.10.2, Buildx 0.39.1, registry:2. In the limited run cgroup io.max on /dev/vdb was set to 3,000 IOPS and 125,000,000 bytes/s **per direction per container**. The kernel applies these limits to actual block I/O. Cached reads, directory lookups and registry access have no simulated network latency. This is a bandwidth and IOPS experiment, not an emulation of a particular Kubernetes storage class. One sample per cell, shared development machine with other activity including compilation. Do not extrapolate to a 5–10 minute GitLab job.

## Verification

A separate daemon pulled and ran the final images. Node printed `5.3.0 10001 v2` (Express version, UID and source revision). The dependency tar contained 32,187 regular files, the application tar only four. The verifier checked the manifest digest, config and every compressed layer size and digest, every uncompressed diff ID, the four unchanged base descriptors, COPY owners, timestamps and selected modes. The separate numeric chown case ran as UID 10001 with server.js owned by 10001:10001, mode 0644 and node_modules mode 0755.

All three Flashbake series yielded identical manifests for corresponding phases. The app edit and repeat shared a manifest. Four additional independent builds of the dependency edit without cache imports produced `sha256:389d4e64237e898dae747ea55f70e45bd022f5f0d6f35730d0f0a535302a6868`. Only the first uploaded the config and two COPY blobs. The registry returned 201 for all four base mounts. A subsequent standalone save in a small test grew the store from 88 KiB to 514.3 MiB and included every layer in the archive. A mixed push and OCI export produced a 514.2 MiB tar. A separate mixed push and Docker load used an isolated daemon and ran successfully with `docker run --pull=never`.

## Using the fast path

```sh
export FLASHBAKE_POD_CACHE_WRITE=1  # only on a trusted cache-writing branch
flashbake build --push -t "$CI_REGISTRY_IMAGE:$CI_COMMIT_SHA" \
  --cache-from "type=registry,ref=$CI_REGISTRY_IMAGE:copy-cache" \
  --cache-to "type=registry,ref=$CI_REGISTRY_IMAGE:copy-cache,mode=max" .
```

Keep a registry cache separate from the result tag. Cache writers must be trusted. The record checksum binds a step to its descriptor and diff ID, but provides no authentication. Old cache records still download and validate the tar. A newly pushed local tag can reference remote layers. Saving it later needs registry access until all those layers are local. Use an OCI or Docker output in the original job for a self-contained offline archive.

For a registry push, Linux bases without execution or ONBUILD can start from the manifest and config. Same-registry pushes check for existing blobs and attempt cross-repository mounts. Missing permissions, different registries, local archive output, and operations requiring a filesystem view can demand the actual bytes. Mount permission requires read access on the source as well as push access on the destination.

Current versions resolve destinations and ownership through the normal filesystem catalog. On a cold build this can require downloading the base layers. Registry cache export includes a compressed set of per-layer indexes for subsequent fresh jobs. Missing or unreadable indexes fall back to normal inspection. Use only a trusted cache. Set `FLASHBAKE_COPY_STRICT=1` to ignore remote indexes for debugging. Both COPY instructions retain their full contents.

COPY paths are sorted and normal context mtimes are zero. Existing timestamp rewrite and SOURCE_DATE_EPOCH settings still apply. Parallel readers hash contents and buffer up to 128 MiB of small files for large no-RUN pushes. Larger files can be read twice on a miss. The tar streams into the parallel gzip encoder and digest writer. The compressed blob is spooled once in the store for deduplication, retry and subsequent export. There is no expanded root filesystem or uncompressed staging tar on this path.

## Reproduction

Use an isolated Linux Docker host with a reachable disposable HTTP registry, the Flashbake CI image built as fb-copy:test, and dedicated volumes. The harness overwrites Dockerfile, server.js and node_modules/bench-version in the context. The fixture package list targets arm64. npm resolution and random base data can vary between runs.

```sh
docker run -d --name fb-copy-reg registry:2
host=$(docker inspect -f '{{.NetworkSettings.Networks.bridge.IPAddress}}' fb-copy-reg):5000
docker volume create fb-copy-base
docker volume create fb-copy-context
docker run --rm -v fb-copy-base:/work -w /work node:22-bookworm-slim \
  sh -ec 'cp /usr/local/bin/node . && dd if=/dev/urandom of=runtime.dat bs=1M count=440'
docker run --rm -i -v fb-copy-base:/work alpine sh -c 'cat >/work/Dockerfile' <benchmarks/copy-only/Dockerfile.base
docker run --rm -v fb-copy-base:/work -e FLASHBAKE_INSECURE_REGISTRIES="$host" \
  fb-copy:test flashbake build --push -t "$host/base/ubuntu-node:v1" /work
docker run --rm -i -v fb-copy-context:/work -w /work node:22-bookworm-slim sh -ec \
  'cat >package.json && npm install --omit=optional --ignore-scripts --no-audit --no-fund' <benchmarks/copy-only/package.json
python3 scripts/bench-copy.py "$host" fb-copy-context target/free dind buildkit flashbake >free.jsonl
# Substitute the actual device backing Docker storage as seen in io.stat.
python3 scripts/bench-copy.py "$host" fb-copy-context target/limited dind buildkit flashbake --device /dev/vdb >limited.jsonl
python3 scripts/bench-copy.py "$host" fb-copy-context target/evicted flashbake --device /dev/vdb --cold-files >evicted.jsonl
python3 scripts/test-copy-registry.py fb-copy:test
# Run where the registry address is reachable. Use the image field from a Flashbake result.
python3 scripts/verify-copy.py "$host/base/ubuntu-node:v1" "$image"
docker rm -fv fb-copy-reg
docker volume rm fb-copy-base fb-copy-context
```
