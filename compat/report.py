"""Aggregate reports, including missing cases if a runner failed early."""

import argparse
import collections
import html
import json
import os
from pathlib import Path

from run import select


def aggregate(folder, selected, platforms):
    expected = {(p, c.name): c.suite for p in platforms for c in selected}
    found = {}
    for file in sorted(folder.rglob("results.jsonl")):
        for line in file.read_text().splitlines():
            row = json.loads(line)
            key = row["platform"], row["name"]
            if key not in expected or key in found or expected[key] != row["suite"]:
                raise ValueError(f"unexpected or duplicate result: {key}")
            found[key] = row
    return [
        found.get((p, name), {"platform": p, "name": name, "suite": suite, "status": "missing"})
        for (p, name), suite in expected.items()
    ]


def render(rows, revision):
    suites = collections.defaultdict(collections.Counter)
    problems = []
    for row in rows:
        suites[row["platform"], row["suite"]][row["status"]] += 1
        if row["status"] != "pass":
            problems.append(row)
    title = f"Flashbake · {len(rows) - len(problems)} / {len(rows)} passed · {revision[:10]}"
    header = ["Platform", "Suite", "Passed", "Diff", "Native error", "BuildKit error", "Missing"]
    values = [
        [
            p,
            suite,
            *[
                str(counts[s])
                for s in ("pass", "diff", "native-error", "buildkit-error", "missing")
            ],
        ]
        for (p, suite), counts in sorted(suites.items())
    ]
    summary = [f"## {title}", "", " | ".join(header), " | ".join(["---"] * len(header))]
    summary.extend(" | ".join(row) for row in values)
    summary += ["", "COPY counts generated variants. See the report artifact for per-case results."]
    summary.extend(f"- {r['platform']} · {r['name']} · {r['status']}" for r in problems[:20])

    def table(tag, cells):
        return "<tr>" + "".join(f"<{tag}>{html.escape(c)}</{tag}>" for c in cells) + "</tr>"

    page = """<!doctype html><meta charset=utf-8><meta name=viewport content="width=device-width,initial-scale=1">
<title>Flashbake compatibility</title><style>
body{font:16px/1.5 system-ui;max-width:980px;margin:4vw auto;padding:0 16px;color:#192838}
table{width:100%;border-collapse:collapse;text-align:right}td,th{padding:8px;border-bottom:1px solid #ddd}
td:nth-child(-n+2),th:nth-child(-n+2){text-align:left}td:nth-child(3){color:#087356;font-weight:bold}
div{overflow:auto}summary{cursor:pointer;padding:6px}pre{white-space:pre-wrap;overflow-wrap:anywhere}
.fail{color:#a53613}h1{font-size:clamp(20px,4vw,32px)}</style>"""
    page += f"<h1>{html.escape(title)}</h1><p>BuildKit vs native · COPY counts generated variants. Each architecture counts separately.</p>"
    page += (
        "<div><table>"
        + table("th", header)
        + "".join(table("td", v) for v in values)
        + "</table></div>"
    )
    page += "<h2>Case details</h2><p>Failures first · Times include export, inspection and smoke tests.</p>"
    for row in sorted(rows, key=lambda r: (r["status"] == "pass", r["name"])):
        label = " · ".join(row[key] for key in ("status", "name", "platform"))
        style = "" if row["status"] == "pass" else "fail"
        page += f'<details><summary class="{style}">{html.escape(label)}</summary><pre>'
        page += html.escape(json.dumps(row, indent=2)) + "</pre></details>"
    return page, "\n".join(summary) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("folder", type=Path)
    parser.add_argument("--out", type=Path, default=Path("target/compat-report"))
    parser.add_argument("--quick", action="store_true")
    parser.add_argument("--platform", action="append", required=True)
    parser.add_argument("--suite", default="all")
    parser.set_defaults(case=None, shard=0, shards=1)
    args = parser.parse_args()
    rows = aggregate(args.folder, select(args), args.platform)
    page, summary = render(rows, os.getenv("GITHUB_SHA", "local"))
    args.out.mkdir(exist_ok=True, parents=True)
    (args.out / "index.html").write_text(page)
    (args.out / "results.json").write_text(json.dumps(rows, indent=2))
    print(summary)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            out.write(summary)
    raise SystemExit(int(any(r["status"] != "pass" for r in rows)))
