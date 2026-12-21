# Fuzzing

Flashbake reads untrusted input with the registry credentials of a CI job, and in pod mode it replaces the root filesystem of its own container. These targets fuzz the code that reads that input.

| Target | Code under test | Invariant |
| --- | --- | --- |
| `unpack` | `rootfs::unpack_files`, `rootfs::merge_files` (ADD archives, context archives, local export) | No write, link or deletion outside the root. No setuid, setgid or device file on the host. |
| `layers` | `rootfs::extract` in portable mode, over several layers | The same, across layers, whiteouts and hard links. |
| `context` | `rootfs::resolve`, `ContextFiles::expand` (COPY and ADD sources) | Symlinks resolve inside the context. A selected source is never excluded by `.dockerignore`. |
| `dockerignore` | `context::Ignore` | No panic. Pruning a directory is sound: no descendant can be included. |
| `paths` | `rootfs::clean`, `rootfs::absolute` | The result has no `..` and stays below its root. |
| `import` | `Store::import` (`docker load`, OCI archives) | Only content-addressed blobs are written. |
| `decompress` | `archive::decoded` (gzip, bzip2, xz, zstd) | No panic, bounded memory. |

The harnesses are in [`src/fuzz.rs`](../src/fuzz.rs). Each one builds hostile archives and trees from the input: `..` components, absolute names and link targets, symlinks to a canary directory beside the root, hard links, whiteouts, setuid modes, devices and extended attributes. A harness panics only when an invariant breaks. An error from Flashbake is the expected result for hostile input.

`cargo test` also runs every harness on fixed seeds and on deterministic pseudo-random input, on stable Rust. libFuzzer explores much further: run it before you change one of these modules.

## Run

You need a nightly toolchain and `cargo-fuzz`.

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked
cargo +nightly fuzz list
cargo +nightly fuzz run layers -- -max_total_time=600
```

On Linux, run the extraction targets as an unprivileged user in a disposable machine or container. A regression in Flashbake would write outside the sandbox, by definition.

A failure writes the input to `fuzz/artifacts/<target>/`. Reproduce it with `cargo +nightly fuzz run <target> <file>`, then add the case as a unit test next to the code before you fix it.

## Add a target

1. Write `pub fn <name>(data: &[u8])` in `src/fuzz.rs`. Assert an invariant, do not assert that hostile input fails.
2. Add `fuzz/fuzz_targets/<name>.rs` and a `[[bin]]` entry in `fuzz/Cargo.toml`.
3. Add a test in `src/fuzz.rs` that runs the harness with `run`.
4. Check that the harness finds a bug: remove a check from the code under test for a moment, and run the target until it fails.
