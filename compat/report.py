"""Aggregate reports, including missing cases if a runner failed early."""

import argparse
import collections
import datetime
import html
import json
import os
from pathlib import Path

from run import blocking, dispatch_cases, select

# Keep in step with the BuildKit image pinned in .github/workflows/compatibility.yml.
BUILDKIT = "0.33.1"


def aggregate(folder, selected, platforms, runtime=None):
    expected = {(p, c.name): c.suite for p in platforms for c in selected}
    found = {}
    for file in sorted(folder.rglob("results.jsonl")):
        for line in file.read_text().splitlines():
            row = json.loads(line)
            if runtime and row.get("builder", "crun") != runtime:
                continue
            key = row["platform"], row["name"]
            if key not in expected or key in found or expected[key] != row["suite"]:
                raise ValueError(f"unexpected or duplicate result: {key}")
            found[key] = row
    return [
        found.get((p, name), {"platform": p, "name": name, "suite": suite, "status": "missing"})
        for (p, name), suite in expected.items()
    ]


def render(rows, revision, runtime=None):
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

    layer_diffs = {
        name
        for name, items in groups.items()
        if any(r.get("layer_check", {}).get("differences") for r in items.values())
    }

    def score(names):
        return f"{sum(map(passed, names))} / {len(names)}"

    title = f"Flashbake {runtime or ''} · {score(official)} official images · {score(projects)} projects · {score(checks)} checks · {revision[:10]}"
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

    def duration(value):
        if value < 60:
            return f"{value:.1f}s"
        return f"{int(value // 60)}m {int(value % 60):02d}s"

    def ratio(name):
        """Mean BuildKit ÷ native time over platforms that recorded both."""
        values = [
            s["buildkit"] / s["native"]
            for r in groups[name].values()
            if (s := r.get("seconds")) and s.get("buildkit") and s.get("native")
        ]
        return sum(values) / len(values) if values else None

    def status(state):
        style = "ok" if state == "pass" else "bad"
        return f'<span class="st {style}">{e(state)}</span>'

    def cell(row):
        seconds = row.get("seconds") or {}
        time = ""
        if seconds.get("native"):
            time = f'<span class="t">{duration(seconds["native"])}'
            if seconds.get("buildkit"):
                time += f" <i>/ {duration(seconds['buildkit'])}</i>"
            time += "</span>"
        arch = e(row["platform"].split("/")[-1])
        return f'<span class="arch"><em>{arch}</em>{status(row["status"])}{time}</span>'

    def entry(name):
        project = PROJECTS.get(name)
        first = next(iter(groups[name].values()))
        label = e(name)
        search = [name, first["suite"]]
        body = ""
        if project:
            url = f"https://github.com/{project['repo']}"
            rev = project["ref"]
            label = e(project.get("label", project["repo"].split("/")[-1]))
            search += [project.get("label", ""), project["repo"], project["stack"]]
            dockerfile = (Path(project.get("context", "")) / "Dockerfile").as_posix()
            source = f"{url}/tree/{rev}"
            recipe = (
                f"{url}/blob/{rev}/{dockerfile}"
                if project["original"]
                else f"{base}/blob/{revision}/compat/projects/{name}.Dockerfile"
            )
            kind = "Upstream Dockerfile" if project["original"] else "Flashbake recipe"
            body = (
                f'<p class="check">{e(project["check"])}</p>'
                f'<p class="links"><a href="{source}">{e(project["repo"])}@{e(rev[:10])}</a>'
                f'<a href="{recipe}">{kind}</a></p>'
            )
        blocks = ""
        for p in platforms:
            row = groups[name][p]
            facts = [("Status", status(row["status"]))]
            seconds = row.get("seconds") or {}
            for key, title in (("native", "Native"), ("buildkit", "BuildKit")):
                if seconds.get(key):
                    facts.append((title, duration(seconds[key])))
            if row.get("known_variance"):
                facts.append(("CI verdict", "Warning · runtime passed, binary equality unverified"))
            if audit := row.get("layer_check"):
                facts.append(
                    (
                        "Additional paths",
                        f"{audit['entries']:,} checked outside scope · {audit['common_layers']} shared layers skipped",
                    )
                )
                facts.append(("Additional differences", str(audit["differences"])))
                for kind, group in audit["groups"].items():
                    search.extend([kind, *group["examples"]])
                    facts.append(
                        (
                            e(kind),
                            str(group["count"])
                            + " · "
                            + " ".join(f"<code>{e(x)}</code>" for x in group["examples"]),
                        )
                    )
            if "runtime" in row:
                facts.append(
                    (
                        "Runtime probe",
                        ("passed" if "files" in row else "unverified")
                        if row["runtime"]
                        else "not applicable",
                    )
                )
            if row.get("files"):
                facts.append(("Entries compared", f"{row['files']:,}"))
            if row.get("paths"):
                facts.append(("Scope", " ".join(f"<code>{e(x)}</code>" for x in row["paths"])))
            if "changes" in row or row.get("sample"):
                facts.append(("Differences", str(row.get("changes", len(row.get("sample", []))))))
            if row.get("sample"):
                facts.append(("Sample", " ".join(f"<code>{e(x)}</code>" for x in row["sample"])))
            if row["status"] == "missing":
                facts.append(("Note", "No result recorded. The runner stopped before this case."))
            block = f"<h4>{e(p)}</h4><dl>"
            block += "".join(f"<dt>{k}</dt><dd>{v}</dd>" for k, v in facts) + "</dl>"
            if row.get("error"):
                block += "<pre>" + e(row["error"]) + "</pre>"
            blocks += f"<div>{block}</div>"
        body += f'<div class="plats">{blocks}</div>'
        sub = e(project["stack"] if project else first["suite"])
        speed = ratio(name)
        if speed:
            data = f' data-speed="{speed:.3f}"'
            speed_cell = f'<span class="x" title="BuildKit time ÷ native time">{speed:.1f}×</span>'
        else:
            data, speed_cell = "", '<span class="x">–</span>'
        native = [
            r["seconds"]["native"]
            for r in groups[name].values()
            if r.get("seconds", {}).get("native")
        ]
        if native:
            data += f' data-time="{max(native):.2f}"'
        cells = "".join(cell(groups[name][p]) for p in platforms)
        return (
            f'<details id="case-{e(name)}" data-case="{e(name)}" data-pass="{int(passed(name))}" '
            f'data-layers="{int(name in layer_diffs)}" '
            f'data-label="{label.lower()}" data-search="{e(" ".join(search).lower())}"{data}>'
            f'<summary><span class="name"><strong>{label}</strong><small>{sub}</small></span>'
            f"{cells}{speed_cell}</summary>"
            f'<div class="body">{body}</div></details>'
        )

    def section(key, title, names):
        if not names:
            return ""
        ok = sum(map(passed, names))
        state = "ok" if ok == len(names) else "bad"
        header = (
            '<div class="cols"><span>Name</span>'
            + "".join(f"<span>{e(p)}</span>" for p in platforms)
            + '<span class="r">Speed</span></div>'
        )
        rows = "".join(entry(n) for n in sorted(names, key=lambda n: (passed(n), n)))
        return (
            f'<section class="group" id="{key}"><h2>{title}'
            f'<span class="{state}">{ok}/{len(names)}</span></h2>'
            f'<div class="list">{header}{rows}</div></section>'
        )

    def stat(key, label, names):
        ok = sum(map(passed, names))
        state = "ok" if ok == len(names) else "bad"
        return f'<a href="#{key}"><b class="{state}">{ok}<i>/{len(names)}</i></b>{label}</a>'

    speeds = [r for n in groups if (r := ratio(n))]
    failing = sum(not passed(n) for n in groups)
    errors = sum(any(blocking(r) for r in results.values()) for results in groups.values())
    stats = [
        stat("official", "Official images", official),
        stat("projects", "Projects", projects),
        stat("checks", "Fixture tests", checks),
    ]
    if speeds:
        median = sorted(speeds)[len(speeds) // 2]
        stats.append(f"<span><b>{median:.1f}×</b>Median speed-up</span>")
    if failing:
        verdict = f"<span>{errors} failing · {failing - errors} with known build variance</span>"
    else:
        verdict = f'<span class="ok">All {len(groups)} cases pass</span>'
    sections = (
        section("official", "Official image recipes", official)
        + section("projects", "Open-source projects", projects)
        + section("checks", "Focused tests and examples", checks)
    )
    generated = datetime.datetime.now(datetime.UTC).strftime("%d %b %Y, %H:%M UTC")

    data = {
        "RUNTIME": runtime or "native",
        "SWITCH": (
            '<a href="../">View crun</a>' if runtime == "pod" else '<a href="pod/">View pod</a>'
        )
        if runtime
        else "",
        "REV": e(revision[:10]),
        "COMMIT": e(revision),
        "BUILDKIT": BUILDKIT,
        "PLATFORMS": e(" and ".join(platforms)),
        "GENERATED": generated,
        "VERDICT": verdict,
        "STATS": "".join(stats),
        "TOTAL": str(len(groups)),
        "FAILING": str(failing),
        "LAYERS": str(len(layer_diffs)),
        "ARCH": str(len(platforms)),
        "GROUPS": sections,
    }
    for k, v in data.items():
        page = page.replace("{{" + k + "}}", v)
    return page, "\n".join(summary) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("folder", type=Path)
    parser.add_argument("--out", type=Path, default=Path("target/compat-report"))
    parser.add_argument("--runtime", choices=["crun", "pod"])
    parser.add_argument("--quick", action="store_true")
    parser.add_argument("--platform", action="append", required=True)
    parser.add_argument("--suite", default="all")
    parser.add_argument("--cases", dest="case", type=dispatch_cases)
    parser.set_defaults(shard=0, shards=1)
    args = parser.parse_args()
    rows = aggregate(args.folder, select(args), args.platform, args.runtime)
    page, summary = render(rows, os.getenv("GITHUB_SHA", "local"), args.runtime)
    args.out.mkdir(exist_ok=True, parents=True)
    (args.out / "index.html").write_text(page)
    (args.out / "results.json").write_text(json.dumps(rows, indent=2))
    print(summary)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            out.write(summary)
    raise SystemExit(int(any(blocking(r) for r in rows)))
