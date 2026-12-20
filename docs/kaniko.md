# Kaniko executor CLI compatibility

Use `flashbake kaniko` or invoke the Flashbake binary through a symlink named
`executor`. The usual `flashbake build` and `docker build` commands keep their
existing argument conventions.

```sh
flashbake kaniko --context=dir://. --no-push --digest-file=/tmp/image.digest

# Publish an image and a registry cache
flashbake kaniko -c /workspace -f ci/Dockerfile \
  --destination=registry.example.org/team/app:v1 \
  --destination=registry.example.org/team/app:latest \
  --cache=true --cache-repo=registry.example.org/team/app-cache:ci
```

## Supported options

- `-c`, `--context` defaults to `/workspace`. Use a directory, `dir://PATH`,
  `tar://stdin` (or `-`), or a Git URL or HTTP(S) archive supported by Flashbake.
- `-f`, `--dockerfile` defaults to the context Dockerfile. For local builds an
  existing explicit path takes precedence over a context-relative path.
- Repeat `--build-arg` and `--label` for multiple values. Select a stage with
  `--target` and a platform with `--custom-platform`.
- Repeat `-d` or `--destination` for multiple tags. **Images push by default.**
  With `--no-push`, tags stay local and destinations are optional.
- `--digest-file` writes the SHA-256 manifest or index digest without a newline
  after success. The parent directory must exist.
- `--single-snapshot` and repeatable `--ignore-path` pass through to the build
  engine and require a Flashbake build with those options.
- Boolean options accept a bare flag, `=true` or `=false`.

## Cache and migration limits

Caching defaults to off (`build --no-cache`). With `--cache`, Flashbake imports
and exports its own registry cache using `--cache-repo`. Without that option,
the first destination supplies the repository, e.g. `registry.example.org/team/app:v1`
uses `registry.example.org/team/app/cache:latest`. Supply an explicit cache
repository when building without destinations. Use a separate, trusted cache
reference. Existing Kaniko layer caches have a different format.

**Even with `--no-push`, caching can publish cache layers.** Add `--no-push-cache`
to keep registry cache access read-only. Registry authentication, runtime
selection and Dockerfile execution follow Flashbake settings.

Run `flashbake kaniko --help` for the accepted flags. Unsupported options
such as `--snapshot-mode`, `--cache-ttl`, `--tar-path` and `--skip-tls-verify`
fail before building. Cloud bucket contexts and local `tar://PATH` are
unsupported. Pipe a local archive into `--context=tar://stdin`.
