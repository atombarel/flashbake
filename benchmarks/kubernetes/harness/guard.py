import json
import pathlib
import subprocess as sp
import time

from settings import context, namespace


def k(*args):
    return sp.check_output(
        ["kubectl", "--context", context, "--request-timeout=12s", *args], text=True
    )


def pods():
    rows = k(
        "get",
        "pods",
        "-A",
        "-o",
        "custom-columns=UID:.metadata.uid,NS:.metadata.namespace,NAME:.metadata.name,R:.status.containerStatuses[*].restartCount,I:.status.initContainerStatuses[*].restartCount,REASON:.status.reason,W:.status.containerStatuses[*].state.waiting.reason",
        "--no-headers",
    )
    return {v[0]: v[1:] for l in rows.splitlines() if (v := l.split())}


def volumes():
    result = k(
        "get",
        "volumes.longhorn.io",
        "-A",
        "-o",
        'jsonpath={range .items[*]}{.metadata.name}{"|"}{.status.robustness}{"|"}{.status.lastDegradedAt}{"\\n"}{end}',
    )
    return {a: (b, c) for a, b, c in (l.split("|") for l in result.splitlines())}


def total(v):
    return sum(int(x) for x in v.split(",") if x.isdigit())


prev = pods()
skip = {
    u
    for u, (ns, n, r, i, s, w) in prev.items()
    if "CrashLoopBackOff" in w or total(r) + total(i) >= 3
}
vol = volumes()
print("baseline", len(prev), "excluded", len(skip), "volumes", len(vol), flush=True)
high = 0
while not pathlib.Path("done").exists():
    try:
        now = pods()
        for uid, (ns, n, r, i, s, w) in now.items():
            if uid in skip or uid not in prev or ns == namespace:
                continue
            old = prev[uid]
            if (
                total(r) > total(old[2])
                or total(i) > total(old[3])
                or (s == "Evicted" and old[4] != s)
            ):
                raise RuntimeError(
                    "restart/eviction " + repr(old) + " -> " + repr(now[uid])
                )
        prev.update(now)
        for v, state in volumes().items():
            if state[0] in ("degraded", "faulted") and state != vol.get(v):
                raise RuntimeError(
                    "Longhorn " + v + " " + repr(vol.get(v)) + " -> " + repr(state)
                )
            vol[v] = state
        usage = k("top", "node", "--no-headers").split()
        conditions = {
            c["type"]: c["status"]
            for c in json.loads(k("get", "nodes", "-o", "json"))["items"][0]["status"][
                "conditions"
            ]
        }
        start = time.monotonic()
        ready = k("get", "--raw=/readyz?verbose")
        elapsed = time.monotonic() - start
        print(time.strftime("%T"), usage, conditions, round(elapsed, 3), flush=True)
        high = high + 1 if len(usage) >= 5 and int(usage[4][:-1]) >= 85 else 0
        if (
            conditions.get("Ready") != "True"
            or any(
                conditions.get(x) != "False" for x in ("DiskPressure", "MemoryPressure")
            )
            or high >= 2
        ):
            raise RuntimeError("node pressure or node not Ready")
        if (
            elapsed > 3
            or "[+]etcd ok" not in ready
            or "readyz check passed" not in ready
        ):
            raise RuntimeError("API or etcd readiness " + str(elapsed))
    except Exception as e:
        print("STOP", e, flush=True)
        pathlib.Path("STOP").write_text(str(e))
        if (
            pathlib.Path("owner").exists()
            and k("get", "ns", namespace, "-o", "jsonpath={.metadata.uid}")
            == pathlib.Path("owner").read_text().strip()
        ):
            print(k("delete", "namespace", namespace, "--wait=false"), flush=True)
        break
    time.sleep(10)
