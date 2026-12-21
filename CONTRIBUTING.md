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

The compatibility suite compares Flashbake with Docker Buildx. Read [compat/README.md](compat/README.md) for its requirements.

```sh
python3 -m unittest discover -s compat
python3 compat/run.py --quick
python3 compat/run.py --case official-redis
```

## Add a compatibility case

A reproduction that becomes a case stays fixed.

- A small local case goes in `compat/cases/`. Keep it offline when possible.
- A pinned upstream project goes in `compat/projects.json`, with its revision and archive SHA-256.
- An official image recipe goes in `compat/services.json`.

Run the case with `python3 compat/run.py --case <name>` before and after your fix. The pull request must show both results.

## Pull requests

- Open an issue first for a large change, a new flag or a change of behavior.
- Keep one subject per pull request. Add a test that fails without the change.
- Run `cargo fmt`, `cargo clippy --release --locked` and the tests before you push.
- Write the commit subject as a sentence in the imperative mood, without a prefix, for example `Preserve directory permissions above pod whiteouts`.
- Update the documentation (`README.md`, `README.fr.md`, `docs/`) when behavior changes.

## License

Flashbake is licensed under the [Apache License 2.0](LICENSE). By submitting a contribution, you agree that it is licensed under the same terms, as section 5 of the license states. There is no separate contributor agreement.
