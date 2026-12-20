# Native image snapshots

Native Linux builds, including pod builds, support two optional output controls.
With neither flag, Flashbake keeps the usual Dockerfile layers and cache keys.

```sh
flashbake build --single-snapshot --ignore-path /work/cache \
  --ignore-path /tmp/generated -t example .
```

- `--single-snapshot` preserves the external base layers and combines the
  filesystem instructions in the selected target's ancestry into one new OCI
  layer. A metadata-only build adds no layer. History keeps each instruction,
  with the last filesystem instruction representing the combined layer.
  Deleting a file created earlier in the build leaves no entry. Deleting a
  base file emits a whiteout. Opaque directories hide lower children even
  when the same layer adds replacements.
- `--ignore-path PATH` omits changes at that absolute image path and below it.
  Repeat the flag for multiple paths. Matching uses literal path components,
  so `/tmp/a` leaves `/tmp/ab` alone. Root, relative paths and `..` are rejected.
  Base contents at ignored paths survive, including when a parent is deleted.
  Without `--single-snapshot`, filtering preserves the layer count, including
  empty changesets.

Filtering happens after execution, before image and filesystem exports.
Later RUN instructions and COPY from earlier stages can still read ignored
files. Copying their contents elsewhere makes that copy visible. Pod mount
protections still apply. The flags require the native engine and do not
change which context files are sent or read.

## Cache and storage

The local step cache separates snapshot policies. Reordering or repeating
identical paths reuses the same cache. With ignored paths, execution layers
stay in the local store and are excluded from external step cache exports,
including max mode. Use secret mounts for credentials. Neither flag prevents
intermediate bytes from reaching disk or removes data already in a base.

The engine still takes per-instruction snapshots for execution and cache
reuse. Export scans generated layers and temporarily spools their payloads
under the store's work directory. Allow space for the uncompressed payload
of the group being combined, including overwritten files.
