#!/usr/bin/env python3
"""Measure the Docker shim against a local test socket and an existing Alpine image."""

import argparse
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import tempfile
import time
import uuid
from pathlib import Path


def measure(options, work):
    bins = {"baseline": options.baseline.resolve(), "candidate": options.candidate.resolve()}
    tags = {key: f"flashbake-perf-{uuid.uuid4().hex}:{key}" for key in bins}
    env = {k: v for k, v in os.environ.items() if not k.startswith(("FLASHBAKE_", "DOCKER_"))}
    env.update(DOCKER_HOST="unix://" + str(options.socket.absolute()), FLASHBAKE_ENGINE="native",
               FLASHBAKE_OFFLINE="1")

    def docker(*args):
        return subprocess.check_output(["docker", *args], env=env, text=True, timeout=60).strip()

    result = {
        "environment": {
            "platform": platform.platform(),
            "engine": docker("version", "--format", "{{.Server.Version}}"),
            "base": docker("image", "inspect", "--format", "{{.Id}}", "alpine:latest"),
            "samples": options.runs,
            "script_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
            "binary_sha256": {k: hashlib.sha256(p.read_bytes()).hexdigest() for k, p in bins.items()},
        },
        "cases": {},
    }
    context = work / "context"
    context.mkdir()
    (context / "Dockerfile").write_text('FROM alpine:latest\nCOPY data /data\nCMD ["cat", "/data"]\n')
    (context / "data").write_text("payload\n")
    for key, path in bins.items():
        (work / key).mkdir()
        (work / key / "docker").symlink_to(path)
    try:
        for name in ("fresh", "warm"):
            times = {key: [] for key in bins}
            ids = {}
            for i in range(options.runs + 1):
                order = list(bins)
                if i % 2:
                    order.reverse()
                for key in order:
                    cache = work / key / "store"
                    if name == "fresh" and cache.exists():
                        shutil.rmtree(cache)
                    cmd = [work / key / "docker", "build", "--network=none", "-q",
                           "-t", tags[key], context]
                    current = dict(env, FLASHBAKE_CACHE=str(cache))
                    # A timed wait can add polling delays to fast builds.
                    start = time.perf_counter_ns()
                    image_id = subprocess.check_output(cmd, env=current)
                    ms = (time.perf_counter_ns() - start) / 1e6
                    image_id = image_id.decode().strip()
                    if i:
                        times[key].append(round(ms, 3))
                    if ids.setdefault(key, image_id) != image_id:
                        raise RuntimeError(f"Image ID changed for {key}")
            layers = set()
            for key, tag in tags.items():
                image, = json.loads(docker("image", "inspect", tag))
                if image["Id"] != ids[key]:
                    raise RuntimeError(f"Unexpected daemon ID for {key}")
                layers.add(tuple(image["RootFS"]["Layers"]))
                if docker("run", "--rm", "--network=none", "--pull=never", tag) != "payload":
                    raise RuntimeError(f"Unexpected command output for {key}")
            if len(layers) != 1:
                raise RuntimeError("The two builds produced different uncompressed layers")
            medians = {k: round(statistics.median(v), 3) for k, v in times.items()}
            result["cases"][name] = {
                "diff_ids": layers.pop(), "median_ms": medians, "samples_ms": times,
            }
            print(name, medians, flush=True)
    finally:
        subprocess.run(["docker", "image", "rm", *tags.values()], env=env,
                       stdout=subprocess.DEVNULL, timeout=60)
    options.output.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--socket", type=Path, default=Path("/var/run/docker.sock"))
    parser.add_argument("--runs", type=int, default=15)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.runs < 1 or not args.socket.is_socket():
        parser.error("Provide a local Docker socket and a positive sample count")
    with tempfile.TemporaryDirectory() as tmp:
        measure(args, Path(tmp))
