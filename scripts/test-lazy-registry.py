#!/usr/bin/env python3
"""Check that registry pushes with RUN stay lazy, in fresh jobs, against an
isolated registry. Every job starts with an empty Flashbake store, like a CI
pod, and the registry access log records every blob download.

  * a fully cached rebuild downloads no base or cache layer;
  * a COPY after a cached RUN uses the imported catalog and downloads nothing;
  * a RUN miss downloads its real inputs but never an invalidated cache layer;
  * an uncached RUN after a cached RUN receives the remote layers it needs;
  * a multi-stage build with COPY --from and mode=max cache stays lazy.

Usage: test-lazy-registry.py IMAGE  (the pod CI image, see ci/Dockerfile.pod,
or any Flashbake image whose RUN runtime works in a default container).
"""
import argparse
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import uuid

LARGE = 1 << 20
LOG = re.compile(r'"GET /v2/(\S+)/blobs/(sha256:[0-9a-f]{64}) HTTP/1\.[01]" 200 (\d+)')


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True, stderr=subprocess.STDOUT)


class Registry:
    def __init__(self):
        self.id = docker("run", "-d", "--rm", "registry:2").strip()
        self.seen = 0

    def downloads(self):
        """Large blob downloads since the previous call: {digest: count}."""
        lines = docker("logs", self.id).splitlines()
        fresh, self.seen = lines[self.seen:], len(lines)
        out = {}
        for line in fresh:
            m = LOG.search(line)
            if m and int(m.group(3)) >= LARGE:
                out[m.group(2)] = out.get(m.group(2), 0) + 1
        return out

    def manifest(self, ref):
        repo, tag = ref.split("/", 1)[1].rsplit(":", 1)
        out = docker("exec", self.id, "wget", "-qO-",
                     "--header", "Accept: application/vnd.oci.image.manifest.v1+json",
                     f"http://127.0.0.1:5000/v2/{repo}/manifests/{tag}")
        return out

    def stop(self):
        docker("rm", "-fv", self.id)


def base_context(ctx):
    """A tiny BusyBox root from Alpine plus 4 MiB of incompressible payload.
    The CI image has no BusyBox, so the root comes from the host."""
    ctx = Path(ctx)
    container = docker("create", "alpine:3.22").strip()
    try:
        export = subprocess.run(["docker", "export", container], check=True,
                                stdout=subprocess.PIPE).stdout
    finally:
        docker("rm", container)
    root = ctx / "root"
    with tarfile.open(fileobj=io.BytesIO(export)) as archive:
        keep = [m for m in archive if m.name == "bin/busybox"
                or m.name.startswith("lib/ld-musl-") or m.name.startswith("lib/libc.musl-")]
        archive.extractall(root, members=keep, filter="tar")
    for app in ["sh", "head", "wc", "cat", "test", "echo"]:
        (root / "bin" / app).symlink_to("busybox")
    (ctx / "payload").write_bytes(os.urandom(4 << 20))
    (ctx / "Dockerfile").write_text("FROM scratch\nCOPY root /\nCOPY payload /payload\n")


def check(image, runtime, extra=()):
    seed = tempfile.TemporaryDirectory()
    os.chmod(seed.name, 0o755)
    base_context(seed.name)
    registry = Registry()
    host = "127.0.0.1:5000"
    prefix = f"{host}/{uuid.uuid4().hex}"

    def job(script, expect=()):
        env = ["-e", "FLASHBAKE_INSECURE_REGISTRIES=" + host, "-e", "FLASHBAKE_POD_CACHE_WRITE=1",
               "-e", "FLASHBAKE_TIMINGS=1"]
        if runtime:
            env += ["-e", "FLASHBAKE_RUNTIME=" + runtime]
        out = docker("run", "--rm", "--network", "container:" + registry.id, *env, *extra,
                     "-v", f"{seed.name}:/seed:ro",
                     "--entrypoint", "sh", image, "-ec",
                     "mkdir -p /tmp/work && cd /tmp/work\n" + script)
        for text in expect:
            assert text in out, (text, out)
        return out

    def layers(ref):
        return [d["digest"] for d in json.loads(registry.manifest(ref))["layers"]]

    try:
        base = prefix + "/base:v1"
        job(f"flashbake build --push -t {base} /seed\n")
        base_layers = set(layers(base))
        registry.downloads()

        # --- single stage: RUN then COPY -----------------------------------
        tag, cache = prefix + "/app:v1", prefix + "/app:cache"
        cache_args = f"--cache-from type=registry,ref={cache} --cache-to type=registry,ref={cache},mode=max"

        def single(deps, revision):
            return f"""mkdir ctx && echo {revision} >ctx/revision
cat >ctx/Dockerfile <<'EOF'
FROM {base}
RUN head -c 3000000 /dev/urandom >/deps && echo {deps} >/deps.id
COPY revision /revision
EOF
flashbake build --push -t {tag} {cache_args} ctx
"""
        job(single("one", "r1"), ["BUILT RUN"])
        registry.downloads()
        old_run = [d for d in layers(tag) if d not in base_layers]

        out = job(single("one", "r1"), ["CACHED RUN", "CACHED COPY"])
        got = registry.downloads()
        assert not got, ("repeat downloaded layers", got, out)
        print("PASS repeat: zero layer downloads")

        out = job(single("one", "r2"), ["CACHED RUN", "BUILT COPY"])
        got = registry.downloads()
        assert not got, ("app change downloaded layers", got, out)
        print("PASS app: COPY after cached RUN uses the imported catalog")

        out = job(single("two", "r2"), ["BUILT RUN"])
        got = registry.downloads()
        assert not set(got) & set(old_run), ("deps miss downloaded the old RUN layer", got, old_run)
        assert set(got) <= base_layers and max(got.values(), default=1) == 1, got
        print("PASS deps: miss fetches only the base, once")

        # --- uncached RUN over a cached RUN ----------------------------------
        tag2, cache2 = prefix + "/chain:v1", prefix + "/chain:cache"

        def chain(check):
            return f"""mkdir ctx
cat >ctx/Dockerfile <<'EOF'
FROM {base}
RUN head -c 2000000 /dev/urandom >/big
RUN test "$(wc -c </big)" -eq 2000000 && test "$(wc -c </payload)" -eq 4194304 && echo {check} >/checked
EOF
flashbake build --push -t {tag2} --cache-from type=registry,ref={cache2} --cache-to type=registry,ref={cache2},mode=max ctx
"""
        job(chain("a"))
        registry.downloads()
        out = job(chain("b"), ["CACHED RUN /bin/sh -c head", "BUILT RUN /bin/sh -c test"])
        got = registry.downloads()
        first_run = [d for d in layers(tag2) if d not in base_layers][0]
        # Large layers only: the base payload and the cached RUN output.
        assert first_run in got and set(got) <= base_layers | {first_run}, (got, out)
        assert all(n == 1 for n in got.values()), got
        print("PASS chain: uncached RUN receives base and cached RUN layers once")

        # --- multi-stage, COPY --from, mode=max ------------------------------
        tag3, cache3 = prefix + "/multi:v1", prefix + "/multi:cache"

        def multi(revision):
            return f"""mkdir ctx && echo {revision} >ctx/revision
cat >ctx/Dockerfile <<'EOF'
FROM {base} AS build
RUN head -c 2000000 /dev/urandom >/artifact
FROM {base}
COPY --from=build /artifact /artifact
COPY revision /revision
EOF
flashbake build --push -t {tag3} --cache-from type=registry,ref={cache3} --cache-to type=registry,ref={cache3},mode=max ctx
"""
        job(multi("r1"))
        registry.downloads()
        out = job(multi("r1"), ["CACHED RUN", "CACHED COPY"])
        assert not registry.downloads(), out
        out = job(multi("r2"), ["CACHED RUN", "BUILT COPY revision"])
        got = registry.downloads()
        assert not got, ("multi-stage app change downloaded layers", got, out)
        print("PASS multi-stage: cached COPY --from and new COPY download nothing")

        # --- multi-stage to scratch: intermediate stage base catalog ----------
        tag4, cache4 = prefix + "/scratch:v1", prefix + "/scratch:cache"
        scratch_recipe = f"""mkdir ctx && echo r1 >ctx/src.txt
cat >ctx/Dockerfile <<'EOF'
FROM {base} AS build
WORKDIR /src
COPY src.txt .
RUN head -c 2000000 /dev/urandom >/artifact
FROM scratch
COPY --from=build /artifact /artifact
EOF
flashbake build --push -t {tag4} --cache-from type=registry,ref={cache4} --cache-to type=registry,ref={cache4},mode=max ctx
"""
        job(scratch_recipe)
        registry.downloads()
        out = job(scratch_recipe, ["CACHED COPY src.txt", "CACHED RUN", "CACHED COPY /artifact"])
        got = registry.downloads()
        assert not got, ("multi-stage to scratch repeat downloaded layers", got, out)
        print("PASS multi-stage to scratch: intermediate base catalog prevents downloads on repeat")

        # A local export of a lazy build still receives every layer.
        out = job(single("one", "r1").replace(
            "flashbake build --push", "flashbake build --push -o type=oci,dest=/tmp/out.tar") +
            'test "$(wc -c </tmp/out.tar)" -gt 7000000\n')
        print("PASS mixed push and OCI export materializes remote layers")
    finally:
        registry.stop()
        seed.cleanup()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("image", help="Flashbake CI image")
    parser.add_argument("--runtime", help="FLASHBAKE_RUNTIME for the jobs")
    parser.add_argument("--docker-arg", action="append", default=[],
                        help="extra docker run argument, e.g. --security-opt=seccomp=unconfined")
    args = parser.parse_args()
    try:
        check(args.image, args.runtime, args.docker_arg)
    except subprocess.CalledProcessError as e:
        print(e.output)
        raise
