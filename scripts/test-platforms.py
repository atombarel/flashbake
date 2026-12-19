#!/usr/bin/env python3
"""Check real image content against exported platform declarations without RUN."""

import argparse
import json
import os
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLASHBAKE_BIN", ROOT / "target/release/flashbake")).resolve()
# ELF class, byte order, e_machine
ELF = {
    "linux/arm/v7": (1, 1, 40),
    "linux/386": (1, 1, 3),
    "linux/ppc64le": (2, 1, 21),
    "linux/s390x": (2, 2, 22),
    "linux/riscv64": (2, 1, 243),
    "linux/arm64": (2, 1, 183),
    "linux/amd64": (2, 1, 62),
}


def linux(root, run):
    platforms = ",".join(ELF)
    run("pull", "--platform", platforms, "--no-unpack", "alpine:3.22", online=True)
    (root / "input/Dockerfile").write_text(
        """FROM alpine:3.22 AS base
FROM scratch
ARG TARGETARCH
ARG TARGETVARIANT
ARG TARGETPLATFORM
COPY --from=base /bin/busybox /bin/busybox
COPY <<END /built-for
$TARGETPLATFORM $TARGETARCH $TARGETVARIANT
END
"""
    )
    run(
        "build",
        "--platform",
        platforms,
        "-t",
        "sample:alpine",
        "-o",
        "type=oci,dest=alpine.tar",
        "-o",
        "type=local,dest=dist",
        "input",
    )
    run("load", "-i", "alpine.tar", store="fresh")
    index = json.loads(run("inspect", "sample:alpine", store="fresh"))
    pending = dict(ELF)
    for entry in index["manifests"]:
        p = entry["platform"]
        arch = p["architecture"]
        variant = p.get("variant", "")
        target = "/".join(filter(None, (p["os"], arch, variant)))
        dest = root / "dist" / target.replace("/", "_")
        marker = (dest / "built-for").read_text().strip()
        assert marker == f"{target} {arch} {variant}".strip(), (p, marker)
        with (dest / "bin/busybox").open("rb") as f:
            header = f.read(20)
        assert header[:4] == b"\x7fELF", (p, header)
        byte_order = "little" if header[5] == 1 else "big"
        actual = (header[4], header[5], int.from_bytes(header[18:20], byte_order))
        expected = pending.pop(target)
        assert actual == expected, (p, actual, expected)
    assert not pending, pending
    print("All seven Linux platforms matched BusyBox ELF headers and automatic ARGs")


def windows(root, run):
    base = "mcr.microsoft.com/windows/nanoserver:ltsc2022"
    run("pull", "--platform", "windows/amd64", "--no-unpack", base, online=True)
    (root / "input/hello").write_text("hello")
    (root / "input/Dockerfile").write_text(
        r"""# escape=`
FROM mcr.microsoft.com/windows/nanoserver:ltsc2022
WORKDIR C:\app
COPY hello .\
"""
    )
    run("build", "--platform", "windows/amd64", "-t", "sample:windows", "input")
    config = json.loads(run("inspect", "sample:windows"))
    version = config["os.version"]
    assert config["os"] == "windows" and version
    (root / "input/Dockerfile").write_text(
        r"""# escape=`
ARG WINDOWS
FROM --platform=$WINDOWS sample:windows AS win
FROM scratch
COPY --from=win C:\app\hello /message
COPY --from=win C:\Windows\System32\cmd.exe /cmd.exe
"""
    )
    run(
        "build",
        "--build-arg",
        f"WINDOWS=windows/amd64@{version}",
        "-o",
        "files",
        "input",
    )
    assert (root / "files/message").read_text() == "hello"
    binary = (root / "files/cmd.exe").read_bytes()
    offset = int.from_bytes(binary[60:64], "little")
    assert binary[:2] == b"MZ" and binary[offset : offset + 6] == b"PE\0\0\x64\x86"
    print(f"Nano Server {version} matched the requested version and PE machine type")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--windows", action="store_true", help="also pull Windows Nano Server"
    )
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        root = Path(work)
        (root / "input").mkdir()

        def run(*cmd, store="store", online=False):
            env = dict(
                os.environ, FLASHBAKE_ENGINE="native", FLASHBAKE_CACHE=str(root / store)
            )
            if not online:
                env["FLASHBAKE_OFFLINE"] = "1"
            return subprocess.check_output([BIN, *cmd], cwd=root, env=env)

        linux(root, run)
        if args.windows:
            windows(root, run)


if __name__ == "__main__":
    main()
