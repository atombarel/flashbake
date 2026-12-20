#!/usr/bin/env python3
"""Real RUN and Docker archive output, using preloaded builder images.

POD_SCENARIO=registry starts each phase with an empty engine and uses a
registry cache. POD_BASE_REGISTRY points to a trusted local HTTP registry
with the benchmark bases in library/. POD_IMAGE overrides fb-pod:test.
"""
from datetime import datetime
import json
import os
import re
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
import tarfile
import io
import time
import uuid


def docker(*args, **kw):
    return sp.run(["docker", *args], check=True, stdout=sp.PIPE, stderr=sp.STDOUT,
                  timeout=420, **kw).stdout.decode(errors="replace")


cases = {"node": "index.js", "multistage": "src/name.txt", "public/golang": "main.go",
         "npm": "index.js", "public/redis": "redis.conf", "public/python": "app/__main__.py",
         "public/nginx": "nginx.conf", "public/postgres": "initdb/01-schema.sql"}
root = Path(__file__).resolve().parents[1]
results = Path(sys.argv[1]).resolve()
results.mkdir(parents=True, exist_ok=True)
scenario = os.getenv("POD_SCENARIO", "persistent")
if scenario not in ("registry", "persistent"):
    raise ValueError(f"unknown POD_SCENARIO {scenario}")



def trial(engine, case, temp):
    name = "fb-" + uuid.uuid4().hex[:12]
    src = temp / "context"
    shutil.copytree(root / "examples" / case, src)
    mirror = os.getenv("POD_BASE_REGISTRY")
    if mirror:
        file = src / "Dockerfile"
        file.write_text(re.sub(r"(?m)^(FROM |ARG ALPINE=)([a-z]+:)",
                               rf"\g<1>{mirror}/library/\g<2>", file.read_text()))
    # Keep macOS file sharing and its stale inode attributes out of Linux runs.
    volume = name + "-input" if sys.platform == "darwin" else None
    if volume:
        docker("volume", "create", volume)
    bind = f"{volume or src}:/workspace:ro"

    def stage():
        if volume:
            data = io.BytesIO()
            with tarfile.open(fileobj=data, mode="w") as archive:
                archive.add(src, arcname=".")
            docker("run", "-i", "--rm", "-v", f"{volume}:/workspace", "alpine",
                   "tar", "xf", "-", "-C", "/workspace", input=data.getvalue())
    stage()
    exports = temp / "exports"
    exports.mkdir()
    exports.chmod(0o777)  # rootless buildctl writes as UID 1000
    service = name + "-daemon"
    sockets = name + "-sockets"
    fresh = scenario == "registry"
    daemon = engine in ("rootless", "dind")
    registry = not mirror and (fresh or engine == "kaniko")
    persistent = not fresh and engine == "flashbake"
    if persistent:
        docker("volume", "create", name)
    if registry:
        docker("run", "-d", "--name", name + "-reg", "registry:2")
    try:
        if daemon:
            docker("volume", "create", sockets)
            if engine == "rootless":
                docker("run", "--rm", "-v", f"{sockets}:/ipc", "alpine", "chown", "1000:1000", "/ipc")
        if registry or mirror:
            host = mirror or docker("inspect", "-f", "{{.NetworkSettings.Networks.bridge.IPAddress}}", name + "-reg").strip() + ":5000"
            ref = f"type=registry,ref={host}/{name}:v1"
            config = temp / "buildkitd.toml"
            config.write_text(f'[registry."{host}"]\n  http = true\n')
            config.chmod(0o644)
        for phase in ("cold", "repeat", "edit"):
            if phase == "edit":
                # Atomic replacement also invalidates host/guest bind-mount metadata.
                path = src / cases[case]
                replacement = temp / "edit"
                replacement.write_bytes((path.read_bytes() if path.exists() else b"") + b"\n")
                replacement.replace(path)
                stage()
            # Reusing a just-unlinked name can hit stale OrbStack attributes.
            out = exports / f"image-{phase}.tar"
            log = results / f"{engine}-{case.replace('/', '-')}-{phase}.log"
            create = ["create", "--name", name, "-v", bind]
            export = ["-v", f"{exports}:/exports"]
            ipc = ["-v", f"{sockets}:/ipc"]
            server = ["create", "--name", service, *ipc]
            cache = []
            if fresh:
                if phase != "cold":
                    cache += ["--cache-from", ref]
                cache += ["--cache-to", ref + ",mode=max"]
            if engine == "flashbake":
                if persistent:
                    create += ["-v", f"{name}:/flashbake/store"]
                if fresh or mirror:
                    create += ["-e", "FLASHBAKE_POD_CACHE_WRITE=1", "-e", f"FLASHBAKE_INSECURE_REGISTRIES={host}"]
                create += [*export, "-e", "FLASHBAKE_TIMINGS=1", os.getenv("POD_IMAGE", "fb-pod:test"),
                           "flashbake", "build", *cache, "-t", "bench:v1", "-o",
                           f"type=docker,dest=/exports/{out.name}", "/workspace"]
            elif engine == "kaniko":
                create += [*export, "fb-kaniko:test", "--context=dir:///workspace", "--no-push",
                           "--destination=bench:v1", f"--tar-path=/exports/{out.name}", "--cache=true",
                           "--cache-copy-layers", f"--cache-repo={host}/{name}", f"--insecure-registry={host}"]
            elif engine == "dind":
                address = "unix:///ipc/docker.sock"
                server += ["--privileged", "--entrypoint", "dockerd", "docker:dind", f"--host={address}"]
                if fresh or mirror:
                    server += [f"--insecure-registry={host}"]
                if fresh:
                    server += ["--feature=containerd-snapshotter=true"]
                ready = ["docker", "-H", address, "info"]
                create += [*export, *ipc, "-e", f"DOCKER_HOST={address}", "--entrypoint", "docker",
                           "docker:dind", "buildx", "build", "--progress=plain", *cache,
                           "--provenance=false", "-t", "bench:v1", f"--output=type=docker,dest=/exports/{out.name}", "/workspace"]
            elif engine == "rootless":
                address = "unix:///ipc/buildkitd.sock"
                server += ["--security-opt", "seccomp=unconfined", "--security-opt", "apparmor=unconfined"]
                if fresh or mirror:
                    server += ["-v", f"{config}:/bench.toml:ro"]
                server += ["moby/buildkit:rootless", "--addr", address, "--oci-worker-no-process-sandbox"]
                if fresh or mirror:
                    server += ["--config", "/bench.toml"]
                ready = ["buildctl", "--addr", address, "debug", "workers"]
                create += [*export, *ipc, "--entrypoint", "buildctl", "moby/buildkit:rootless",
                           "--addr", address, "build", "--frontend=dockerfile.v0",
                           "--local", "context=/workspace", "--local", "dockerfile=/workspace",
                           "--output", f"type=docker,name=bench:v1,dest=/exports/{out.name}"]
                if fresh:
                    create += [arg.replace("--cache-from", "--import-cache").replace("--cache-to", "--export-cache") for arg in cache]
            else:
                raise ValueError(engine)
            daemon_setup = daemon_rm = 0
            try:
                # The build command is PID 1 of a fresh container for every
                # engine. Only the daemon can persist between phases.
                if daemon and (fresh or phase == "cold"):
                    start = time.monotonic()
                    docker(*server)
                    docker("start", service)
                    for attempt in range(100):
                        try:
                            docker("exec", service, *ready)
                            break
                        except sp.CalledProcessError:
                            if attempt == 99 or docker("inspect", "-f", "{{.State.Running}}", service).strip() != "true":
                                log.write_text(docker("logs", service))
                                raise
                            time.sleep(0.1)
                    daemon_setup = time.monotonic() - start
                start = time.monotonic()
                docker(*create)
                setup = time.monotonic() - start
                start = time.monotonic()
                started = time.time()
                output = docker("start", "-a", name)
                seconds = time.monotonic() - start
                state = json.loads(docker("inspect", "-f", "{{json .State}}", name))
                begin, end = [datetime.fromisoformat(state[key].replace("Z", "+00:00")).timestamp()
                              for key in ("StartedAt", "FinishedAt")]
                lifecycle = dict(process=round(end - begin, 3), startup=round(begin - started, 3),
                                 detach=round(started + seconds - end, 3))
                if engine == "flashbake":
                    timing = re.search(r"([0-9.]+) ms  build$", output, re.MULTILINE)
                    if timing:
                        lifecycle["build_ms"] = float(timing[1])
                log.write_text(output)
                size = out.stat().st_size
                assert size > 1024
                start = time.monotonic()
                docker("rm", "-v", name)
                teardown = time.monotonic() - start
                if daemon and (fresh or phase == "edit"):
                    start = time.monotonic()
                    docker("rm", "-fv", service)
                    daemon_rm = time.monotonic() - start
            except sp.CalledProcessError as e:
                with log.open("ab") as f:
                    f.write(e.output)
                print(engine, case, phase, "FAILED", log, flush=True)
                break
            print(json.dumps(dict(engine=engine, case=case, phase=phase, **lifecycle, seconds=round(seconds, 3),
                                  setup=round(setup, 3), teardown=round(teardown, 3),
                                  daemon_setup=round(daemon_setup, 3), daemon_rm=round(daemon_rm, 3),
                                  scenario=scenario, bytes=size)), flush=True)
    finally:
        sp.run(["docker", "rm", "-fv", name], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        if daemon:
            sp.run(["docker", "rm", "-fv", service], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
            docker("volume", "rm", sockets)
        if persistent:
            docker("volume", "rm", name)
        if registry:
            docker("rm", "-fv", name + "-reg")
        if volume:
            docker("volume", "rm", volume)


for workload in os.environ.get("POD_CASES", ",".join(cases)).split(","):
    for builder in sys.argv[2:]:
        with tempfile.TemporaryDirectory() as directory:
            trial(builder, workload, Path(directory))
