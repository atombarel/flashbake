"""Recompute the published statistics from the anonymized per-build rows."""

import json
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parent
WORKLOADS = dict(
    zip(
        "ABCDEF",
        (
            "node-copy",
            "node-npm",
            "go-distroless",
            "python-pip",
            "debian-apt",
            "static-site",
        ),
    )
)
ENGINES = {
    "dind": "Docker-in-Docker",
    "k": "Kaniko",
    "fb": "Flashbake",
    "bk": "BuildKit + registry cache",
    "link": "BuildKit + registry cache + COPY --link",
    "kc": "Kaniko + registry cache",
    "fbc": "Flashbake + registry cache",
}
PHASES = ("cold", "app", "repeat", "deps")
METRICS = dict(
    seconds="seconds",
    bytes_written="writes",
    bytes_received="rx",
    bytes_sent="tx",
    peak_memory_bytes="peak",
    image_size_bytes="bytes",
    cpu_usec="usage_usec",
    pod_start_seconds="startup",
    daemon_start_seconds="daemon",
)


def read(path):
    return [json.loads(line) for line in Path(path).read_text().splitlines()]


def stats(values):
    if not values:
        return None
    return dict(median=median(values), min=min(values), max=max(values))


def summarize(jobs, verified):
    index = {v["image"]: v for v in verified}
    assert len(index) == len(verified)
    groups = {}
    seen = set()
    for r in jobs:
        case, engine, phase = r["case"], r["engine"], r["phase"]
        key = (case, engine, phase, r["rep"])
        assert key not in seen and engine in ENGINES and phase in PHASES
        seen.add(key)
        v = index.pop(r["image"])
        assert v["paths"] > 0 and v["bytes"] > 0
        groups.setdefault((case, engine, phase), []).append({**r, "bytes": v["bytes"]})
    assert not index
    result = {}
    for (case, engine, phase), rows in sorted(groups.items()):
        cell = {"n": len(rows)}
        for label, key in METRICS.items():
            values = [r[key] for r in rows if key in r]
            assert len(values) in (0, len(rows))
            cell[label] = stats(values)
        result.setdefault(WORKLOADS[case], {}).setdefault(engine, {})[phase] = cell
    return result


def reference():
    doc = json.loads((ROOT / "environment.json").read_text())
    doc.update(
        workloads=WORKLOADS,
        engines=ENGINES,
        phases=dict(
            zip(PHASES, ["Cold", "Source changed", "Unchanged", "Dependencies changed"])
        ),
    )
    for series, n in [("reference", 3), ("cpu4", 5)]:
        jobs = read(ROOT / f"raw/{series}-jobs.jsonl")
        verified = read(ROOT / f"raw/{series}-verified.jsonl")
        if series == "cpu4":
            # Only the packaging workload finished before the change of CPU policy.
            jobs = [r for r in jobs if r["case"] == "A"]
        doc[series] = summarize(jobs, verified)
        expected = WORKLOADS if series == "reference" else "A"
        assert set(doc[series]) == {WORKLOADS[c] for c in expected}
        for c in expected:
            engines = doc[series][WORKLOADS[c]]
            assert set(engines) == (
                set(ENGINES) - ({"link"} if c != "A" else set())
                if n == 3
                else {"dind", "bk", "fb", "fbc"}
            )
            for phases in engines.values():
                assert set(phases) == set(PHASES) and all(
                    phase["n"] == n for phase in phases.values()
                )
    doc["calibration"] = read(ROOT / "raw/calibration.jsonl")
    (ROOT / "results.json").write_text(
        json.dumps(doc, indent=2, ensure_ascii=False) + "\n"
    )


if __name__ == "__main__":
    import sys

    if len(sys.argv) == 3:
        print(json.dumps(summarize(read(sys.argv[1]), read(sys.argv[2])), indent=2))
    elif len(sys.argv) == 1:
        reference()
    else:
        raise SystemExit("summarize.py [jobs.jsonl verified.jsonl]")
