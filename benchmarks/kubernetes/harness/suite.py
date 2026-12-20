import json
import pathlib
import sys

from common import host
from runner import run, seed
from settings import cpu_limit


def verify(row):
    key = row["image"].split("/", 1)[1]
    out = seed(f"/data/tools/verify {host} {key}")
    a, b, c = out.splitlines()[0].split()
    rec = dict(
        image=row["image"],
        bytes=int(a),
        paths=int(b),
        digest=c,
        config=json.loads(out.splitlines()[1]),
    )
    with open("verified.jsonl", "a") as f:
        f.write(json.dumps(rec) + "\n")


def rows(name):
    return (
        [json.loads(l) for l in pathlib.Path(name).read_text().splitlines()]
        if pathlib.Path(name).exists()
        else []
    )


def suite():
    if any(c not in "ABCDEF" for c in sys.argv[1]) or not set(
        sys.argv[2].split(",")
    ).issubset({"dind", "bk", "link", "fb", "fbc", "k", "kc"}):
        raise SystemExit("expected workloads ABCDEF and comma-separated engine keys")
    done = {(r["case"], r["engine"], r["rep"], r["phase"]) for r in rows("jobs.jsonl")}
    verified = {r["image"] for r in rows("verified.jsonl")}
    for case in sys.argv[1]:
        for rep in range(5 if cpu_limit else 3):
            for engine in sys.argv[2].split(","):
                for phase in ("cold", "app", "repeat", "deps"):
                    if (case, engine, rep, phase) not in done:
                        run(engine, case, rep, phase)
                for row in rows("jobs.jsonl"):
                    if row["image"] not in verified:
                        verify(row)
                        verified.add(row["image"])
                print(
                    "verified",
                    case,
                    engine,
                    rep,
                    seed("df -h /data | tail -1"),
                    flush=True,
                )


if __name__ == "__main__":
    suite()
