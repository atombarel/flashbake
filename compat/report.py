"""Aggregate reports, including missing cases if a runner failed early."""

import argparse
import collections
import datetime
import html
import json
import os
from pathlib import Path

from run import select

# Keep in step with the BuildKit image pinned in .github/workflows/compatibility.yml.
BUILDKIT = "0.33.1"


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

    def duration(value):
        if value < 60:
            return f"{value:.1f}s"
        return f"{int(value // 60)}m {int(value % 60):02d}s"

    def timings(name):
        """Mean BuildKit and native seconds over platforms that recorded both."""
        pairs = [
            (s["buildkit"], s["native"])
            for r in groups[name].values()
            if (s := r.get("seconds")) and s.get("buildkit") and s.get("native")
        ]
        if not pairs:
            return None
        return tuple(sum(v) / len(pairs) for v in zip(*pairs))

    def bars(buildkit, native, full=False):
        top = max(buildkit, native)
        lines = []
        for cls, key, value in (("n", "native", native), ("b", "BuildKit", buildkit)):
            width = f"{100 * value / top:.1f}%"
            if full:
                lines.append(
                    f'<div class="{cls}"><b>{key}</b><span style="width:{width}"></span><i>{duration(value)}</i></div>'
                )
            else:
                lines.append(
                    f'<div class="{cls}" title="{key} {duration(value)}"><span style="width:{width}"></span>{duration(value)}</div>'
                )
        return '<div class="timing">' + "".join(lines) + "</div>"

    def pill(state, platform=""):
        style = "ok" if state == "pass" else "bad"
        arch = f'<span class="arch">{e(platform.split("/")[-1])}</span>' if platform else ""
        return f'<span class="pill {style}">{arch}{e(state)}</span>'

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
                f"<p>{e(project['check'])}</p>"
                f'<p class="links"><a href="{source}">{e(project["repo"])} @ <code>{e(rev[:10])}</code></a>'
                f'<a href="{recipe}">{kind} ↗</a></p>'
            )
        cards = ""
        pills = ""
        for p in platforms:
            row = groups[name][p]
            state = row["status"]
            pills += pill(state, p)
            card = f"<h4>{e(p)}{pill(state)}</h4>"
            seconds = row.get("seconds") or {}
            if seconds.get("buildkit") and seconds.get("native"):
                card += bars(seconds["buildkit"], seconds["native"], full=True)
            elif seconds:
                card += (
                    "<p>"
                    + " · ".join(
                        f"{key} {duration(seconds[key])}"
                        for key in ("buildkit", "native")
                        if key in seconds
                    )
                    + "</p>"
                )
            facts = []
            if "runtime" in row:
                facts.append(("Runtime probe", "ran" if row["runtime"] else "not applicable"))
            if row.get("files"):
                facts.append(("Entries", f"{row['files']:,} compared"))
            if row.get("paths"):
                facts.append(("Scope", " ".join(f"<code>{e(x)}</code>" for x in row["paths"])))
            if "changes" in row or row.get("sample"):
                changes = row.get("changes", len(row.get("sample", [])))
                facts.append(("Differences", str(changes)))
            if row.get("sample"):
                facts.append(("Sample", " ".join(f"<code>{e(x)}</code>" for x in row["sample"])))
            if facts:
                card += "<dl>" + "".join(f"<dt>{k}</dt><dd>{v}</dd>" for k, v in facts) + "</dl>"
            if state == "missing":
                card += '<p class="none">No result was recorded. The runner stopped before this case finished.</p>'
            if row.get("error"):
                card += "<pre>" + e(row["error"]) + "</pre>"
            cards += f'<div class="plat">{card}</div>'
        body += f'<div class="plats">{cards}</div>'
        sub = e(project["stack"] if project else first["suite"])
        times = timings(name)
        if times:
            buildkit, native = times
            ratio = buildkit / native
            timing = bars(buildkit, native)
            speed = f'<span class="x{"" if ratio >= 1 else " slow"}" title="BuildKit time ÷ native time">{ratio:.1f}×</span>'
            data = f' data-speed="{ratio:.3f}" data-time="{native:.2f}"'
        else:
            timing, speed, data = '<div class="timing"></div>', '<span class="x none">—</span>', ""
        anchor = "case-" + e(name)
        return (
            f'<details id="{anchor}" data-case="{e(name)}" data-pass="{int(passed(name))}" '
            f'data-label="{label.lower()}" data-search="{e(" ".join(search).lower())}"{data}>'
            f'<summary><span class="name"><span><strong>{label}</strong><small>{sub}</small></span></span>'
            f'<span class="plist">{pills}</span>{timing}{speed}</summary>'
            f'<div class="body">{body}</div></details>'
        )

    def section(key, title, blurb, names):
        if not names:
            return ""
        ok = sum(map(passed, names))
        header = (
            '<div class="cols"><span>Case</span>'
            + "".join(f"<span>{e(p)}</span>" for p in platforms)
            + '<span class="t">Native · BuildKit</span><span class="r">Speed</span></div>'
        )
        rows = "".join(entry(n) for n in sorted(names, key=lambda n: (passed(n), n)))
        return (
            f'<section class="group" id="{key}"><header><h2>{title}</h2>'
            f'<span class="tally">{ok} / {len(names)} passing</span><p>{blurb}</p></header>'
            f'<div class="table">{header}{rows}</div></section>'
        )

    def stat(key, label, names, note):
        ok = sum(map(passed, names))
        pct = 100 * ok / len(names) if names else 0
        full = " full" if ok == len(names) else ""
        return (
            f'<a class="stat" href="#{key}"><div class="k">{label}</div>'
            f'<div class="v">{ok}<small> / {len(names)}</small></div>'
            f'<div class="meter{full}"><b style="width:{pct:.1f}%"></b></div>'
            f'<div class="note" style="margin-top:10px">{note}</div></a>'
        )

    measured = [t for n in groups if (t := timings(n))]
    total_bk = sum(t[0] for t in measured)
    total_native = sum(t[1] for t in measured)
    stats = [
        stat("official", "Official images", official, "Upstream Docker Official Image recipes"),
        stat("projects", "Projects", projects, "Pinned open-source applications"),
        stat("checks", "Fixture tests", checks, "Focused Dockerfile features"),
    ]
    if measured and total_native:
        top = max(total_bk, total_native)
        stats.append(
            '<div class="stat speed"><div class="k">Build time</div>'
            f'<div class="v">{total_bk / total_native:.1f}×<small> vs BuildKit</small></div>'
            '<div class="race">'
            f'<div class="n"><b>native</b><span style="width:{100 * total_native / top:.1f}%"></span>{duration(total_native)}</div>'
            f'<div><b>BuildKit</b><span style="width:{100 * total_bk / top:.1f}%"></span>{duration(total_bk)}</div>'
            "</div></div>"
        )
    failing = sum(not passed(n) for n in groups)
    cases = len(groups)
    if failing:
        verdict = (
            f'<div class="verdict bad"><div class="big">{failing}<small> / {cases}</small></div>'
            f'<p><span class="dot"></span><strong>{failing} case{"s" if failing != 1 else ""} not matching.</strong> '
            f'<a href="?only=failing" data-show-failing>Show failures</a> to see the differences and errors.</p></div>'
        )
    else:
        verdict = (
            f'<div class="verdict ok"><div class="big">{cases}<small> / {cases}</small></div>'
            f'<p><span class="dot"></span><strong>Every case matches</strong> on {len(platforms)} '
            f"architecture{'s' if len(platforms) != 1 else ''} — {len(rows)} comparisons in total.</p></div>"
        )
    sections = (
        section(
            "official",
            "Official image recipes",
            "Unmodified Dockerfiles from upstream image repositories.",
            official,
        )
        + section(
            "projects",
            "Open-source projects",
            "Real applications built from pinned sources, then started and probed.",
            projects,
        )
        + section(
            "checks",
            "Focused tests and examples",
            "Small fixtures that isolate one Dockerfile feature each.",
            checks,
        )
    )
    generated = datetime.datetime.now(datetime.UTC).strftime("%d %b %Y, %H:%M UTC")

    data = {
        "REV": e(revision[:10]),
        "COMMIT": e(revision),
        "BUILDKIT": BUILDKIT,
        "PLATFORMS": e(" and ".join(platforms)),
        "GENERATED": generated,
        "VERDICT": verdict,
        "STATS": "".join(stats),
        "TOTAL": str(cases),
        "FAILING": str(failing),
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
