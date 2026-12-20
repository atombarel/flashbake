import json
import pathlib
import re
import shlex
import subprocess as sp
import time

from common import host, k, pod
from disks import disk
from settings import context, cpu_limit, device, namespace


def seed(s):
    return k("exec", "seed", "--", "sh", "-ec", s)


def run(engine, case, rep, phase):
    if engine == "link" and case != "A":
        raise ValueError("COPY --link variant only applies to packaging")
    name = "job"
    repo = f"{host}/jobs/{case.lower()}-{engine}-{rep}"
    if engine in ("bk", "link"):
        repo += "-scoped"
    dest = repo + ":" + phase
    ref = repo + ":cache"
    seed(
        f"sh /data/tools/fixture.sh {host} {case} {phase}; rm -rf /data/state; mkdir /data/state; if [ {case} = E ]; then mkdir -m 1777 /data/state/tmp; fi; cd /data/{case}; /data/tools/measure evict"
    )
    if engine == "link":
        seed("sed -i 's/^COPY /COPY --link /' /data/A/Dockerfile")

    mounts = {"/data": "work", "/tmp": "work/state/tmp", "/flashbake": "work/state/fb"}
    env = {
        "BENCH_CPU_LIMIT": cpu_limit,
        "DEVICE": device(),
        "HOME": "/tmp",
        "TMPDIR": "/tmp",
    }
    startup = "true"
    if engine == "dind":
        image = "docker:29.10.2-dind@sha256:2e5afaf0dca61bfd7da2939d4d446772b9fdcd2f9da0d18a4613d4a454dfb30c"
        mounts.update(
            {
                "/var/lib/docker": "work/state/docker",
                "/var/lib/containerd": "work/state/containerd",
            }
        )
        startup = f"dockerd --host=unix:///var/run/docker.sock --insecure-registry={host} >/tmp/daemon.log 2>&1 & while ! docker info >/dev/null 2>&1; do sleep 0.1; done"
        command = f"docker build -t {dest} . && docker push {dest}"
    elif engine in ("bk", "link"):
        image = "moby/buildkit:v0.35.2@sha256:806a47f64ca083ba5729962932a9a5221cce2caf09948e20e671161835091f0c"
        mounts["/var/lib/buildkit"] = "work/state/buildkit"
        startup = f"""printf '[registry."{host}"]\\n  http = true\\n' >/tmp/config.toml
buildkitd --config /tmp/config.toml >/tmp/daemon.log 2>&1 & while ! buildctl debug workers >/dev/null 2>&1;do sleep 0.1;done"""
        command = f"buildctl build --frontend dockerfile.v0 --local context=. --local dockerfile=. --output type=image,name={dest},push=true --export-cache type=registry,ref={ref},mode=max"
        if phase != "cold":
            command += f" --import-cache type=registry,ref={ref}"
    elif engine.startswith("fb"):
        if case not in "AF":
            env["FLASHBAKE_RUNTIME"] = "pod"
        image = "busybox:musl"
        env.update(
            SSL_CERT_FILE="/data/tools/ca.pem",
            FLASHBAKE_CACHE="/flashbake/store",
            FLASHBAKE_INSECURE_REGISTRIES=host,
            FLASHBAKE_POD_CACHE_WRITE="1",
            PATH="/data/tools/bin:/bin:/usr/bin",
        )
        command = f"/data/tools/flashbake build --push -t {dest} ."
        if engine == "fbc":
            command += f" --cache-to type=registry,ref={ref},mode=max"
            if phase != "cold":
                command += f" --cache-from type=registry,ref={ref}"
    else:
        assert engine in ("k", "kc")
        image = "busybox:musl"
        env.update(PATH="/data/tools/bin:/kaniko:/bin:/usr/bin", HOME="/kaniko")
        mounts["/kaniko"] = "work/state/kaniko"
        command = f"/kaniko/executor --insecure --insecure-pull --destination={dest} --context=dir:///data/{case} --dockerfile=/data/{case}/Dockerfile"
        if engine == "kc":
            command += f" --cache=true --cache-repo={repo}/cache --snapshot-mode=full"
    if engine in ("bk", "link", "dind"):
        env["SCOPED"] = "1"
    start = time.monotonic()
    pod(
        name,
        image,
        ["/data/tools/busybox", "sleep", "3600"],
        mounts,
        engine in ("bk", "link", "dind"),
        env,
    )
    try:
        k("wait", "pod/job", "--for=condition=Ready", "--timeout=65s")
        podsec = time.monotonic() - start
        script = (
            f"cd /data/{case}; /data/tools/busybox touch /flashbake/.pod-root; "
            + "/data/tools/measure "
            + shlex.quote(startup)
            + "; /data/tools/measure "
            + shlex.quote(command)
        )
        if engine in ("k", "kc"):
            setup = "cp /data/tools/executor /kaniko/executor"
            k("exec", "job", "--", "/bin/sh", "-ec", setup)
        probe = engine in ("k", "fb") and case in "ABC" and phase == "cold" and rep == 0
        if probe:
            disk(engine + case + " before")
        t = time.monotonic()
        proc = sp.run(
            [
                "kubectl",
                "--context",
                context,
                "-n",
                namespace,
                "exec",
                "job",
                "--",
                *(
                    ["/data/tools/scope", script]
                    if engine in ("bk", "link", "dind")
                    else ["/data/tools/bin/sh", "-ec", script]
                ),
            ],
            stdout=sp.PIPE,
            stderr=sp.STDOUT,
            text=True,
            timeout=420,
        )
        wall = time.monotonic() - t
        if probe:
            for _ in range(6):
                roots = disk(engine + case + " after")
                if roots and roots[0].get("usedBytes", 0) > 100000000:
                    break
                time.sleep(3)
        log = proc.stdout
        pathlib.Path(f"{case}-{engine}-{rep}-{phase}.log").write_text(log)
        if proc.returncode:
            raise RuntimeError(log[-1200:])
        daemon = (
            float(re.findall("MEASURE (.*)", log)[0].split()[0])
            if engine in ("dind", "bk", "link")
            else 0
        )
        sec, rx, tx, w, peak, usage, _nr, _throttle, _periods = re.findall(
            "MEASURE (.*)", log
        )[-1].split()
        row = dict(
            daemon=daemon,
            usage_usec=int(usage),
            engine=engine,
            case=case,
            rep=rep,
            phase=phase,
            seconds=float(sec),
            rx=int(rx),
            tx=int(tx),
            writes=int(w),
            peak=int(peak),
            startup=podsec,
            setup_rpc=wall - float(sec),
            image=dest,
        )
        print(row, flush=True)
        with open("jobs.jsonl", "a") as f:
            f.write(json.dumps(row) + "\n")
    finally:
        k("delete", "pod/job", "--grace-period=1", "--wait=true", "--timeout=70s")
