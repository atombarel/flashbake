# Kubernetes benchmark reference

[Results](../README.md) · [Français](../README.fr.md) · [Machine-readable summary](results.json) · [Raw JSON Lines](raw/)

The fixed reference contains 444 single-pod build-and-push measurements. Run `python3 summarize.py` and `python3 chart.py` here to regenerate the summary and both charts with Python 3.10+ and no dependencies. The recorded toolchain and hardware are in [environment.json](environment.json).

## Compare a new build with the reference

Use a disposable single-node Linux amd64 RKE2 cluster with systemd cgroup v2, metrics-server, Longhorn, a single-replica **Delete** storage class, and a network policy provider. Check node pressure and free space first. Allow 32 GiB on Longhorn plus local container image space. Use only a cluster where you may create privileged Docker and BuildKit pods, list pod health and Longhorn status, read kubelet statistics, and delete the test namespace. The guard stops the run and requests deletion if a monitored health check fails. It records local logs that can contain cluster identifiers. Never publish those logs.

1. Copy the harness to a **new empty working directory** for each experiment. Use kubectl, Python 3, Go and an executable static Linux amd64 Flashbake. The reference used Rust 1.100.1, musl, `cargo build --locked --release --target x86_64-unknown-linux-musl --config profile.release.lto=false`. Record the new commit and SHA-256.
2. Set the three environment variables below to explicit values. Use a new namespace. The scripts use the selected context on every invocation and never change the current context. Start the guard first and check its baseline. Setup creates the registry, mirrors the bases, restores the fixture and builds the Go helpers. It uses a privileged Docker pod even for a Flashbake-only comparison.
3. Run only the desired rows. Always run cleanup, including after failure. The cleanup script checks namespace ownership, waits for both PV and Longhorn removal and signals the guard to finish.

```sh
# Start in benchmarks/kubernetes
here=$PWD
run=$(mktemp -d)
cp -R harness/. "$run/"
cd "$run"
cp "$NEW_FLASHBAKE_BINARY" flashbake
chmod +x flashbake
export BENCH_CONTEXT="your-test-context"
export BENCH_NAMESPACE="builder-test-$(date +%s)"
export BENCH_STORAGE_CLASS="your-delete-class"
python3 guard.py >guard.log 2>&1 &
guard=$!
# Wait for the baseline before starting. Check guard.log for any failure.
until grep -q '^baseline' guard.log; do kill -0 "$guard" || exit 1; sleep 1; done
sh start.sh && python3 suite.py ABCDEF fb,fbc
python3 "$here/summarize.py" jobs.jsonl verified.jsonl >candidate.json
sh cleanup.sh
wait "$guard"
```

Compare `candidate.json` with `results.json.reference` using the same workload, engine and phase. **Only compare absolute times on the same hardware and storage.** On another cluster also rerun at least one control engine, for example `python3 suite.py ABCDEF fb,fbc,bk`. Ideally rerun the original binary there too. Keep placement, cache flags and registry location identical. Do not mix series or reuse repositories between experiments.

## Full experiment

Before setup, place the stock Chainguard Kaniko executable in the run directory as `executor`. From the Chainguard fork at revision `3673df7a4880953bf5274f588b7f09da3f2f00af` use `CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -o "$run/executor" ./cmd/executor`. The reference used Go 1.26.8 because anonymous access to the prebuilt image returned HTTP 403. With setup complete, replace the Flashbake-only command by these sequential commands.

```sh
python3 suite.py A fb,fbc,link,bk,dind
python3 suite.py F fb,fbc,dind,bk
python3 suite.py BCDE dind,bk
python3 suite.py AF k,kc
python3 suite.py BCDE fb,fbc,k,kc
```

For the secondary series start fresh with `BENCH_CPU_LIMIT=4` exported before setup and run `python3 suite.py A dind,bk,fb,fbc`. The suite takes five samples with that option and three otherwise. For optional calibration only, export `BENCH_SECOND=1` before an uncapped setup, allow another 16 GiB on Longhorn, and run `python3 prepare-lane.py` then `python3 calibrate.py` after the solo packaging series. Never run the suite concurrently with calibration. A slowdown above 5% in any calibration cell rules out parallel measurements.

The portable harness pins the daemon images by the digests observed in the version checks. It discovers the PVC device and reads context and namespace from the environment. The original run generated npm lockfiles with npm install. The replay uses the saved package versions and integrity hashes with npm ci, omitting registry URLs and funding metadata. Public base tags and package mirrors can change. Debian requires the mounted temporary directory to have mode 1777. Its initial failed setup attempt is excluded. No signature checks were disabled.

## Data layout and checks

- `reference` and `cpu4` are keyed by workload, engine and phase. The top-level dictionaries map keys to labels. Each cell has `n` and median/min/max by metric. Missing values are null. The four isolated static-site trials in the earlier CPU-limited raw file were never verified and do not enter the summary.
- In the raw files join on `image` within each series. Registry addresses have been stripped. `rx` and `tx` are eth0 bytes. `writes` is the Longhorn device’s cgroup write delta at exit, which can miss delayed writes. `peak` is cgroup memory.peak in bytes including cache. `usage_usec` is CPU time. `startup` is pod creation to Ready, `daemon` is daemon startup, and `setup_rpc` includes daemon startup and client overhead. Do not add these overlapping timers together.
- The verifier fetches the image config and each layer, validates descriptors and diff IDs, and hashes selected paths, contents and metadata. Image size is the sum of compressed layer bytes. The additional `compare` mode ignores the copied Dockerfile contents only. The `packages` mode checks Python and Debian package files. Use `/data/tools/verify REGISTRY REPOSITORY:PHASE [compare|packages]` in the seed pod. [Comparison records](raw/comparison.jsonl) cover each distinct packaging hash. [Package records](raw/packages.jsonl) cover every Python and Debian build.
- The calibration file retains each concurrent pair including its neighbour, elapsed interval, command time and solo median. The four pairs and the three [cache-priming jobs](raw/calibration-primes.jsonl) are separate from all solo results.
