"""Run from the repository root after cargo build --release."""
import json, os, statistics, subprocess, tempfile, time
from pathlib import Path

runs = 20
with tempfile.TemporaryDirectory() as work:
    root = Path(work)
    ctx = root / "context"
    ctx.mkdir()
    (ctx / "Dockerfile").write_bytes(Path("examples/hello/Dockerfile").read_bytes())
    commands = {"rivet": ["target/release/rivet", "build"],
                "docker": ["docker", "build", "--provenance=false"]}
    def measure(tool):
        output = root / (tool + ".tar")
        args = commands[tool] + ["-t", "rivet-bench:local", "-o",
                                 f"type=oci,dest={output}", str(ctx)]
        start = time.perf_counter_ns()
        result = subprocess.run(args, capture_output=True)
        elapsed = (time.perf_counter_ns() - start) / 1e6
        if result.returncode:
            raise RuntimeError(result.stderr.decode())
        assert output.stat().st_size > 0
        output.unlink()
        return round(elapsed, 3)

    results = {}
    pinned = os.getenv("PINNED_BASE")
    cases = [(8, False), (8, True), (1048576, True)]
    if pinned:
        recipe = ctx / "Dockerfile"
        recipe.write_text(recipe.read_text().replace("alpine:3.22", pinned))
        cases = [(8, True)]
    for size, changed in cases:
        key = f"{size}-{'changed' if changed else 'same'}"
        samples = results[key] = {tool: [] for tool in commands}
        (ctx / "message").write_bytes(os.urandom(size))
        for tool in commands:
            measure(tool)
        for i in range(runs):
            if changed:
                (ctx / "message").write_bytes(os.urandom(size))
            for tool in (list(commands) if i % 2 else reversed(commands)):
                samples[tool].append(measure(tool))
        for tool, values in samples.items():
            print(key, tool, statistics.median(values), sorted(values)[18], flush=True)
    Path("target/pinned.json" if pinned else "target/bench.json").write_text(json.dumps(results, indent=2))
