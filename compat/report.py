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
    modes = ("crun", "pod") if runtime == "both" else (runtime,)
    expected = {(p, c.name, m): c.suite for p in platforms for c in selected for m in modes}
    found = {}
    for file in sorted(folder.rglob("results.jsonl")):
        for line in file.read_text().splitlines():
            row = json.loads(line)
            if runtime and row.get("builder", "crun") not in modes:
                continue
            key = row["platform"], row["name"], row.get("builder", "crun") if runtime else None
            if key not in expected or key in found or expected[key] != row["suite"]:
                raise ValueError(f"unexpected or duplicate result: {key}")
            found[key] = row
    return [
        found.get(
            (p, name, mode),
            {
                "builder": mode or "crun",
                "platform": p,
                "name": name,
                "suite": suite,
                "status": "missing",
            },
        )
        for (p, name, mode), suite in expected.items()
    ]


def render(rows, revision, runtime=None):
    from upstream import PROJECTS

    e = html.escape
    platforms = sorted({r["platform"] for r in rows})
    modes = ("crun", "pod") if runtime == "both" else (runtime or rows[0].get("builder", "crun"),)
    columns = [(p, m) for p in platforms for m in modes]
    groups = collections.defaultdict(dict)
    for row in rows:
        key = row["platform"], row.get("builder", modes[0])
        if key not in columns or key in groups[row["name"]]:
            raise ValueError(f"unexpected or duplicate result: {key}")
        groups[row["name"]][key] = row
    projects = sorted(
        n for n, items in groups.items() if next(iter(items.values()))["suite"] == "projects"
    )
    official = sorted(
        n for n, items in groups.items() if next(iter(items.values()))["suite"] == "official"
    )
    checks = sorted(set(groups) - set(projects) - set(official))

    def passed(name):
        return all(groups[name][p]["status"] == "pass" for p in columns)

    layer_diffs = {
        name
        for name, items in groups.items()
        if any(r.get("layer_check", {}).get("differences") for r in items.values())
    }

    def score(names):
        return f"{sum(map(passed, names))} / {len(names)}"

    def reference(name, platform):
        results = [groups[name][platform, m] for m in modes]
        if any(r["status"] == "buildkit-error" for r in results):
            return "failed", None
        for r in results:
            if r["status"] not in ("missing", "source-error"):
                return "ready", r.get("seconds", {}).get("buildkit")
        return "missing", None

    def verdict_for(row):
        return "untested" if row["status"] in ("buildkit-error", "source-error") else row["status"]

    title = f"Flashbake vs Docker BuildKit · {score(official)} official images · {score(projects)} projects · {score(checks)} checks · {revision[:10]}"
    summary = [
        f"## {title}",
        "",
        "Project | Platform | Docker BuildKit | " + " | ".join(f"Flashbake {m}" for m in modes),
        " | ".join(["---"] * (3 + len(modes))),
    ]
    for n in official + projects + [n for n in checks if not passed(n)]:
        for p in platforms:
            summary.append(
                " | ".join(
                    [n, p, reference(n, p)[0], *(verdict_for(groups[n][p, m]) for m in modes)]
                )
            )
    summary.append("\nEach Flashbake verdict uses Docker BuildKit as the reference.")
    base = "https://github.com/atombarel/flashbake"
    page = (Path(__file__).parent / "report.html").read_text()

    def duration(value):
        if value < 60:
            return f"{value:.1f}s"
        return f"{int(value // 60)}m {int(value % 60):02d}s"

    def status(state):
        style = "ok" if state in ("pass", "ready") else "warn" if state == "variable" else "bad"
        return f'<span class="st {style}">{e(state)}</span>'

    def line(name, p):
        ref, seconds = reference(name, p)
        cells = [
            f'<span class="platform">{e(p.split("/")[-1])}</span>',
            f"<span><em>Docker BuildKit</em>{duration(seconds) if seconds else status(ref)}</span>",
        ]
        for m in modes:
            row = groups[name][p, m]
            t = row.get("seconds", {}).get("native")
            timing = f'<span class="t">{duration(t)}</span>' if t else ""
            cells.append(f"<span><em>Flashbake {m}</em>{status(verdict_for(row))}{timing}</span>")
        return '<span class="matrix">' + "".join(cells) + "</span>"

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
        for p, m in columns:
            row = groups[name][p, m]
            facts = [("Status", status(row["status"]))]
            seconds = row.get("seconds") or {}
            for key, title in (("native", f"Flashbake {m}"), ("buildkit", "BuildKit")):
                if seconds.get(key):
                    facts.append((title, duration(seconds[key])))
            if seconds.get("native") and seconds.get("buildkit"):
                facts.append(
                    ("Docker / Flashbake", f"{seconds['buildkit'] / seconds['native']:.2f}×")
                )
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
            block = f"<h4>{e(p)} · Flashbake {m} vs Docker</h4><dl>"
            block += "".join(f"<dt>{k}</dt><dd>{v}</dd>" for k, v in facts) + "</dl>"
            if row.get("error"):
                block += "<pre>" + e(row["error"]) + "</pre>"
            blocks += f"<div>{block}</div>"
        body += f'<div class="plats">{blocks}</div>'
        sub = e(project["stack"] if project else first["suite"])
        data = ""
        native = [
            r["seconds"]["native"]
            for r in groups[name].values()
            if r.get("seconds", {}).get("native")
        ]
        if native:
            data += f' data-time="{max(native):.2f}"'
        cells = "".join(line(name, p) for p in platforms)
        return (
            f'<details id="case-{e(name)}" data-case="{e(name)}" data-pass="{int(passed(name))}" '
            f'data-layers="{int(name in layer_diffs)}" '
            f'data-label="{label.lower()}" data-search="{e(" ".join(search).lower())}"{data}>'
            f'<summary><span class="name"><strong>{label}</strong><small>{sub}</small></span>'
            f'<span class="results">{cells}</span></summary>'
            f'<div class="body">{body}</div></details>'
        )

    def section(key, title, names):
        if not names:
            return ""
        ok = sum(map(passed, names))
        state = "ok" if ok == len(names) else "bad"
        header = (
            '<div class="cols"><span>Name</span><span class="matrix"><span>Platform</span><span>Docker BuildKit</span>'
            + "".join(f"<span>Flashbake {m}</span>" for m in modes)
            + "</span></div>"
        )
        rows = "".join(entry(n) for n in sorted(names, key=lambda n: (passed(n), n)))
        return (
            f'<section class="group" id="{key}"><h2>{title}'
            f'<span class="{state}">{ok}/{len(names)}</span></h2>'
            f'<div class="list">{header}{rows}</div></section>'
        )

    failing = sum(not passed(n) for n in groups)
    errors = sum(any(blocking(r) for r in results.values()) for results in groups.values())
    total = len(groups) * len(platforms)
    ready = sum(reference(n, p)[0] == "ready" for n in groups for p in platforms)
    stats = [f"<span><b>{ready}<i>/{total}</i></b>Docker BuildKit · references</span>"]
    for m in modes:
        results = [groups[n][p, m] for n in groups for p in platforms]
        ok = sum(r["status"] == "pass" for r in results)
        variable = sum(r["status"] == "variable" for r in results)
        unknown = sum(verdict_for(r) in ("untested", "missing") for r in results)
        stats.append(
            f"<span><b>{ok}<i>/{total}</i></b>Flashbake {m} · matches Docker<br>{variable} variable · {total - ok - variable - unknown} failed · {unknown} untested</span>"
        )
    if failing:
        verdict = (
            f"<span>{errors} cases failing · {failing - errors} with known build variance</span>"
        )
    else:
        verdict = f'<span class="ok">All {len(groups)} cases pass</span>'
    sections = (
        section("official", "Official image recipes", official)
        + section("projects", "Open-source projects", projects)
        + section("checks", "Focused tests and examples", checks)
    )
    generated = datetime.datetime.now(datetime.UTC).strftime("%d %b %Y, %H:%M UTC")

    data = {
        "MODES": str(len(modes)),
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
    parser.add_argument("--runtime", choices=["crun", "pod", "both"])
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
    if args.runtime == "both":
        legacy = args.out / "pod"
        legacy.mkdir(exist_ok=True)
        (legacy / "index.html").write_text(
            '<meta http-equiv="refresh" content="0;url=../"><a href="../">Unified compatibility report</a>'
        )
        (legacy / "results.json").write_text(
            json.dumps([r for r in rows if r["builder"] == "pod"], indent=2)
        )
    print(summary)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            out.write(summary)
    raise SystemExit(int(any(blocking(r) for r in rows)))
