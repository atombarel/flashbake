#!/usr/bin/env python3
"""Measure private tmpfs use and the separate cost of a pre-extracted base.

No Docker or BuildKit subprocesses. Run on a disposable Linux x86-64 machine as
root for fixture cleanup, and choose a non-root account for all Flashbake commands.
"""

import argparse
import contextlib
import importlib
import json
import os
import platform
import pwd
import re
import tempfile
from pathlib import Path

bench = importlib.import_module("bench-linux")
ROOT = bench.ROOT
BINARY = bench.BINARY
POLICIES = ["disk", "64_mib", "auto", "unpacked"]
ALPINE = ["copy", "run", "multi"]


def delegated_driver():
    """Only enable memory accounting inside our transient, delegated service."""
    relative = next(
        line.removeprefix("0::/")
        for line in Path("/proc/self/cgroup").read_text().splitlines()
        if line.startswith("0::/")
    )
    driver = (Path("/sys/fs/cgroup") / relative).resolve(strict=True)
    if driver.name != "rv-driver" or driver.parent.suffix != ".service":
        raise RuntimeError(
            "Run with systemd-run -p Delegate=memory -p DelegateSubgroup=rv-driver"
        )
    (driver.parent / "cgroup.subtree_control").write_text("+memory")
    if not (driver / "memory.peak").exists():
        raise RuntimeError("memory.peak unavailable")
    return driver


@contextlib.contextmanager
def record_peak(driver, series):
    if driver is None:
        yield
        return
    # A new leaf starts with no other jobs or old high-water marks. Move
    # this single-threaded launcher before timing the unchanged bench.run.
    # Existing charges stay in rv-driver. All new children inherit the leaf.
    leaf = Path(tempfile.mkdtemp(prefix="build-", dir=driver.parent))
    try:
        (leaf / "cgroup.procs").write_text("0")
        try:
            yield
        finally:
            (driver / "cgroup.procs").write_text("0")
        assert not (leaf / "cgroup.procs").read_text().strip()
        peak = int((leaf / "memory.peak").read_text())
        assert peak > 0
        series.setdefault("peak_bytes", []).append(peak)
    finally:
        leaf.rmdir()


def measure(options, work, user):
    driver = delegated_driver() if options.cgroup_peaks else None
    environment = {
        "date": bench.STAMP,
        "kernel": platform.release(),
        "arch": platform.machine(),
        "flashbake_binary": bench.digest(BINARY.read_bytes()),
        "script_sha256": bench.digest(Path(__file__).read_bytes()),
        "helpers_sha256": bench.digest(Path(bench.__file__).read_bytes()),
        "samples": options.runs,
        "uid": user.pw_uid,
        "exporter": "type=oci,compression=gzip",
        "duration": "spawn to exit, including export; offline unpack measured separately",
        "timings_enabled": True,
        "peak_counter": "cgroup v2 memory.peak" if driver else None,
    }
    result = {"environment": environment, "cases": {}, "bases": {}}
    for base_name, names in [
        ("alpine:3.22", ALPINE),
        ("node:24-alpine", bench.NODE_CASES),
    ]:
        seed = work / base_name
        env = {
            "PATH": os.environ["PATH"],
            "HOME": user.pw_dir,
            "USER": user.pw_name,
            "FLASHBAKE_ENGINE": "native",
            "FLASHBAKE_CACHE": str(seed),
        }
        bench.run([BINARY, "pull", base_name], env=env, user=user)
        env.update(FLASHBAKE_TIMINGS="1", FLASHBAKE_OFFLINE="1")
        (ref,) = (seed / "v2/bases").iterdir()
        base = json.loads(ref.read_text())
        result["bases"][base_name] = base
        layers = {d["digest"].split(":")[1] for d in base["layers"]}
        expected = layers | {base["config"]["digest"].split(":")[1]}
        for name in names:
            ctx = work / name
            bench.fixture(ctx, name)
            row = {
                "base": base_name,
                "dockerfile": (ctx / "Dockerfile").read_text(),
                "policies": {p: {"build_ms": [], "tmpfs": []} for p in POLICIES},
                "unpack_ms": [],
            }
            result["cases"][name] = row
            dest = work / "image.tar"
            for i in range(options.runs):
                offset = i % len(POLICIES)
                for policy in POLICIES[offset:] + POLICIES[:offset]:
                    item = row["policies"][policy]
                    with tempfile.TemporaryDirectory(dir=work) as folder:
                        os.chown(folder, user.pw_uid, user.pw_gid)
                        cache = Path(folder) / "v2"
                        for d in ("bases", "blobs/sha256"):
                            (cache / d).mkdir(parents=True)
                            for path in (seed / "v2" / d).iterdir():
                                os.link(path, cache / d / path.name)
                        for d in (
                            cache,
                            cache / "bases",
                            cache / "blobs",
                            cache / "blobs/sha256",
                        ):
                            os.chown(d, user.pw_uid, user.pw_gid)
                        current = dict(env, FLASHBAKE_CACHE=folder)
                        if policy == "disk":
                            current["FLASHBAKE_SNAPSHOTTER"] = "disk"
                        if policy == "64_mib":
                            current["FLASHBAKE_TMPFS_MIB"] = "64"
                        if policy == "unpacked":
                            elapsed, _, logs = bench.run(
                                [BINARY, "pull", "--unpack", base_name],
                                env=current,
                                user=user,
                            )
                            row["unpack_ms"].append(elapsed)
                            assert {
                                p.name for p in (cache / "snapshots").iterdir()
                            } == layers
                            assert {
                                p.name for p in (cache / "indexes").iterdir()
                            } == layers
                            for d in ["images", "steps", "work"]:
                                assert not any((cache / d).iterdir())
                            assert not (cache / "mounts").exists()
                        else:
                            assert {p.name for p in cache.iterdir()} == {
                                "bases",
                                "blobs",
                            }
                        assert {
                            p.name for p in (cache / "blobs/sha256").iterdir()
                        } == expected
                        argv = [
                            BINARY,
                            "build",
                            "--network=none",
                            "--provenance=false",
                            "--progress=plain",
                            "-t",
                            bench.TAG,
                            "-o",
                            f"type=oci,dest={dest},compression=gzip",
                            ctx,
                        ]
                        with record_peak(driver, item):
                            ms, _, logs = bench.run(argv, env=current, user=user)
                        assert "CACHED" not in logs and "BUILT" in logs
                        if i == 0:
                            item["trace"] = logs.replace(str(work), "$WORK")
                        item["build_ms"].append(ms)
                        usage = re.search(r"snapshot tmpfs used (\d+) bytes", logs)
                        limit = re.search(r"snapshot tmpfs limit (\d+) MiB", logs)
                        if name != "copy" and policy == "disk":
                            assert limit and int(limit[1]) == 0 and not usage
                            assert "snapshot on disk" in logs
                        elif name != "copy":
                            assert usage and limit
                        item["tmpfs"].append(
                            {
                                "limit_mib": int(limit[1]) if limit else 0,
                                "allocated_bytes": int(usage[1]) if usage else 0,
                                "disk_snapshots": logs.count("snapshot on disk"),
                            }
                        )
                        archive = bench.digest(dest.read_bytes())
                        if "archive_digest" not in row:
                            decoded = bench.verify(dest, base)
                            row["config_and_files_digest"] = bench.digest(
                                json.dumps(decoded, sort_keys=True).encode()
                            )
                            row["archive_digest"] = archive
                        # Every byte, including archive headers and all compressed layers, must match.
                        assert archive == row["archive_digest"]
                        dest.unlink()
            for item in row["policies"].values():
                item["summary"] = bench.summary(item["build_ms"])
            row["unpack_summary"] = bench.summary(row["unpack_ms"])
            print(
                name, {k: v["summary"] for k, v in row["policies"].items()}, flush=True
            )
            options.out.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--user", required=True)
    parser.add_argument("--runs", type=int, default=20)
    parser.add_argument(
        "--cgroup-peaks",
        action="store_true",
        help="measure new memory charges inside a delegated cgroup v2 service",
    )
    parser.add_argument(
        "--out", type=Path, default=ROOT / "target/linux-amd64-memory.json"
    )
    opts = parser.parse_args()
    account = pwd.getpwnam(opts.user)
    if (
        not __debug__
        or os.getuid()
        or not account.pw_uid
        or platform.machine() != "x86_64"
        or opts.runs < 1
    ):
        parser.error(
            "Use a disposable amd64 Linux lab as root, pass an ordinary --user, keep assertions enabled"
        )
    with tempfile.TemporaryDirectory(dir="/var/tmp", prefix="rv-memory-") as directory:
        os.chown(directory, account.pw_uid, account.pw_gid)
        measure(opts, Path(directory), account)
