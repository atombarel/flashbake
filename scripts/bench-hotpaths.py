#!/usr/bin/env python3
"""Compare native Linux builds. Only the initial seed pull needs external network access."""

import argparse
import hashlib
import json
import os
import platform
import random
import shutil
import statistics
import subprocess
import tempfile
import time
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BASES = ("alpine:3.22", "node:24-alpine")
PUBLIC = {
    "golang": ("golang:1.25", "main.go", '"ok": true'),
    "node": ("node:24-slim", "src/server.js", "ok: true"),
    "python": ("python:3.13-slim", "app/__main__.py", '"ok": True'),
}
DEFAULT = ("baseline", "candidate")


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def clean(path):
    # Some files in extracted images are owned by subordinate UIDs.
    try:
        shutil.rmtree(path)
    except PermissionError:
        subprocess.run(["unshare", "--map-root-user", "--map-auto", "--",
                        "rm", "-rf", "--", path], check=True)


def call(binary, args, cache, extra, offline=True):
    env = {k: v for k, v in os.environ.items() if not k.startswith("FLASHBAKE_")}
    env.pop("DOCKER_DEFAULT_PLATFORM", None)
    env.update(FLASHBAKE_ENGINE="native", FLASHBAKE_CACHE=str(cache), **extra)
    if offline:
        env["FLASHBAKE_OFFLINE"] = "1"
    # On POSIX, wait(timeout=...) can sleep for several milliseconds after
    # the process exits. Use a blocking wait for sub-10 ms cached builds.
    start = time.perf_counter_ns()
    run = subprocess.run([binary, *args], env=env, capture_output=True)
    ms = (time.perf_counter_ns() - start) / 1e6
    if run.returncode:
        raise RuntimeError(f"{binary} {args}\n{run.stderr.decode(errors='replace')}")
    return round(ms, 3), run.stdout.decode().strip()


def registry(seed, sample, work):
    """Serve the exact Node blobs with a fixed delay between writes to each client."""
    media = "application/vnd.oci.image.manifest.v1+json"
    arch = {"aarch64": "arm64", "x86_64": "amd64"}[platform.machine()]
    key = json.dumps(["docker.io/library/" + BASES[1], arch], separators=(",", ":"))
    base = json.loads((seed / "v2/bases" / hashlib.sha256(key.encode()).hexdigest()).read_text())
    manifest = json.dumps({"schemaVersion": 2, "mediaType": media, "config": base["config"],
                           "layers": base["layers"]}).encode()
    manifest_id = "sha256:" + hashlib.sha256(manifest).hexdigest()
    bodies = {d["digest"]: (seed / "v2/blobs/sha256" / d["digest"][7:]).read_bytes()
              for d in [base["config"], *base["layers"]]}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path == "/v2/":
                content, kind, key = b"{}", "application/json", None
            elif "/manifests/" in self.path:
                content, kind, key = manifest, media, manifest_id
            elif "/blobs/" in self.path:
                key = self.path.split("/")[-1]
                content, kind = bodies[key], "application/octet-stream"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(content)))
            if key:
                self.send_header("Docker-Content-Digest", key)
            self.end_headers()
            chunk = 256 * 1024
            for i in range(0, len(content), chunk):
                if i:
                    time.sleep(0.001)
                self.wfile.write(content[i:i + chunk])

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        tag = f"127.0.0.1:{server.server_port}/node:test"
        thread = threading.Thread(target=server.serve_forever, args=(0.02,))
        thread.start()

        def pull(key, binary, env, trial):
            cache = work / "download"
            ms, _ = call(binary, ["pull", tag], cache, dict(env, NO_PROXY="127.0.0.1"), offline=False)
            (ref,) = (cache / "v2/bases").iterdir()
            if json.loads(ref.read_text())["layers"] != base["layers"]:
                raise RuntimeError("Unexpected layer order")
            if not any((cache / "v2/snapshots").glob("*/usr/local/bin/node")):
                raise RuntimeError("Node snapshot missing")
            clean(cache)
            return ms, manifest_id

        try:
            sample("pull_node", pull)
        finally:
            server.shutdown()
            thread.join()


def measure(args, work):
    variants = {
        "baseline": (args.baseline, {}),
        "candidate": (args.candidate, {}),
        "upper_tmpfs": (args.candidate, {"FLASHBAKE_RUN_TMPFS": "1"}),
        "stat_cache": (args.candidate, {"FLASHBAKE_STAT_CACHE": "1"}),
    }
    seed = args.seed or work / "seed"
    if not args.seed:
        bases = list(BASES)
        if args.include_public:
            bases.extend(base for base, _, _ in PUBLIC.values())
        for base in bases:
            call(args.baseline, ["pull", "--no-unpack", base], seed, {}, offline=False)

    def fresh(cache):
        for d in ("bases", "blobs"):
            shutil.copytree(seed / "v2" / d, cache / "v2" / d, copy_function=os.link)

    result = {
        "environment": {
            "kernel": platform.release(),
            "arch": platform.machine(),
            "uid": os.getuid(),
            "cpus": len(os.sched_getaffinity(0)),
            "crun": subprocess.check_output(["crun", "--version"], text=True).splitlines()[0],
            "samples": args.runs,
            "script_sha256": digest(Path(__file__)),
            "binary_sha256": {k: digest(variants[k][0]) for k in DEFAULT},
            "bases": sorted(json.loads(f.read_text())["digest"]
                            for f in (seed / "v2/bases").iterdir()),
        },
        "cases": {},
    }

    def sample(name, operation, labels=DEFAULT, *, changing=False):
        if args.case and name not in args.case:
            return
        times = {key: [] for key in labels}
        outputs = []
        for i in range(args.runs + 1):
            ids = set()
            start = i % len(labels)
            for key in labels[start:] + labels[:start]:
                ms, image_id = operation(key, *variants[key], i)
                ids.add(image_id)
                if i:  # discard one warm-up per variant
                    times[key].append(ms)
            if len(ids) != 1:
                raise RuntimeError(f"{name} trial {i} returned different configuration IDs: {ids}")
            outputs.append(ids.pop())
        if len(set(outputs)) != (len(outputs) if changing else 1):
            raise RuntimeError(f"{name} returned unexpected output IDs across trials")
        medians = {k: round(statistics.median(v), 3) for k, v in times.items()}
        result["cases"][name] = {
            "output": outputs[1:] if changing else outputs[0],
            "median_ms": medians, "samples_ms": times,
        }
        print(name, medians, flush=True)

    def extract(key, binary, env, trial):
        # Each invocation starts with only verified blobs. Cleanup is untimed.
        cache = work / "unpack"
        fresh(cache)
        elapsed = call(binary, ["pull", BASES[1]], cache, env)
        if not any((cache / "v2/snapshots").glob("*/usr/local/bin/node")):
            raise RuntimeError("Node snapshot missing")
        clean(cache)
        return elapsed

    if not args.case or "pull_node" in args.case:
        registry(seed, sample, work)
    sample("unpack_node", extract)

    tree = work / "tree"
    for i in range(3000):
        p = tree / f"level1/level2/{i // 100}/{i}"
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(("abcd" + str(i)) * 40)
    data = work / "payload"
    data.write_bytes(random.Random(471).randbytes(16 * 1024 * 1024))

    def build(name, recipe, labels=DEFAULT, *, warm=False, miss=False, local=False):
        if args.case and name not in args.case:
            return
        ctx = work / ("ctx-" + name)
        if recipe is None:
            ctx = ROOT / "examples" / name
        else:
            ctx.mkdir()
            (ctx / "Dockerfile").write_text(recipe + "\n")
            if "COPY tree" in recipe:
                shutil.copytree(tree, ctx / "tree", copy_function=os.link)
                (ctx / ".dockerignore").write_text("**/*.bak\n**/build\n.git\nnode_modules\n*.tmp\n")
            if "COPY data" in recipe:
                os.link(data, ctx / "data")
        dest = work / "output"
        flags = [] if warm or miss else ["--no-cache"]
        export = "local" if local else "oci"
        cmd = ["build", "--network=none", "-q", *flags, "-o",
               f"type={export},dest={dest}", ctx]

        def run(key, binary, env, trial):
            cache = work / key
            if not cache.exists():
                fresh(cache)
            for base in BASES:
                if recipe is None or base in recipe:
                    marker = cache / base
                    if not marker.exists():
                        call(binary, ["pull", base], cache, env)
                        marker.touch()
            if miss and (cache / "v2/steps").is_dir():
                # Keep the blobs and remove only this temporary store's step records.
                clean(cache / "v2/steps")
            elapsed = call(binary, cmd, cache, env)
            if local:
                p = "app/level1/level2/29/2999"
                assert (dest / p).read_bytes() == (tree / Path(p).relative_to("app")).read_bytes()
                clean(dest)
            else:
                assert dest.stat().st_size > 1024
                dest.unlink()
            return elapsed

        sample(name, run, labels)

    ram = (*DEFAULT, "upper_tmpfs")
    stat = (*DEFAULT, "stat_cache")
    build("run_files", """FROM alpine:3.22
RUN mkdir /many; i=0; while [ $i -lt 4000 ]; do echo $i > /many/$i; i=$((i+1)); done
RUN test -s /many/3999""", ram)
    build("run_small", """FROM alpine:3.22
RUN echo ok >/a
RUN cat /a >/b
RUN test -s /b""", ram)
    build("run_overlap", """FROM alpine:3.22
COPY data /seed
RUN cp /seed /output
RUN sleep 0.1; cmp /seed /output && echo end >/output""")
    build("stages", """FROM alpine:3.22 AS a
RUN sleep 0.1; echo a >/a
FROM alpine:3.22 AS b
RUN sleep 0.1; echo b >/b
FROM scratch
COPY --from=a /a /a
COPY --from=b /b /b""")
    build("copy_from", """FROM scratch AS build
COPY data /out/data
FROM scratch
COPY --from=build /out/data /data""")
    build("copy_from_tree", "FROM scratch AS build\nCOPY tree /out\nFROM scratch\n" +
          "\n".join(f"COPY --from=build /out/level1/level2/9/99{i} /file{i}" for i in range(6)))
    build("copy_large", "FROM scratch\nCOPY data /data")
    build("copy_tree", "FROM scratch\nCOPY tree /app")
    build("miss_tree", "FROM scratch\nCOPY tree /app", miss=True)
    build("warm_tree", "FROM scratch\nCOPY tree /app", stat, warm=True)
    build("warm_large", "FROM scratch\nCOPY data /app", stat, warm=True)
    build("local", "FROM scratch\nCOPY tree /app", warm=True, local=True)
    build("node", None, ram)
    build("npm", None, ram)

    def changed(name, base, path, marker):
        # Keep a separate compiler and step cache per binary. Each pair gets
        # the same new source and must produce the same new configuration.
        case = name + "_changed"
        if args.case and case not in args.case:
            return
        ctx = work / case
        shutil.copytree(ROOT / "examples/public" / name, ctx)
        source = ctx / path
        original = source.read_text()
        if original.count(marker) != 1:
            raise ValueError(f"Expected one response field in {path}")
        dest = work / "output"
        cmd = ["build", "--network=none", "-q", "-o", f"type=oci,dest={dest}", ctx]
        for key in DEFAULT:
            cache = work / (case + "-" + key)
            fresh(cache)
            call(variants[key][0], ["pull", base], cache, {})

        def run(key, binary, env, trial):
            source.write_text(original.replace(marker, f'{marker}, "revision": "{trial:06d}"'))
            elapsed = call(binary, cmd, work / (case + "-" + key), env)
            assert dest.stat().st_size > 1024
            dest.unlink()
            return elapsed

        sample(case, run, changing=True)
        for key in DEFAULT:
            clean(work / (case + "-" + key))

    if args.include_public:
        for name, config in PUBLIC.items():
            changed(name, *config)
    if args.case and set(args.case) != result["cases"].keys():
        raise ValueError(f"Unknown cases: {set(args.case) - result['cases'].keys()}")
    args.output.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--seed", type=Path, help="Pre-fetched Flashbake store on the same filesystem")
    parser.add_argument("--runs", type=int, default=9)
    parser.add_argument("--case", action="append", help="Run just this case (repeatable)")
    parser.add_argument("--include-public", action="store_true",
                        help="Also rebuild the Go, Node and Python servers after source edits")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.baseline = args.baseline.resolve()
    args.candidate = args.candidate.resolve()
    if args.runs < 1:
        parser.error("--runs must be positive")
    scratch = Path(tempfile.mkdtemp(dir=os.environ.get("TMPDIR", "/var/tmp")))
    try:
        measure(args, scratch)
    finally:
        clean(scratch)
