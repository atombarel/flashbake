"""Run native Flashbake and Docker BuildKit against the same context."""

import argparse
import hashlib
import http.client
import json
import os
import platform
import subprocess
import tarfile
import tempfile
import time
import uuid
from pathlib import Path

from catalog import ROOT, cases, materialize
from layers import categories, changed_scope
from upstream import PROJECTS

FIELDS = (
    "Cmd",
    "Entrypoint",
    "WorkingDir",
    "User",
    "Env",
    "Labels",
    "ExposedPorts",
    "Volumes",
    "Healthcheck",
    "StopSignal",
    "Shell",
    "OnBuild",
)


def metadata(image):
    config = image["Config"]
    # Docker represents an unset entrypoint as either null or an empty list.
    if config.get("Entrypoint") == []:
        config = {**config, "Entrypoint": None}
    if image.get("Architecture") == "arm64" and image.get("Variant") == "v8":
        image = dict(image, Variant=None)
    return {
        **{key: image.get(key) for key in ("Architecture", "Os", "Variant")},
        **{key: config.get(key) for key in FIELDS},
    }


def blocking(row):
    # Only reviewed, compiled artifacts with a matching repeat-build variance
    # are warnings. Missing files and metadata differences never qualify.
    return row["status"] != "pass" and not (
        row["status"] == "variable" and row.get("known_variance") is True
    )


def file_digest(stream, name):
    if name.startswith("/usr/local/rustup/toolchains/") and name.endswith(
        "/lib/rustlib/components"
    ):
        # rustup writes a list in installation order. Keep duplicates.
        return hashlib.sha256(b"".join(sorted(stream.readlines()))).hexdigest()
    if "/__pycache__/" in name and name.endswith(".pyc"):
        # PEP 552 timestamp-based caches embed the source mtime at bytes 8..11.
        # Preserve the flags, source size, code, and all hash-based pyc headers.
        header = stream.read(16)
        if len(header) == 16 and header[2:8] == b"\r\n\0\0\0\0":
            header = header[:8] + bytes(4) + header[12:]
        digest = hashlib.sha256(header)
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
        return digest.hexdigest()
    return hashlib.file_digest(stream, "sha256").hexdigest()


def manifest(archive, paths, *, exact=None, trees=()):
    entries = {}
    with tarfile.open(archive, "r|") as stream:
        for member in stream:
            name = "/" + member.name.removeprefix("./").rstrip("/")
            if exact is not None:
                if name not in exact and not any(
                    name == p or name.startswith(p.rstrip("/") + "/") for p in trees
                ):
                    continue
                if any(name == p or name.startswith(p + "/") for p in paths):
                    continue
            elif paths and not any(name == p or name.startswith(p + "/") for p in paths):
                continue
            digest = None
            if member.isfile():
                with stream.extractfile(member) as f:
                    digest = file_digest(f, name)
            entries[name] = (
                member.type.decode(),
                member.uid,
                member.gid,
                member.mode,
                member.linkname,
                digest,
            )
    if not entries and exact is None:
        raise ValueError(f"empty filesystem selection: {paths}")
    return entries


def differences(left, right):
    return {
        k: [left.get(k), right.get(k)]
        for k in sorted(left.keys() | right.keys())
        if left.get(k) != right.get(k)
    }


def command(args, log, timeout=60, env=None):
    log.write("$ " + " ".join(args) + "\n")
    log.flush()
    result = subprocess.run(
        args, check=False, stdout=subprocess.PIPE, stderr=log, env=env, timeout=timeout, text=True
    )
    log.write(result.stdout)
    result.check_returncode()
    return result.stdout.strip()


def matches_response(case, body):
    if case.name == "official-grafana":
        return json.loads(body).get("database") == case.expected
    if case.name == "official-prometheus":
        payload = json.loads(body)
        values = payload.get("data", {}).get("result", [])
        return payload.get("status") == "success" and any(
            row["value"][1] == case.expected for row in values
        )
    return case.expected.encode() in body


def probe_http(tag, token, port, case, log):
    project = PROJECTS[case.name]
    expected = case.expected
    command(
        [
            "docker",
            "run",
            "-d",
            "--name",
            token,
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "-p",
            f"127.0.0.1::{port}",
            *(["--user", project["user"]] if "user" in project else []),
            *("--cap-add=" + cap for cap in project.get("caps", [])),
            *("--env=" + value for value in project.get("env", [])),
            tag,
            *case.args,
        ],
        log,
    )
    try:
        mapped = command(["docker", "port", token, str(port)], log).split(":")[-1]
    except subprocess.CalledProcessError:
        # A service that exits immediately loses its published port.
        command(["docker", "logs", "--tail", "60", token], log)
        raise
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        conn = http.client.HTTPConnection("127.0.0.1", int(mapped), timeout=3)
        try:
            conn.request("GET", project.get("endpoint", "/"))
            response = conn.getresponse()
            body = response.read()
            if response.status == 200 and matches_response(case, body):
                return
        except (OSError, http.client.HTTPException):
            pass
        finally:
            conn.close()
        time.sleep(1)
    command(["docker", "logs", "--tail", "60", token], log)
    raise ValueError(f"HTTP probe failed: expected {expected!r}")


def evaluate(engine, case, context, tmp, log, binary, target, audit=None, timing=None):
    token = uuid.uuid4().hex
    tag = "fb-compat:" + token
    env = dict(os.environ, FLASHBAKE_ENGINE="native", FLASHBAKE_RUNTIME="crun")
    build = [binary, "build"] if engine == "native" else ["docker", "buildx", "build"]
    pod = engine == "pod"
    if pod:
        # Never pass the Docker socket or mount the worker's filesystem.
        exports = tmp / "exports"
        exports.mkdir()
        build = [
            "docker",
            "run",
            "--rm",
            "--name",
            token + "-pod",
            # Match BuildKit and crun. Maven records git.build.host in PetClinic.
            "--hostname=buildkitsandbox",
            "-e",
            "FLASHBAKE_RUNTIME=pod",
            "-e",
            "FLASHBAKE_ENGINE=native",
            "-v",
            f"{context.resolve()}:/flashbake/context:ro",
            "-v",
            f"{exports}:/exports",
            # BuildKit keeps pulled layers in its worker and crun keeps them in
            # FLASHBAKE_CACHE. Give the pod the same warm, digest-checked store.
            *(
                ["-v", f"{store}:/flashbake/store"]
                if (store := os.environ.get("POD_STORE"))
                else []
            ),
            os.environ.get("POD_IMAGE", "fb-pod:test"),
            "sh",
            "-ec",
            'flashbake "$@" && /flashbake/bin/chmod 0644 /exports/image.tar',
            "flashbake",
            "build",
        ]
    project = PROJECTS.get(case.name, {})
    for arg in project.get("build_args", []):
        build.extend(["--build-arg", arg.format(arch=target.split("/")[1])])
    archive = tmp / "root.tar"
    cleanup = [["image", "rm", tag]]
    if pod:
        cleanup.insert(0, ["rm", "-fv", token + "-pod"])
    try:
        start = time.monotonic()
        command(
            build
            + [
                # An archive destination defaults to gzip. docker load reads
                # tar directly, like the uncompressed stream of --load.
                "--output=type=docker,dest=/exports/image.tar,compression=uncompressed"
                if pod
                else "--load",
                "--platform",
                target,
                "--provenance=false",
                "--no-cache",
                "--network=default"
                if case.name in PROJECTS or case.name == "public-nginx"
                else "--network=none",
                "--progress=plain",
                "-t",
                tag,
                "/flashbake/context" if pod else str(context),
            ],
            log,
            600,
            env,
        )
        if pod:
            command(["docker", "load", "-i", str(exports / "image.tar")], log, 180)
        if timing is not None:
            # Build time ends once the image is in the daemon. Export, hashing,
            # probes and the layer audit are harness work for both builders.
            timing["build"] = round(time.monotonic() - start, 2)
        if pod:
            (exports / "image.tar").unlink()
        info = json.loads(command(["docker", "image", "inspect", tag], log))[0]
        built = f"{info.get('Os')}/{info.get('Architecture')}"
        if built != target:
            raise ValueError(f"expected platform {target}, got {built}")
        container = command(
            ["docker", "create", "--network=none", "--entrypoint", "/unused", tag], log
        )
        cleanup.insert(0, ["rm", "-fv", container])
        command(["docker", "export", "-o", str(archive), container], log, 180)
        files = manifest(archive, case.paths)
        if audit is not None:
            # Keep the exported final view to resolve overwrites and opaque
            # directories after both sides have identified the common base.
            archive.rename(audit["root"])
            audit["ids"] = info["RootFS"]["Layers"] or []
            command(["docker", "image", "save", "-o", str(audit["layers"]), tag], log, 240)
        if port := PROJECTS.get(case.name, {}).get("port"):
            cleanup.insert(0, ["rm", "-fv", token])
            probe_http(tag, token, port, case, log)
        elif case.expected:
            cleanup.insert(0, ["rm", "-fv", token])
            # Merge stderr for tools such as nginx -t.
            result = subprocess.run(
                [
                    "docker",
                    "run",
                    "--rm",
                    "--name",
                    token,
                    "--network=none",
                    "--cap-drop=ALL",
                    "--security-opt=no-new-privileges",
                    *(["--user", project["user"]] if "user" in project else []),
                    tag,
                    *case.args,
                ],
                check=False,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=90,
                text=True,
            )
            log.write(result.stdout)
            if result.returncode or case.expected not in result.stdout:
                raise ValueError(f"runtime exit {result.returncode}, expected {case.expected!r}")
        return metadata(info), files
    finally:
        archive.unlink(missing_ok=True)
        for args in cleanup:
            subprocess.run(
                ["docker", *args],
                check=False,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=45,
            )


def only_bytes_differ(diff):
    return bool(diff) and all(
        path.startswith("/") and left and right and left[0] == "0" and left[:-1] == right[:-1]
        for path, (left, right) in diff.items()
    )


def run(case, opts, runtime="crun", shared=None):
    if shared is None:
        shared = {}
    row = {
        "name": case.name,
        "suite": case.suite,
        "builder": runtime,
        "platform": opts.platform,
        "paths": case.paths or ["/"],
        "runtime": bool(case.expected),
        "seconds": {},
        "wall_seconds": {},
    }
    with tempfile.TemporaryDirectory() as work, (opts.out / (case.name + ".log")).open("w") as log:
        tmp = Path(work)
        try:
            if "context" not in shared:
                shared["context"] = materialize(case, shared.get("work", tmp), opts.platform)
            context = shared["context"]
        except (
            OSError,
            ValueError,
            KeyError,
            tarfile.TarError,
            subprocess.SubprocessError,
        ) as error:
            log.write(str(error))
            row.update(status="source-error", error=str(error))
            return row
        log.write((context / "Dockerfile").read_text() + "\n")
        results = []
        # A compiler can embed build times or random IDs. Only repeat the
        # expensive reference when the two engines differ in file bytes alone.
        for engine in ("buildkit", "native", "reference-repeat"):
            if engine == "reference-repeat":
                (ref, files), (actual, native_files) = results
                diff = {**differences(ref, actual), **differences(files, native_files)}
                row.update(status="diff" if diff else "pass", files=len(files), changes=len(diff))
                if not diff:
                    break
                log.write(json.dumps(diff, indent=2) + "\n")
                row["sample"] = list(diff)[:10]
                if case.suite != "official" or not only_bytes_differ(diff):
                    break
            if engine == "buildkit" and "reference_failure" in shared:
                return {**shared["reference_failure"], "builder": runtime}
            if engine in shared:
                value, seconds, wall = shared[engine]
                results.append((value[0], value[1].copy()))
                if seconds is not None:
                    row["seconds"][engine] = seconds
                row["wall_seconds"][engine] = wall
                continue
            start = time.monotonic()
            timing = {}
            try:
                builder = (
                    ("pod" if runtime == "pod" else "native") if engine == "native" else "buildkit"
                )
                audit = None
                if case.paths and engine != "reference-repeat":
                    folder = shared.get("work", tmp) if engine == "buildkit" else tmp
                    audit = {
                        "root": folder / (engine + ".root.tar"),
                        "layers": folder / (engine + ".layers.tar"),
                    }
                results.append(
                    evaluate(
                        builder, case, context, tmp, log, opts.bin, opts.platform, audit, timing
                    )
                )
                if audit and engine == "buildkit":
                    shared["audit"] = audit
                elif audit:
                    base = shared["audit"]
                    exact, trees, skip = changed_scope(base, audit)
                    left, right = [
                        manifest(side["root"], case.paths, exact=exact, trees=trees)
                        for side in (base, audit)
                    ]
                    extra = differences(left, right)
                    row["layer_check"] = {
                        "common_layers": skip,
                        "entries": len(left.keys() | right.keys()),
                        "differences": len(extra),
                        "groups": categories(extra),
                    }
                    if extra:
                        log.write(
                            "Outside scope differences\n" + json.dumps(extra, indent=2) + "\n"
                        )
                    # An executable disappearing from a standard search path
                    # breaks consumers even when the main probe still works.
                    for name, (before, after) in extra.items():
                        if name.rsplit("/", 1)[0] in (
                            "/bin",
                            "/sbin",
                            "/usr/bin",
                            "/usr/sbin",
                            "/usr/local/bin",
                            "/usr/local/sbin",
                        ) and (not before or not after or before[:-1] != after[:-1]):
                            if before:
                                results[0][1][name] = before
                            if after:
                                results[1][1][name] = after
            except (
                OSError,
                ValueError,
                KeyError,
                tarfile.TarError,
                subprocess.SubprocessError,
            ) as error:
                log.write(str(error) + "\n")
                if engine == "reference-repeat":
                    row["error"] = f"BuildKit repeat failed: {error}"
                else:
                    row.update(status=engine + "-error", error=str(error))
                    if engine == "buildkit":
                        shared["reference_failure"] = row
                return row
            finally:
                if "build" in timing:
                    row["seconds"][engine] = timing["build"]
                row["wall_seconds"][engine] = round(time.monotonic() - start, 2)
            if engine != "native":
                shared[engine] = (
                    (results[-1][0], results[-1][1].copy()),
                    row["seconds"].get(engine),
                    row["wall_seconds"][engine],
                )
        if len(results) == 3:
            repeated, repeated_files = results[2]
            variance = {**differences(ref, repeated), **differences(files, repeated_files)}
            log.write("BuildKit repeat differences\n" + json.dumps(variance, indent=2))
            row["reference_changes"] = len(variance)
            if only_bytes_differ(variance) and diff.keys() <= variance.keys():
                row.update(
                    status="variable",
                    known_variance=bool(
                        case.expected
                        and diff.keys()
                        <= set(PROJECTS.get(case.name, {}).get("variable_binaries", []))
                    ),
                    error="BuildKit also produced different bytes on the same paths in a second uncached build. Exact parity is unverified.",
                )
    return row


def dispatch_cases(value):
    if not value:
        return None
    names = [name.strip() for name in value.split(",")]
    known = {c.name for c in cases() if c.suite != "copy"}
    if set(names) - known:
        raise argparse.ArgumentTypeError("unknown compatibility case in selection")
    return list(dict.fromkeys(names))


# Fixtures in this repository. They need no upstream download, and CI runs
# them on every push.
LOCAL = ("core", "dockerfile", "web", "services", "scripts", "compiled", "managed")


def suites(value):
    """A comma-separated list of suites. `local` stands for LOCAL."""
    names = set()
    for name in value.split(","):
        names.update(LOCAL if name == "local" else (name,))
    return names


def select(opts):
    wanted = suites(opts.suite)
    selected = [
        c
        for c in cases()
        if ("all" in wanted or c.suite in wanted) and (not opts.case or c.name in opts.case)
    ]
    if "all" in wanted and not opts.case:
        selected = [c for c in selected if c.suite != "copy"]
    if opts.quick:
        selected = [
            c
            for c in selected
            if (c.name not in PROJECTS or PROJECTS[c.name]["quick"])
            and (
                c.suite != "copy" or int(hashlib.sha256(c.name.encode()).hexdigest(), 16) % 25 == 0
            )
        ]
    return selected[opts.shard :: opts.shards]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", default="all")
    parser.add_argument("--case", action="append")
    parser.add_argument("--cases", type=dispatch_cases)
    parser.add_argument("--quick", action="store_true")
    parser.add_argument("--runtime", choices=["crun", "pod", "both"], default="crun")
    parser.add_argument("--groups", action="store_true")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--shard", type=int, default=0)
    parser.add_argument("--shards", type=int, default=1)
    parser.add_argument("--bin", default=str(ROOT / "target/release/flashbake"))
    arch = "arm64" if platform.machine() in ("arm64", "aarch64") else "amd64"
    parser.add_argument("--platform", default="linux/" + arch)
    parser.add_argument("--out", type=Path, default=ROOT / "target/compat")
    opts = parser.parse_args()
    if opts.cases:
        if opts.case or opts.quick:
            parser.error("--cases cannot be combined with --quick or --case")
        opts.case = opts.cases
    if not 0 <= opts.shard < opts.shards:
        parser.error("invalid shard")
    selected = select(opts)
    if not selected or (opts.case and set(opts.case) != {c.name for c in selected}):
        parser.error("unknown case or empty selection")
    if opts.groups and opts.cases:
        print(json.dumps(opts.cases))
        return
    if opts.groups:
        groups = sorted({c.suite for c in selected if c.name not in PROJECTS})
        groups.extend(f"project{i}" for i in range(4 if opts.quick else 8))
        groups.extend(c.name for c in selected if c.suite == "official")
        print(json.dumps(groups))
        return
    if opts.list:
        for case in selected:
            print(case.name)
        return
    from argparse import Namespace
    from contextlib import ExitStack

    runtimes = ["crun", "pod"] if opts.runtime == "both" else [opts.runtime]
    failed = False
    with ExitStack() as stack:
        if "pod" in runtimes and "POD_STORE" not in os.environ:
            # One store per invocation (one CI shard), like FLASHBAKE_CACHE for crun.
            volume = "fb-compat-store-" + uuid.uuid4().hex[:12]
            subprocess.run(
                ["docker", "volume", "create", volume], check=True, stdout=subprocess.DEVNULL
            )
            os.environ["POD_STORE"] = volume
            stack.callback(
                subprocess.run,
                ["docker", "volume", "rm", "-f", volume],
                check=False,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        reports = {}
        for runtime in runtimes:
            folder = opts.out / runtime if len(runtimes) > 1 else opts.out
            folder.mkdir(exist_ok=True, parents=True)
            reports[runtime] = stack.enter_context((folder / "results.jsonl").open("w"))
        for case in selected:
            with tempfile.TemporaryDirectory() as work:
                shared = {"work": Path(work)}
                for runtime, report in reports.items():
                    options = Namespace(**vars(opts))
                    options.out = Path(report.name).parent
                    row = run(case, options, runtime, shared)
                    print(json.dumps(row), file=report, flush=True)
                    print(
                        runtime,
                        case.name,
                        row["status"],
                        row.get("sample", row.get("error", "")),
                        flush=True,
                    )
                    if row["status"] == "pass" and not row.get("layer_check", {}).get(
                        "differences"
                    ):
                        (options.out / (case.name + ".log")).unlink()
                    elif blocking(row):
                        failed = True
    raise SystemExit(int(failed))


if __name__ == "__main__":
    main()
