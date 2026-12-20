#!/usr/bin/env python3
"""Fresh Linux jobs, private registry, actual pushes. See benchmarks/copy-only."""
import argparse
import datetime
import json
from pathlib import Path
import subprocess as sp
import time
import uuid

parser = argparse.ArgumentParser()
parser.add_argument("registry")
parser.add_argument("context_volume")
parser.add_argument("logs", type=Path)
parser.add_argument("engines", nargs="+", choices=["dind", "buildkit", "flashbake"])
parser.add_argument("--cold-files", action="store_true",
                    help="Evict just the fixture file pages before each build")
parser.add_argument("--device", help="Docker host block device to throttle")
parser.add_argument("--image", default="fb-copy:test")
parser.add_argument("--base", default="base/ubuntu-node:v1")
args = parser.parse_args()
args.logs.mkdir(parents=True, exist_ok=True)
host = args.registry
volume = args.context_volume
# Read from the job's network namespace. /proc/1/io includes children
# already reaped by the shell, including dirty pages pending writeback.
counters = """
echo FB_COUNTERS
cat /sys/fs/cgroup/io.stat
cat /proc/net/dev
cat /proc/1/io
cat /sys/fs/cgroup/io.max
"""


def docker(*cmd):
    result = sp.run(["docker", *cmd], stdout=sp.PIPE, stderr=sp.STDOUT,
                    text=True, errors="replace", timeout=1200)
    if result.returncode:
        raise RuntimeError(result.stdout[-3000:])
    return result.stdout.strip()


def stats(log):
    lines = log.split("FB_COUNTERS")[-1].splitlines()
    out = dict(rx=0, tx=0, rbytes=0, wbytes=0, rios=0, wios=0, write_bytes=0)
    for line in lines:
        if "rbytes=" in line:
            for field in line.split()[1:]:
                key, value = field.split("=")
                if key in out:
                    out[key] += int(value)
        if "eth0:" in line:
            fields = line.split(":")[1].split()
            out["rx"], out["tx"] = int(fields[0]), int(fields[8])
        if line.startswith("write_bytes:"):
            out["write_bytes"] = int(line.split()[1])
    return out


def job(engine, phase, repo):
    name = "fb-job-" + uuid.uuid4().hex[:10]
    service = name + "-daemon"
    dest = f"{host}/{repo}:result"
    ref = f"type=registry,ref={host}/{repo}:cache"
    cache = [] if phase == "cold" else ["--cache-from", ref]
    cache += ["--cache-to", ref + ",mode=max"]
    limits = []
    if args.device:
        for direction in ["read", "write"]:
            limits += [f"--device-{direction}-iops", args.device + ":3000",
                       f"--device-{direction}-bps", args.device + ":125000000"]
    create = ["create", "--name", name, *limits, "-v", f"{volume}:/workspace:ro", "-w", "/workspace"]
    daemon = engine != "flashbake"
    setup = time.monotonic()
    try:
        if daemon:
            addr = "unix:///ipc/docker.sock"
            ipc = ["-v", f"{name}:/ipc"]
            docker("run", "-d", "--privileged", "--name", service, *ipc, *limits,
                   "--entrypoint", "dockerd", "docker:dind", "--host=" + addr,
                   "--insecure-registry=" + host, "--feature=containerd-snapshotter=true")
            for attempt in range(100):
                try:
                    docker("exec", service, "docker", "-H", addr, "info")
                    break
                except RuntimeError:
                    if attempt == 99:
                        raise RuntimeError(docker("logs", service))
                    time.sleep(.15)
            create += [*ipc, "-e", "DOCKER_HOST=" + addr, "--entrypoint", "sh", "docker:dind"]
            if engine == "dind":
                command = ["docker", "build", "--progress=plain", "-t", dest, "."]
            else:
                command = ["docker", "buildx", "build", "--progress=plain", "--push",
                           "--provenance=false", *cache, "-t", dest, "."]
        else:
            create += ["-e", "FLASHBAKE_INSECURE_REGISTRIES=" + host,
                       "-e", "FLASHBAKE_TIMINGS=1", "-e", "FLASHBAKE_POD_CACHE_WRITE=1",
                       "--entrypoint", "sh", args.image]
            command = ["flashbake", "build", "--push", *cache, "-t", dest, "."]
        script = '"$@"\n'
        if engine == "dind":
            script += 'docker push "$TARGET"\n'
            create[3:3] = ["-e", "TARGET=" + dest]
        docker(*create, "-ec", script + counters, "job", *command)
        setup = time.monotonic() - setup
        start = time.monotonic()
        output = docker("start", "-a", name)
        attached = time.monotonic() - start
        state = json.loads(docker("inspect", "-f", "{{json .State}}", name))
        begin, end = [datetime.datetime.fromisoformat(state[k].replace("Z", "+00:00"))
                      for k in ("StartedAt", "FinishedAt")]
        assert state["ExitCode"] == 0 and "FB_COUNTERS" in output
        counts = stats(output)
        if daemon:
            extra = docker("exec", service, "sh", "-ec", counters)
            output += "\n" + extra
            for key, value in stats(extra).items():
                counts[key] += value
        (args.logs / f"{engine}-{phase}.log").write_text(output)
        if args.device:
            assert "riops=3000" in output and "wbps=125000000" in output
        row = dict(engine=engine, phase=phase, device=args.device,
                   image=dest, cold_files=args.cold_files, process=(end-begin).total_seconds(),
                   attached=round(attached, 3), setup=round(setup, 3), **counts)
    finally:
        start = time.monotonic()
        sp.run(["docker", "rm", "-fv", name, service], capture_output=True)
        if daemon:
            sp.run(["docker", "volume", "rm", name], capture_output=True)
    row["teardown"] = round(time.monotonic()-start, 3)
    print(json.dumps(row), flush=True)


for engine in args.engines:
    repo = "bench/" + engine + "-" + uuid.uuid4().hex[:10]
    for phase in ["cold", "app", "repeat", "dependencies"]:
        # This volume must be a dedicated fixture, not a user's working tree.
        docker("run", "--rm", "-v", f"{volume}:/work", "-w", "/work", "alpine", "sh", "-ec",
               f"""cat >Dockerfile <<'EOF'
FROM {host}/{args.base}
COPY node_modules ./node_modules
COPY . .
ENV NODE_ENV=production
LABEL job=copy-only
USER 10001:10001
EOF
echo 'console.log(require("express/package.json").version,process.getuid(),"{'v1' if phase == 'cold' else 'v2'}")' >server.js
echo "{'v2' if phase == 'dependencies' else 'v1'}" >node_modules/bench-version
""")
        if args.cold_files:
            docker("run", "--rm", "-v", f"{volume}:/work:ro", "rust:1-bookworm",
                   "python3", "-c", """
import os, stat
for root, _, files in os.walk('/work'):
    for name in files:
        path = os.path.join(root, name)
        if stat.S_ISREG(os.lstat(path).st_mode):
            with open(path, 'rb') as f:
                os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
""")
        job(engine, phase, repo)
