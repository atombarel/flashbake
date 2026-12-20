"""Draw the source-change column with a separate zero-based scale per panel."""

import json
from html import escape

from summarize import ENGINES, ROOT

data = json.loads((ROOT / "results.json").read_text())["reference"]
for fr in (False, True):
    titles = [
        "Node.js · COPY",
        "Node.js · npm ci",
        "Go · distroless",
        "Python · pip",
        "Debian · apt-get",
        "Site statique" if fr else "Static site",
    ]
    labels = [
        "DinD",
        "Kaniko",
        "Flashbake",
        "BuildKit + cache",
        "BuildKit + cache + link",
        "Kaniko + cache",
        "Flashbake + cache",
    ]
    svg = [
        '<svg xmlns="http://www.w3.org/2000/svg" width="1040" height="840" viewBox="0 0 1040 840" font-family="system-ui,sans-serif" fill="#192d42">',
        '<rect width="100%" height="100%" fill="#f7fafc" rx="14"/>',
    ]

    def text(x, y, s, size=16, bold=400):
        svg.append(
            f'<text x="{x}" y="{y}" font-size="{size}" font-weight="{bold}">{escape(s)}</text>'
        )

    text(
        24,
        36,
        "Code modifié · médiane en secondes"
        if fr
        else "Source changed · median seconds",
        23,
        700,
    )
    text(
        24,
        62,
        "Une échelle par graphique, à partir de zéro. Trois mesures par barre."
        if fr
        else "Each panel starts at zero and uses its own scale. Three builds per bar.",
    )
    for i, (name, values) in enumerate(data.items()):
        x = 24 + (i % 2) * 510
        y = 100 + (i // 2) * 251
        text(x, y, titles[i], 19, 700)
        scale = max(v["app"]["seconds"]["median"] for v in values.values())
        for j, e in enumerate(ENGINES):
            if e not in values:
                continue
            val = values[e]["app"]["seconds"]["median"]
            height = y + 27 + (j - int(j > 4 and "link" not in values)) * 28
            text(x, height, labels[j], 15)
            color = [
                "#42658a",
                "#42658a",
                "#42658a",
                "#087962",
                "#087962",
                "#087962",
                "#087962",
            ][j]
            svg.append(
                f'<rect x="{x + 188}" y="{height - 13}" width="{230 * val / scale:.2f}" height="14" rx="2" fill="{color}"/>'
            )
            text(
                x + 427, height, f"{val:.2f}".replace(".", "," if fr else "."), 15, 600
            )
    svg.append("</svg>")
    (ROOT / ("source.fr.svg" if fr else "source.svg")).write_text("\n".join(svg) + "\n")
