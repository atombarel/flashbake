#!/usr/bin/env python3
"""Audit the recorded samples and render the offline report. No benchmarks run here."""

import argparse
import hashlib
import json
import math
import statistics
from decimal import ROUND_HALF_UP, Decimal
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CASES = {
    "link": "COPY --link 8 o",
    "copy": "COPY 8 o",
    "mib": "COPY 1 Mio",
    "tree": "COPY 256 fichiers",
    "run": "RUN echo",
    "multi": "Multi-stage",
    "thirty": "30 instructions",
    "node": "Node, 2 RUN",
    "npm": "npm ci + build",
}
MODES = {
    "oci": (
        "Archive OCI",
        "Chaque commande écrit une archive OCI gzip complète. Flashbake tourne sans privilèges et sans accès à Docker.",
    ),
    "load": (
        "Image chargée dans Docker",
        "Les deux commandes produisent une image locale utilisable par docker run. Au départ, chaque moteur possède la base.",
    ),
    "docker-base": (
        "Base initiale dans Docker seul",
        "Au premier build, Flashbake récupère la base depuis Docker. Le temps inclut la récupération et le chargement de la nouvelle image dans Docker.",
    ),
}
STATES = ("base_only", "warm")
ENGINES = ("flashbake", "docker")
POLICIES = ("disk", "64_mib", "auto", "unpacked")


def digest(path):
    return "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()


def validate_summary(values, count, summary):
    assert len(values) == count and min(values) > 0
    assert summary == {
        "p50": round(statistics.median(values), 3),
        "p95": sorted(values)[math.ceil(count * 0.95) - 1],
        "min": min(values),
        "max": max(values),
    }


def check_case(row, count, mode):
    if not row["verified_files"] or len(row["config_and_files_digest"]) != 71:
        raise ValueError("Missing validation record")
    for state in STATES:
        data = row[state]
        cold = state == "base_only"
        assert data["docker_builder_empty_before_each_build"] == cold
        assert data["flashbake_empty_before_each_build"] == (cold and mode == "docker-base")
        assert data["flashbake_base_blobs_only_before_each_build"] == (
            cold and mode != "docker-base"
        )
        assert len(data["audit"]) == count
        for audit in data["audit"]:
            assert all(audit[engine]["bytes"] > 0 for engine in ENGINES)
            if cold:
                assert audit["flashbake"]["cached"] == 0
            else:
                assert all(audit[engine]["cached"] > 0 for engine in ENGINES)
        for engine in ENGINES:
            validate_summary(data["ms"][engine], count, data["summary"][engine])


def load_memory(source, meta, bases, proofs):
    path = source / "linux-amd64-memory.json"
    if not path.exists():
        return {}
    result = json.loads(path.read_text())
    env = result["environment"]
    assert env["script_sha256"] == digest(ROOT / "scripts/bench-memory.py")
    assert env["helpers_sha256"] == meta["script_sha256"]
    assert env["uid"] != 0 and env["timings_enabled"]
    for field in ("flashbake_binary", "samples", "arch", "kernel", "exporter"):
        assert env[field] == meta[field], field
    assert result["bases"] == bases
    count = env["samples"]
    compact = {}
    for key, row in result["cases"].items():
        assert row["config_and_files_digest"] == proofs[key][0]
        assert row["dockerfile"] == proofs[key][2]
        assert len(row["archive_digest"]) == 71
        validate_summary(row["unpack_ms"], count, row["unpack_summary"])
        data = compact[key] = {"prepare": row["unpack_summary"]}
        for policy in POLICIES:
            item = row["policies"][policy]
            validate_summary(item["build_ms"], count, item["summary"])
            assert "CACHED" not in item["trace"] and "BUILT" in item["trace"]
            snapshots = item["tmpfs"]
            assert len(snapshots) == count
            for snapshot in snapshots:
                assert (
                    0
                    <= snapshot["allocated_bytes"]
                    <= snapshot["limit_mib"] * (1 << 20)
                )
                if key != "copy" and policy == "64_mib":
                    assert snapshot["limit_mib"] == 64
                if policy == "disk":
                    assert snapshot["limit_mib"] == 0
                    assert key == "copy" or snapshot["disk_snapshots"] > 0
            data[policy] = {
                **item["summary"],
                "mib": statistics.median(v["allocated_bytes"] for v in snapshots)
                / (1 << 20),
                "limit": statistics.median(v["limit_mib"] for v in snapshots),
                "disk": sum(v["disk_snapshots"] > 0 for v in snapshots),
            }
            if env.get("peak_counter"):
                assert env["peak_counter"] == "cgroup v2 memory.peak"
                peaks = sorted(item["peak_bytes"])
                assert len(peaks) == count and min(peaks) > 0
                data[policy]["peak"] = {
                    "p50": statistics.median(peaks) / (1 << 20),
                    "p95": peaks[math.ceil(count * 0.95) - 1] / (1 << 20),
                }
    assert set(compact) == {"copy", "run", "multi", "node", "npm"}
    return compact


def load(source):
    data = {}
    bases = {}
    proofs = {}
    environments = []
    script = source / "bench-linux.py.txt"
    cases = CASES.copy()
    if script.exists():
        del cases["npm"]
    else:
        script = ROOT / "scripts/bench-linux.py"
    script_hash = digest(script)
    for mode in MODES:
        items = data[mode] = {}
        for prefix in ("", "node-"):
            path = source / f"linux-amd64-{prefix}{mode}.json"
            result = json.loads(path.read_text())
            meta = result["environment"]
            assert meta["script_sha256"] == script_hash
            assert meta["mode"] == mode and meta["arch"] == "x86_64"
            assert meta["base_name"] == ("node:24-alpine" if prefix else "alpine:3.22")
            assert meta["base"] == bases.setdefault(meta["base_name"], meta["base"])
            assert meta["network"] == "none" and not meta["provenance"]
            assert (meta["flashbake_uid"] != 0) == (mode == "oci")
            environments.append(meta)
            for name, row in result["cases"].items():
                assert (name in ("node", "npm")) == bool(prefix)
                assert name not in items
                check_case(row, meta["samples"], mode)
                proof = (
                    row["config_and_files_digest"],
                    row["verified_files"],
                    row["dockerfile"],
                )
                assert proofs.setdefault(name, proof) == proof, (
                    f"outputs differ between modes for {name}"
                )
                items[name] = {state: row[state]["summary"] for state in STATES}
        assert set(items) == set(cases)
    for field in (
        "flashbake_binary",
        "docker",
        "buildkit",
        "cpu",
        "kernel",
        "samples",
        "arch",
        "buildx",
    ):
        assert len({meta[field] for meta in environments}) == 1, field
    meta = environments[0]
    return data, bases, meta, cases, load_memory(source, meta, bases, proofs)


def fr(n, digits=1):
    value = Decimal(str(n)).quantize(Decimal(1).scaleb(-digits), rounding=ROUND_HALF_UP)
    return str(value).replace(".", ",")


def markdown(data, bases, meta, cases, memory):
    total = len(cases) * len(STATES) * len(MODES) * len(ENGINES) * meta["samples"]
    lines = [
        "# Flashbake et Docker BuildKit sur Linux x86-64",
        "",
        "[Graphique interactif hors ligne](report.html) · [Protocole et vérifications](method.md)",
        "",
        (
            f"{total} builds mesurés le {meta['date'][:10]}, avec {meta['samples']} passages par moteur dans chaque cellule. "
            f"Les colonnes donnent la médiane et le p95 en millisecondes. Le facteur divise la médiane Docker par la médiane Flashbake."
        ),
        "",
        (
            f"Machine de test sous Linux {meta['kernel']}, {meta['cpu']}, {meta['cpus']} vCPU. "
            f"Docker {meta['docker']}, Buildx {meta['buildx'].split()[1]}, BuildKit {meta['buildkit'].split('running')[-1].split()[0]}, "
            f"{meta['crun']}. Binaire mesuré \x60{meta['flashbake_binary']}\x60."
        ),
        "",
        "Les sept premiers cas utilisent Alpine. Les autres utilisent l’image Node officielle. Les temps comprennent le démarrage du processus et la sortie demandée. Les données restent propres à ces Dockerfiles, à cette machine et à ces versions.",
    ]
    if memory:
        lines += [
            "",
            f"Une [série complémentaire de {len(memory) * len(POLICIES) * meta['samples']} builds Flashbake](memory.md) mesure l’effet de la RAM et le coût de la préextraction.",
        ]
    lines.extend(
        [
            "",
            "## Premier build avec la base seule",
            "",
            "Chaque colonne compte des scénarios distincts. Un p95 sous 50 ms indique que 95 % des durées observées sont sous ce seuil. La dernière colonne signale les cas où la médiane de Docker est meilleure.",
            "",
            "| Sortie | Médiane Flashbake < 50 ms | p95 Flashbake < 50 ms | Docker plus rapide |",
            "| --- | ---: | ---: | --- |",
        ]
    )
    for mode, (title, _) in MODES.items():
        cold = {k: v["base_only"] for k, v in data[mode].items()}
        below = [
            sum(row["flashbake"][metric] < 50 for row in cold.values())
            for metric in ("p50", "p95")
        ]
        faster = [
            cases[k]
            for k, row in cold.items()
            if row["docker"]["p50"] < row["flashbake"]["p50"]
        ]
        lines.append(
            f"| {title} | {below[0]}/{len(cold)} | {below[1]}/{len(cold)} | "
            f"{' · '.join(faster) or 'Aucun cas'} |"
        )
    for mode, (title, description) in MODES.items():
        lines.extend(["", f"## {title}", "", description, ""])
        for state, label in zip(
            STATES, ("Base en cache, aucune étape", "Rebuild à chaud"), strict=True
        ):
            lines.extend(
                [
                    f"### {label}",
                    "",
                    "| Scénario | Flashbake p50 | Flashbake p95 | Docker p50 | Docker p95 | Facteur |",
                    "| --- | ---: | ---: | ---: | ---: | ---: |",
                ]
            )
            for key, name in cases.items():
                flashbake, docker = (data[mode][key][state][e] for e in ENGINES)
                ratio = docker["p50"] / flashbake["p50"]
                lines.append(
                    f"| {name} | {fr(flashbake['p50'])} | {fr(flashbake['p95'])} | "
                    f"{fr(docker['p50'])} | {fr(docker['p95'])} | {fr(ratio, 2 if ratio < 2 else 1)}× |"
                )
            lines.append("")
        lines.append(
            f"Mesures et traces [Alpine](linux-amd64-{mode}.json) et [Node](linux-amd64-node-{mode}.json)."
        )
    lines.extend(["", "## Manifestes Linux amd64 contrôlés", ""])
    for name, info in bases.items():
        lines.append(f"- \x60{name}\x60 · \x60{info['digest']}\x60")
    lines.append("")
    return "\n".join(lines)


def memory_report(memory, meta):
    samples = meta["samples"]
    lines = [
        "# Quel gain apporte la mémoire sur un premier build ?",
        "",
        "[Résultats face à Docker](README.md) · [Graphique](report.html) · [Données brutes](linux-amd64-memory.json) · [Programme](../scripts/bench-memory.py)",
        "",
        f"Chaque cellule correspond à {samples} commandes Flashbake Linux amd64 exécutées sans privilèges, avec le même binaire que le comparatif Docker. Chaque build part d’un nouveau cache sans résultat d’étape et écrit une archive OCI gzip complète. Les quatre réglages passent à tour de rôle en première position.",
        "",
        "## Temps du build en millisecondes",
        "",
        "Les colonnes indiquent la médiane et le p95. Les trois premiers réglages partent des seuls blobs compressés, de la référence et de la configuration de la base. Flashbake extrait les couches sur disque, dans un tmpfs limité à 64 Mio ou avec son budget automatique. Le dernier réglage réutilise le système de fichiers de la base et ses index, préparés par `flashbake pull --unpack`. Le coût de cette opération hors ligne est indiqué séparément.",
        "",
        "| Cas | Disque | 64 Mio | Auto | Base extraite | Préparation seule |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for key, data in memory.items():
        pairs = [
            f"{fr(data[p]['p50'])} / {fr(data[p]['p95'])}"
            for p in (*POLICIES, "prepare")
        ]
        lines.append(f"| {CASES[key]} | " + " | ".join(pairs) + " |")
    if "peak" in memory["node"]["auto"]:
        lines += [
            "",
            "## Pic de mémoire par build en Mio",
            "",
            "Chaque mesure lit [`memory.peak` du noyau Linux](https://docs.kernel.org/admin-guide/cgroup-v2.html#memory) dans un nouveau cgroup v2 dédié au build. Les cellules indiquent la médiane et le p95 des pics. Cette mesure comprend les nouvelles allocations du lanceur, de Flashbake et des processus `RUN`, le tmpfs et les pages de fichiers imputées au groupe, y compris les écritures de l’archive. Les pages déjà imputées à un autre groupe et la préparation préalable de la base sont hors mesure.",
            "",
            "Même avec les couches sur disque, le noyau peut conserver les fichiers en mémoire. Les pages propres du cache disque peuvent être récupérées sous pression. Un plafond de tmpfs ne limite donc pas la RAM totale du build.",
            "",
            "| Cas | Disque | 64 Mio | Auto | Base extraite |",
            "| --- | ---: | ---: | ---: | ---: |",
        ]
        for key, data in memory.items():
            peaks = [
                f"{fr(data[p]['peak']['p50'])} / {fr(data[p]['peak']['p95'])}"
                for p in POLICIES
            ]
            lines.append(f"| {CASES[key]} | " + " | ".join(peaks) + " |")
    lines += [
        "",
        "## Occupation des couches temporaires",
        "",
        "Le plafond est une limite du tmpfs par build. La colonne « occupé » indique les données de fichiers conservées dans ce tmpfs à la fin de la construction, en valeur médiane. Elle ne mesure ni la consommation totale de la machine, ni le pic de mémoire des commandes exécutées. Le nombre de passages sur disque compte les builds ayant dû extraire au moins une couche sur disque.",
        "",
        "| Cas | Plafond auto (Mio) | Occupé auto (Mio) | Occupé à 64 Mio (Mio) | Disque auto | Disque à 64 Mio |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for key, data in memory.items():
        auto, small = data["auto"], data["64_mib"]
        lines.append(
            f"| {CASES[key]} | {fr(auto['limit'])} | {fr(auto['mib'])} | {fr(small['mib'])} | {auto['disk']}/{samples} | {small['disk']}/{samples} |"
        )
    lines += [
        "",
        "`COPY` seul ne lance aucun worker de montage. Ses valeurs à zéro signifient qu’aucun tmpfs de couches n’a été créé. Pour les autres cas, le noyau continue à gérer son propre cache de pages, y compris pour les écritures sur disque.",
        "",
        "Chaque archive est comparée par SHA-256 à la première sortie de son scénario, dont les couches, la configuration, les propriétaires et le contenu des fichiers ont été contrôlés. Les mêmes fichiers et la même configuration d’exécution sont requis dans les mesures Docker. `FLASHBAKE_TIMINGS=1` est activé pour les quatre réglages de cette expérience. La comparaison principale garde cette instrumentation désactivée.",
        "",
        "## Reproduire",
        "",
        "Sur la même machine jetable que pour le [protocole principal](method.md), avec un utilisateur ordinaire nommé `tester`, ajouter la commande suivante avant la génération du rapport.",
        "",
        "```sh",
        'sudo systemd-run --quiet --collect --wait --pipe --working-directory="$PWD" \\',
        "  -p Delegate=memory -p DelegateSubgroup=rv-driver \\",
        "  /usr/bin/python3 scripts/bench-memory.py --user tester --runs 20 --cgroup-peaks",
        "```",
        "",
        "Les pics demandent un noyau avec `memory.peak` et un systemd qui prend en charge `DelegateSubgroup`. Pour obtenir les temps et le tmpfs seuls, lancer `sudo python3 scripts/bench-memory.py --user tester --runs 20`.",
        "",
    ]
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=ROOT / "benchmarks")
    parser.add_argument("--out", type=Path, default=ROOT / "benchmarks")
    args = parser.parse_args()
    if not __debug__:
        parser.error("Python assertions must be enabled")
    data, bases, meta, cases, memory = load(args.source)
    args.out.mkdir(exist_ok=True, parents=True)
    (args.out / "README.md").write_text(markdown(data, bases, meta, cases, memory))
    if memory:
        (args.out / "memory.md").write_text(memory_report(memory, meta))
    chart = {
        "cases": cases,
        "memory": memory,
        "modes": MODES,
        "data": data,
        "docker": meta["docker"],
        "samples": meta["samples"],
        "cpus": meta["cpus"],
        "cpu": meta["cpu"].replace(" 8-Core Processor", ""),
    }
    template = (ROOT / "scripts/report.html").read_text()
    html = template.replace(
        "__FLASHBAKE_DATA__", json.dumps(chart, ensure_ascii=False).replace("<", "\\u003c")
    )
    (args.out / "report.html").write_text(html)
    runs = len(cases) * len(MODES) * len(STATES) * len(ENGINES) * meta["samples"]
    print(
        f"Verified {runs} comparative builds and {len(memory) * len(POLICIES) * meta['samples']} memory trials"
    )


if __name__ == "__main__":
    main()
