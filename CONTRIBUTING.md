# Contributing to Flashbake

Thank you for your help. The most useful contribution is a Dockerfile that BuildKit builds and Flashbake does not, or builds differently.

## Report a Dockerfile incompatibility

[Open an incompatibility issue](https://github.com/atombarel/flashbake/issues/new?template=dockerfile-incompatibility.yml). Give:

- The smallest Dockerfile and context that reproduce the problem. Remove secrets, private registries and internal hostnames.
- The exact command, the output of `flashbake --version`, the platform and the runtime (sandboxed or in place).
- What BuildKit produces (`docker buildx build`) and what Flashbake produces.
- The output of the same build with `FLASHBAKE_ENGINE=native` and `--progress=plain`. Without `FLASHBAKE_ENGINE=native`, Flashbake can hand unsupported syntax to BuildKit and hide the problem.

If the problem is a security vulnerability, do not open an issue. Follow [SECURITY.md](SECURITY.md).

## Build and test

You need a recent stable Rust toolchain. `RUN` needs Linux: on macOS, only Dockerfiles without `RUN` build.

```sh
cargo build --release --locked
cargo test --release --locked
```

The runtimes have their own tests. They start containers, so run them on a disposable Linux machine.

```sh
./scripts/test-linux.sh                    # sandboxed runtime
python3 scripts/test-pod.py flashbake:ci   # in-place runtime, see "Build from source" in README.md
```

Archive extraction, path and symlink resolution and `.dockerignore` have fuzz targets. `cargo test` runs them on fixed input. Run libFuzzer before you change these modules, see [fuzz/README.md](fuzz/README.md).

```sh
cargo +nightly fuzz run unpack -- -max_total_time=600
```

The compatibility suite compares Flashbake with Docker Buildx. Read [compat/README.md](compat/README.md) for its requirements.

```sh
python3 -m unittest discover -s compat
python3 compat/run.py --quick
python3 compat/run.py --suite local --runtime both
python3 compat/run.py --case official-redis
FLASHBAKE_BIN=target/release/flashbake sh scripts/test-e2e.sh
```

## Add a compatibility case

A reproduction that becomes a case stays fixed.

- A divergence that a few Dockerfile lines reproduce goes in `compat/synthetic.py`. CI runs these cases on every push.
- A small local case with its own files goes in `compat/cases/`. Keep it offline when possible.
- A pinned upstream project goes in `compat/projects.json`, with its revision and archive SHA-256.
- An official image recipe goes in `compat/services.json`.

Run the case with `python3 compat/run.py --case <name>` before and after your fix. The pull request must show both results.

## Pull requests

- Open an issue first for a large change, a new flag or a change of behavior.
- Keep one subject per pull request. Add a test that fails without the change. A security fix needs a unit test with the hostile input, next to the code (see `src/rootfs/extract_tests.rs` and `src/testing.rs`).
- Run `cargo fmt`, `cargo clippy --locked --all-targets -- -D warnings` and the tests before you push. On Linux, the tests in `rootfs::pod::tests` need root: run `cargo test --locked -- --skip rootfs::pod::tests`, then `sudo cargo test --locked --lib rootfs::pod::tests`.
- CI (`.github/workflows/ci.yml`) runs on every push. It also checks the documentation, `cargo deny check`, the static release build, a short fuzz run and line coverage on Linux. Coverage must stay above the floor in the workflow.
- Unit tests go in a `<name>_tests.rs` file next to the module, declared with `#[cfg(test)] mod <name>_tests;`.
- Write the commit subject as a sentence in the imperative mood, without a prefix, for example `Preserve directory permissions above pod whiteouts`.
- Update the documentation (`README.md`, `README.fr.md`, `docs/`) when behavior changes.

## License

Flashbake is licensed under the [Apache License 2.0](LICENSE). By submitting a contribution, you agree that it is licensed under the same terms, as section 5 of the license states. There is no separate contributor agreement.
