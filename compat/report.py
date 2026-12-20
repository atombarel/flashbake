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
    from upstream import PROJECTS

    e = html.escape
    platforms = sorted({r["platform"] for r in rows})
    groups = collections.defaultdict(dict)
    for row in rows:
        groups[row["name"]][row["platform"]] = row
    projects = sorted(
        n for n, items in groups.items() if next(iter(items.values()))["suite"] == "projects"
    )
    official = sorted(
        n for n, items in groups.items() if next(iter(items.values()))["suite"] == "official"
    )
    checks = sorted(set(groups) - set(projects) - set(official))

    def passed(name):
        return all(groups[name][p]["status"] == "pass" for p in platforms)

    def score(names):
        return f"{sum(map(passed, names))} / {len(names)}"

    title = f"Flashbake · {score(official)} official images · {score(projects)} projects · {score(checks)} checks · {revision[:10]}"
    summary = [
        f"## {title}",
        "",
        "Project | " + " | ".join(platforms),
        "--- | " + " | ".join(["---"] * len(platforms)),
    ]
    for n in official + projects + [n for n in checks if not passed(n)]:
        summary.append(n + " | " + " | ".join(groups[n][p]["status"] for p in platforms))
    summary.append("\nA project passes only when every tested platform passes.")
    base = "https://github.com/atombarel/flashbake"
    page = (Path(__file__).parent / "report.html").read_text()

    def entry(name):
        project = PROJECTS.get(name)
        label = e(name)
        details = ""
        if project:
            url = f"https://github.com/{project['repo']}"
            rev = project["ref"]
            label = e(project.get("label", project["repo"].split("/")[-1]))
            dockerfile = (Path(project.get("context", "")) / "Dockerfile").as_posix()
            source = f"{url}/tree/{rev}"
            recipe = (
                f"{url}/blob/{rev}/{dockerfile}"
                if project["original"]
                else f"{base}/blob/{revision}/compat/projects/{name}.Dockerfile"
            )
            kind = "Upstream Dockerfile" if project["original"] else "Flashbake recipe"
            details = f"""<p>{e(project["check"])}</p><p><a href="{source}">{e(project["repo"])} @ {e(rev[:10])}</a> · <a href="{recipe}">{kind}</a></p>"""
        status = ""
        for p in platforms:
            row = groups[name][p]
            state = e(row["status"])
            style = "ok" if state == "pass" else "bad"
            status += f'<span class="{style}">{state}</span>'
            details += f"<h4>{e(p)} · {state}</h4>"
            if seconds := row.get("seconds"):
                durations = " · ".join(
                    f"{key} {seconds[key]:.1f}s" for key in ("buildkit", "native") if key in seconds
                )
                details += f"<p>{durations}</p>"
            if row.get("files"):
                details += f"<p>{row['files']:,} filesystem entries checked in <code>{e(', '.join(row['paths']))}</code></p>"
            if row.get("sample"):
                details += f"<p>{row.get('changes', len(row['sample']))} changes · <code>{e(', '.join(row['sample']))}</code></p>"
            if row.get("error"):
                details += "<pre>" + e(row["error"]) + "</pre>"
        sub = e(project["stack"] if project else next(iter(groups[name].values()))["suite"])
        return f'<details data-case="{e(name)}" data-pass="{int(passed(name))}"><summary><strong>{label}<small>{sub}</small></strong>{status}</summary><section>{details}</section></details>'

    def table(names):
        header = (
            "<div class=columns><b>Project / test</b>"
            + "".join(f"<b>{e(p)}</b>" for p in platforms)
            + "</div>"
        )
        return header + "".join(entry(n) for n in sorted(names, key=lambda n: (passed(n), n)))

    data = {
        "REV": e(revision[:10]),
        "COMMIT": e(revision),
        "OFFICIAL": score(official),
        "IMAGES": table(official),
        "PROJECTS": score(projects),
        "CHECKS": score(checks),
        "ARCH": str(len(platforms)),
        "APPS": table(projects),
        "TESTS": table(checks),
    }
    for k, v in data.items():
        page = page.replace("{{" + k + "}}", v)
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
