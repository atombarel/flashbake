import concurrent.futures
import json
import pathlib
import re
import shlex
import statistics
import subprocess as sp
import threading
import time

from common import create, host, k
from runner import seed
from settings import context, device, namespace


def bench(engine, phase, rep, other=False, barrier=None):
    # Prepare the second workspace independently, outside the timed interval.
    case = "A"
    name = "neighbor" if other else "job"
    repo = f"{host}/{'lane2' if other else 'cal'}/{engine}-{rep}"
    dest = repo + ":" + phase
    ref = repo + ":cache"
    mounts = {"/data": "work", "/tmp": "work/state/tmp", "/flashbake": "work/state/fb"}
    env = {
        "DEVICE": pathlib.Path("device2").read_text().strip() if other else device(),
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
        assert case in "AF"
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
        raise ValueError(engine)
    if engine in ("bk", "link", "dind"):
        env["SCOPED"] = "1"
    start = time.monotonic()
    if other:
        mounts = {
            a: b.replace("work/state", f"work/instance{rep}") for a, b in mounts.items()
        }
    lane_pod(
        name,
        image,
        ["/data/tools/busybox", "sleep", "3600"],
        mounts,
        engine in ("bk", "link", "dind"),
        env,
    )
    try:
        k("wait", "pod/" + name, "--for=condition=Ready", "--timeout=65s")
        podsec = time.monotonic() - start
        script = (
            f"cd /data/{case}; /data/tools/busybox touch /flashbake/.pod-root; "
            + "/data/tools/measure "
            + shlex.quote(startup)
            + "; /data/tools/measure "
            + shlex.quote(command)
        )
        if other:
            k("exec", name, "--", "sh", "-ec", "cd /data/A; /data/tools/measure evict")
        if barrier:
            barrier.wait(timeout=120)
        t = time.monotonic()
        proc = sp.run(
            [
                "kubectl",
                "--context",
                context,
                "-n",
                namespace,
                "exec",
                name,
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
        log = proc.stdout
        pathlib.Path(f"cal-{name}-{engine}-{rep}-{phase}.log").write_text(log)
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
        return dict(
            engine=engine,
            phase=phase,
            rep=rep,
            lane=name,
            seconds=float(sec),
            neighbor=("dind cold" if barrier and not other else None),
            usage_usec=int(usage),
            daemon=daemon,
            startup=podsec,
            setup_rpc=wall - float(sec),
            rx=int(rx),
            tx=int(tx),
            writes=int(w),
            peak=int(peak),
            image=dest,
            begin=t,
            end=time.monotonic(),
        )
    finally:
        k("delete", "pod/" + name, "--grace-period=1", "--wait=true")


def lane_pod(name, image, cmd, mounts, priv=False, env=None):
    c = dict(
        image=image,
        name=name,
        env=[dict(name=a, value=b) for a, b in (env or {}).items()],
        resources=dict(
            requests={
                "memory": "256Mi",
                "cpu": ("50m" if name in ("registry", "seed") else "500m"),
                "ephemeral-storage": "32Mi",
            },
            limits={"memory": "8Gi", "ephemeral-storage": "128Mi"},
        ),
        securityContext=dict(privileged=True)
        if priv
        else dict(seccompProfile=dict(type="RuntimeDefault")),
        volumeMounts=[
            dict(name="data", mountPath=a, subPath=b) for a, b in mounts.items()
        ],
    )
    if cmd:
        c["command"] = cmd
    create(
        "Pod",
        name,
        dict(
            restartPolicy="Never",
            automountServiceAccountToken=False,
            containers=[c],
            volumes=[
                dict(
                    name="data",
                    persistentVolumeClaim=dict(
                        claimName=("second" if name == "neighbor" else "bench")
                    ),
                )
            ],
        ),
    )


if __name__ == "__main__":
    solo = [json.loads(l) for l in open("jobs.jsonl")]
    for rep, (engine, phase) in enumerate(
        [("dind", "cold"), ("bk", "app"), ("fb", "app"), ("fbc", "repeat")]
    ):
        for prime in {"bk": ["cold"], "fbc": ["cold", "app"]}.get(engine, []):
            seed(
                f"sh /data/tools/fixture.sh {host} A {prime}; rm -rf /data/state; mkdir /data/state; cd /data/A; /data/tools/measure evict"
            )
            with open("calibration-primes.jsonl", "a") as f:
                print(json.dumps(bench(engine, prime, rep)), file=f)
        seed(
            f"sh /data/tools/fixture.sh {host} A {phase}; rm -rf /data/state; mkdir /data/state; cd /data/A; /data/tools/measure evict"
        )
        barrier = threading.Barrier(2)
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            n = pool.submit(bench, "dind", "cold", rep, True, barrier)
            row = bench(engine, phase, rep, False, barrier)
            neighbor = n.result()
        row["other"] = neighbor
        row["solo"] = statistics.median(
            r["seconds"]
            for r in solo
            if r["engine"] == engine and r["phase"] == phase and r["case"] == "A"
        )
        row["change"] = row["seconds"] / row["solo"] - 1
        print(row, flush=True)
        with open("cal.jsonl", "a") as f:
            f.write(json.dumps(row) + "\n")
