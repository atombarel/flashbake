#!/usr/bin/env python3
"""Compare pristine base-only and hot builds on a disposable Linux host.

The reference engine has a *private* containerd, Docker socket and data root.
Never prune the system builder. For OCI export, Flashbake runs as an ordinary
user without Docker access. For --mode=load both clients use the private
Docker daemon and run under the same account. In docker-base mode only
Docker holds a copy of the base when starting each uncached build.
"""

import argparse
import contextlib
import gzip
import hashlib
import io
import json
import math
import os
import platform
import pwd
import random
import shutil
import statistics
import subprocess as sp
import tarfile
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/release/flashbake"
BASE = "alpine:3.22"
ALPINE_CASES = ["link", "copy", "mib", "tree", "run", "multi", "thirty"]
NODE_CASES = ["node", "npm"]
# Official images at their default (Debian) variant; one base per run.
PUBLIC_CASES = {
    "pub-node": "node:24-slim",
    "pub-python": "python:3.13-slim",
    "pub-golang": "golang:1.25",
    "pub-nginx": "nginx:1.29",
    "pub-postgres": "postgres:17",
    "pub-redis": "redis:8",
}
# Final stage FROM scratch: the output does not inherit the base layers.
SCRATCH_FINAL = {"pub-golang"}
TAG = "flashbake-bench:amd64"
STAMP = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def run(argv, *, env, user=None, timeout=900):
    opts = (
        {}
        if user is None
        else {"user": user.pw_uid, "group": user.pw_gid, "extra_groups": []}
    )
    start = time.perf_counter_ns()
    proc = sp.run(
        argv, env=env, capture_output=True, timeout=timeout, check=False, **opts
    )
    ms = round((time.perf_counter_ns() - start) / 1e6, 3)
    if proc.returncode:
        raise RuntimeError(f"{argv}: {proc.stderr.decode()[-4000:]}")
    return ms, proc.stdout.decode(), proc.stderr.decode()


@contextlib.contextmanager
def process(args, path, ready):
    with open(path, "wb") as log:
        proc = sp.Popen(args, stdin=sp.DEVNULL, stdout=log, stderr=log)
        try:
            for _ in range(300):
                if proc.poll() is not None:
                    raise RuntimeError(path.read_text()[-3000:])
                if ready():
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError(path.read_text()[-3000:])
            yield
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=20)
            except sp.TimeoutExpired:
                proc.kill()
                proc.wait()


@contextlib.contextmanager
def docker_lab(work, base_name):
    # A second dockerd without an explicit containerd can share the host store.
    d = work / "engine"
    d.mkdir(mode=0o700)
    ctr = d / "c.sock"
    sock = d / "d.sock"
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(d),
        "DOCKER_CONFIG": str(d / "cli"),
        "DOCKER_HOST": f"unix://{sock}",
        "DOCKER_BUILDKIT": "1",
    }
    (d / "cli").mkdir()
    (d / "config.json").write_text("{}")
    (d / "config.toml").write_text(
        'version = 3\ndisabled_plugins = ["io.containerd.cri.v1.images", "io.containerd.cri.v1.runtime"]\n'
    )
    containerd = [
        "containerd",
        "--config",
        d / "config.toml",
        "--root",
        d / "cr",
        "--state",
        d / "cs",
        "--address",
        ctr,
    ]
    daemon = [
        "dockerd",
        "--config-file",
        d / "config.json",
        "--host",
        env["DOCKER_HOST"],
        "--containerd",
        ctr,
        "--data-root",
        d / "docker",
        "--exec-root",
        d / "run",
        "--pidfile",
        d / "pid",
        "--bridge=none",
        "--ip-forward=false",
        "--iptables=false",
        "--ip6tables=false",
        "--ip-masq=false",
    ]
    with (
        process(containerd, d / "containerd.log", ctr.exists),
        process(daemon, d / "docker.log", sock.exists),
    ):

        def docker(*args):
            return run(["docker", *args], env=env)[1].strip()

        if docker("info", "--format", "{{.DockerRootDir}}") != str(
            d / "docker"
        ) or docker("image", "ls", "-q"):
            raise RuntimeError("Reference engine is not an empty dedicated store")
        docker("pull", "--platform=linux/amd64", base_name)
        yield env, docker


def fixture(d, name):
    if name in PUBLIC_CASES:
        shutil.copytree(ROOT / "examples/public" / name.removeprefix("pub-"), d)
        return
    if name in ("multi", *NODE_CASES):
        shutil.copytree(
            ROOT / "examples" / ("multistage" if name == "multi" else name), d
        )
        return
    d.mkdir()
    recipe = [f"FROM {BASE}"]
    if name in ("link", "copy", "mib"):
        (d / "message").write_bytes(
            random.Random(90210).randbytes(1 << 20 if name == "mib" else 8)
        )
        recipe += ["COPY " + ("--link " if name == "link" else "") + "message /message"]
    elif name == "tree":
        (d / "src").mkdir()
        for i in range(256):
            (d / f"src/f{i:04}").write_bytes(random.Random(i).randbytes(1024))
        (d / "src/ignored.env").write_bytes(b"must not ship")
        (d / ".dockerignore").write_text("**/*.env\n")
        recipe += ["COPY src/ /app/"]
    elif name == "run":
        recipe += ["RUN echo hello > /message"]
    elif name == "thirty":
        (d / "input").write_text("sample\n")
        for i in range(10):
            recipe += [
                f"ENV STEP={i}",
                f"COPY input /input{i}",
                f"RUN cat /input{i} >> /message",
            ]
    else:
        raise ValueError(name)
    recipe.append(
        'CMD ["cat", "/app/f0000"]' if name == "tree" else 'CMD ["cat", "/message"]'
    )
    (d / "Dockerfile").write_text("\n".join(recipe) + "\n")


def verify(archive, base, inherits=True):
    """Check all compressed & uncompressed digests plus runtime config and added files."""
    with tarfile.open(archive, "r:") as outer:

        def read(ref):
            data = outer.extractfile("blobs/" + ref["digest"].replace(":", "/")).read()
            assert digest(data) == ref["digest"] and len(data) == ref["size"]
            return data

        index = json.load(outer.extractfile("index.json"))
        assert len(index["manifests"]) == 1
        manifest = json.loads(read(index["manifests"][0]))
        config = json.loads(read(manifest["config"]))
        assert config["os"] == "linux" and config["architecture"] == "amd64"
        prefix = len(base["layers"]) if inherits else 0
        assert [d["digest"] for d in manifest["layers"][:prefix]] == [
            d["digest"] for d in base["layers"][:prefix]
        ]
        files = {}
        ids = config["rootfs"]["diff_ids"]
        assert len(ids) == len(manifest["layers"])
        for i, layer in enumerate(manifest["layers"]):
            assert layer["mediaType"].endswith("gzip"), layer
            raw = gzip.decompress(read(layer))
            assert digest(raw) == ids[i]
            if i < prefix:
                continue
            with tarfile.open(fileobj=io.BytesIO(raw), mode="r:") as contents:
                for item in contents:
                    if item.isfile():
                        files[item.name.removeprefix("./")] = [
                            item.uid,
                            item.gid,
                            item.mode,
                            digest(contents.extractfile(item).read()),
                        ]
        assert files and all("ignored.env" not in p for p in files)
        return {"config": config["config"], "files": files}


def summary(values):
    return {
        "p50": round(statistics.median(values), 3),
        "p95": sorted(values)[math.ceil(len(values) * 0.95) - 1],
        "min": min(values),
        "max": max(values),
    }


def benchmark(opts, work, docker_env, docker):
    user = pwd.getpwnam(opts.user)
    if not user.pw_uid:
        raise ValueError("Pass a non-root account")
    load = opts.mode != "oci"
    docker_only = opts.mode == "docker-base"
    executable = BINARY
    if load:
        user = pwd.getpwuid(0)
        executable = work / "docker"
        executable.symlink_to(BINARY)
    else:
        # A rootless result must also be reproducible without a Docker group.
        run(
            ["test", "!", "-w", "/var/run/docker.sock"],
            env={"PATH": os.environ["PATH"]},
            user=user,
        )
        run(
            ["test", "!", "-w", str(work / "engine/d.sock")],
            env={"PATH": os.environ["PATH"]},
            user=user,
        )
    data = work / "build"
    data.mkdir(mode=0o755)
    os.chown(data, user.pw_uid, user.pw_gid)
    seed = data / "base"
    flashbake_env = {
        "PATH": os.environ["PATH"],
        "HOME": user.pw_dir,
        "USER": opts.user,
        "FLASHBAKE_ENGINE": "native",
        "FLASHBAKE_CACHE": str(seed),
    }
    if load:
        flashbake_env.update(docker_env)
    run([BINARY, "pull", opts.base], env=flashbake_env, user=user)
    flashbake_env["FLASHBAKE_OFFLINE"] = "1"
    refs = list((seed / "v2/bases").iterdir())
    assert len(refs) == 1
    base = json.loads(refs[0].read_text())
    initial = {d["digest"].split(":")[1] for d in [base["config"], *base["layers"]]}
    assert len(base["layers"]) >= 1
    docker_id = docker("image", "inspect", opts.base, "--format", "{{.Id}}")
    docker_diff_ids = json.loads(
        docker("image", "inspect", opts.base, "--format", "{{json .RootFS.Layers}}")
    )
    cfg = json.loads(
        (
            seed / "v2" / "blobs" / "sha256" / base["config"]["digest"].split(":")[1]
        ).read_text()
    )
    assert docker_diff_ids == cfg["rootfs"]["diff_ids"], "different base contents"
    cpu = next(
        l.split(":", 1)[1].strip()
        for l in Path("/proc/cpuinfo").read_text().splitlines()
        if l.startswith("model name")
    )
    meta = {
        "date": STAMP,
        "kernel": platform.release(),
        "cpu": cpu,
        "cpus": len(os.sched_getaffinity(0)),
        "docker": docker("version", "--format", "{{.Server.Version}}"),
        "buildx": docker("buildx", "version"),
        "buildkit": docker("buildx", "ls"),
        "arch": platform.machine(),
        "base": base,
        "flashbake_binary": digest(BINARY.read_bytes()),
        "samples": opts.runs,
        "flashbake_uid": user.pw_uid,
        "exporter": "Docker image store" if load else "type=oci,compression=gzip",
        "provenance": False,
        "network": "none",
        "mode": opts.mode,
        "base_name": opts.base,
        "docker_base_id": docker_id,
        "docker_base_diff_ids": docker_diff_ids,
        "script_sha256": digest(Path(__file__).read_bytes()),
        "flashbake_version": run([BINARY, "--version"], env=flashbake_env, user=user)[
            1
        ].strip(),
        "crun": run(
            ["crun", "--root", data / "version", "--version"], env=flashbake_env, user=user
        )[1].splitlines()[0],
        "kernel_page_cache_flushed": False,
        "duration": "spawn to exit including output; verification and cache preparation excluded",
    }
    report = {"environment": meta, "cases": {}}
    print(json.dumps(meta), flush=True)

    def fresh():
        cache = Path(tempfile.mkdtemp(dir=data))
        os.chown(cache, user.pw_uid, user.pw_gid)
        if docker_only:
            assert not any(cache.iterdir())
            return cache
        for folder in ["bases", "blobs/sha256"]:
            path = cache / "v2" / folder
            path.mkdir(parents=True)
            for entry in (seed / "v2" / folder).iterdir():
                os.link(entry, path / entry.name)
        for d in cache.rglob("*"):
            if d.is_dir():
                os.chown(d, user.pw_uid, user.pw_gid)
        assert sorted(p.name for p in (cache / "v2").iterdir()) == ["bases", "blobs"]
        assert {p.name for p in (cache / "v2/blobs/sha256").iterdir()} == initial
        return cache

    def reset():
        if docker("info", "--format", "{{.DockerRootDir}}") != str(
            work / "engine/docker"
        ):
            raise RuntimeError("Cannot reset a shared engine")
        if load:
            for tag in docker(
                "image", "ls", "--format", "{{.Repository}}:{{.Tag}}"
            ).splitlines():
                if tag in ("flashbake-bench:flashbake", "flashbake-bench:docker"):
                    docker("image", "rm", tag)
        for _ in range(3):
            docker("buildx", "prune", "--builder", "default", "--all", "--force")
            remaining = docker(
                "buildx", "du", "--builder", "default", "--format", "{{json .}}"
            )
            if not remaining:
                break
            time.sleep(0.1)
        if (
            remaining
            or docker("image", "ls", "--format", "{{.Repository}}:{{.Tag}}")
            != opts.base
        ):
            raise RuntimeError(f"Unexpected reference cache: {remaining}")

    for name in opts.cases:
        ctx = data / name
        fixture(ctx, name)
        expected = None
        cache = None
        row = report["cases"][name] = {"dockerfile": (ctx / "Dockerfile").read_text()}
        for state in ("base_only", "warm"):
            samples = {engine: [] for engine in ("flashbake", "docker")}
            proof = []
            for n in range(-1 if state == "warm" and load else 0, opts.runs):
                if state == "base_only":
                    if cache is not None:
                        shutil.rmtree(cache)
                    cache = fresh()
                    flashbake_env["FLASHBAKE_CACHE"] = str(cache)
                audit = {}
                for engine in list(samples) if n % 2 == 0 else list(reversed(samples)):
                    if state == "base_only" and (engine == "docker" or load):
                        reset()
                    dest = data / f"{engine}.tar"
                    tag = f"flashbake-bench:{engine}" if load else TAG
                    args = [
                        executable if engine == "flashbake" else "docker",
                        "build",
                        "--provenance=false",
                        "--network=none",
                        "--progress=plain",
                        "-t",
                        tag,
                    ]
                    if not load:
                        args += ["-o", f"type=oci,dest={dest},compression=gzip"]
                    args.append(str(ctx))
                    ms, _, logs = run(
                        args,
                        env=flashbake_env if engine == "flashbake" else docker_env,
                        user=user if engine == "flashbake" and not load else None,
                    )
                    if n < 0:
                        continue
                    if load:
                        docker(
                            "image",
                            "save",
                            "--platform=linux/amd64",
                            "-o",
                            str(dest),
                            tag,
                        )
                    if state == "base_only":
                        if engine == "flashbake":
                            assert "CACHED" not in logs and "BUILT" in logs
                        else:
                            steps = {
                                l.split(" ", 1)[0]: l
                                for l in logs.splitlines()
                                if "] " in l and l.startswith("#")
                            }
                            for line in logs.splitlines():
                                if line.endswith(" CACHED"):
                                    assert " FROM " in steps.get(line.split()[0], ""), (
                                        logs
                                    )
                    if engine == "flashbake" and state == "warm":
                        assert "BUILT" not in logs and "CACHED" in logs
                    if engine == "docker" and state == "warm":
                        assert " CACHED" in logs, logs
                    decoded = verify(dest, base, name not in SCRATCH_FINAL)
                    if expected is None:
                        expected = decoded
                        row["verified_files"] = len(decoded["files"])
                        row["config_and_files_digest"] = digest(
                            json.dumps(decoded, sort_keys=True).encode()
                        )
                    if expected != decoded:
                        opts.out.with_suffix(".mismatch.json").write_text(
                            json.dumps({"first": expected, engine: decoded}, indent=1)
                        )
                        raise RuntimeError(
                            f"{name}/{state}/{engine} mismatch: {str(expected)[:900]} vs {str(decoded)[:900]}"
                        )
                    audit[engine] = {
                        "bytes": dest.stat().st_size,
                        "cached": logs.count("CACHED"),
                    }
                    if n == 0:
                        row.setdefault("argv", {})[engine] = [
                            str(arg)
                            .replace(str(work), "$WORK")
                            .replace(str(ROOT), "$ROOT")
                            for arg in args
                        ]
                        row.setdefault("trace", {}).setdefault(state, {})[engine] = (
                            logs.replace(str(work), "$WORK")
                        )
                    samples[engine].append(ms)
                    dest.unlink()
                if n >= 0:
                    proof.append(audit)
            row[state] = {
                "ms": samples,
                "summary": {k: summary(v) for k, v in samples.items()},
                "audit": proof,
                "docker_builder_empty_before_each_build": state == "base_only",
                "flashbake_base_blobs_only_before_each_build": state == "base_only"
                and not docker_only,
                "flashbake_empty_before_each_build": state == "base_only" and docker_only,
            }
            print(name, state, row[state]["summary"], flush=True)
            opts.out.write_text(json.dumps(report, indent=2) + "\n")
        assert cache is not None
        shutil.rmtree(cache)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--user", required=True, help="ordinary Linux user for native rootless builds"
    )
    parser.add_argument("--runs", type=int, default=20)
    parser.add_argument("--mode", choices=["oci", "load", "docker-base"], default="oci")
    parser.add_argument("--out", type=Path)
    parser.add_argument(
        "--cases",
        nargs="+",
        choices=ALPINE_CASES + NODE_CASES + list(PUBLIC_CASES),
        default=ALPINE_CASES,
    )
    opts = parser.parse_args()
    public = [c for c in opts.cases if c in PUBLIC_CASES]
    if public and len(opts.cases) != 1:
        parser.error("Run each public image case on its own (one base per store)")
    node = any(c in NODE_CASES for c in opts.cases)
    if node and any(c in ALPINE_CASES for c in opts.cases):
        parser.error(
            "Run --cases node npm separately to keep a single base in each store"
        )
    if len(set(opts.cases)) != len(opts.cases):
        parser.error("Duplicate cases")
    opts.base = PUBLIC_CASES[public[0]] if public else "node:24-alpine" if node else BASE
    prefix = f"{public[0]}-" if public else "node-" if node else ""
    opts.out = opts.out or ROOT / f"target/linux-amd64-{prefix}{opts.mode}.json"
    if (
        __debug__ is False
        or os.getuid() != 0
        or platform.machine() != "x86_64"
        or opts.runs < 1
    ):
        parser.error(
            "Use a disposable amd64 Linux lab as root, Python assertions enabled"
        )
    with tempfile.TemporaryDirectory(dir="/var/tmp", prefix="rv-") as directory:
        work = Path(directory)
        work.chmod(0o755)
        with docker_lab(work, opts.base) as (docker_env, docker):
            benchmark(opts, work, docker_env, docker)
