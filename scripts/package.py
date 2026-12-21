#!/usr/bin/env python3
"""Package already built Linux binaries and a clean source tree."""

import argparse
import gzip
import hashlib
import io
import json
import shutil
import tarfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "dist"


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sources():
    for tree in ("src", "tests", "examples", "scripts", "benchmarks", "ci", "docs"):
        for path in sorted((ROOT / tree).rglob("*")):
            if (
                path.is_file()
                and "__pycache__" not in path.parts
                and path.name != ".DS_Store"
            ):
                yield path.relative_to(ROOT)
    for name in (
        ".gitignore",
        "Cargo.toml",
        "Cargo.lock",
        "README.md",
        "README.fr.md",
        "LICENSE",
        "NOTICE",
        "CONTRIBUTING.md",
        "SECURITY.md",
    ):
        yield Path(name)


def pack(stem, binary=None):
    target = DIST / f"{stem}.tar.gz"
    files = list(sources())
    if binary:
        with binary.open("rb") as stream:
            header = stream.read(20)
        if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != b">\x00":
            raise ValueError(f"{binary} must be a Linux x86-64 ELF binary")
        files = [
            p
            for p in files
            if p.parts[0]
            in (
                "examples",
                "README.md",
                "README.fr.md",
                "LICENSE",
                "NOTICE",
                "benchmarks",
                "ci",
                "docs",
            )
            or (p.parts[0] == "scripts" and p.name != "package.py")
        ]
    with (
        target.open("wb") as stream,
        gzip.GzipFile(
            fileobj=stream, filename="", mode="wb", mtime=0, compresslevel=6
        ) as compressed,
        tarfile.open(fileobj=compressed, mode="w:") as archive,
    ):

        def add(source, destination, executable=False):
            entry = tarfile.TarInfo(f"{stem}/{destination}")
            entry.mode = 0o755 if executable else 0o644
            data = source.read_bytes()
            entry.size = len(data)
            archive.addfile(entry, io.BytesIO(data))

        if binary:
            add(binary, "bin/flashbake", True)
            alias = tarfile.TarInfo(f"{stem}/shim/docker")
            alias.type = tarfile.SYMTYPE
            alias.mode = 0o777
            alias.linkname = "../bin/flashbake"
            archive.addfile(alias)
        for rel in files:
            add(
                ROOT / rel,
                rel,
                rel.parts[0] in ("scripts", "ci") and rel.suffix in (".py", ".sh"),
            )
    with tarfile.open(target) as packed:
        if binary:
            assert packed.getmember(f"{stem}/shim/docker").linkname == "../bin/flashbake"
            assert packed.extractfile(f"{stem}/bin/flashbake").read() == binary.read_bytes()
        else:
            assert (
                packed.extractfile(f"{stem}/Cargo.lock").read()
                == (ROOT / "Cargo.lock").read_bytes()
            )
    print(target)
    return target


def include_builder(image, binary):
    """Verify the optional CI image before adding it to the release set."""
    with tarfile.open(image, "r:") as archive:

        def blob(desc):
            name = "blobs/" + desc["digest"].replace(":", "/")
            data = archive.extractfile(name).read()
            if (
                len(data) != desc["size"]
                or "sha256:" + hashlib.sha256(data).hexdigest() != desc["digest"]
            ):
                raise ValueError(f"Bad OCI descriptor for {name}")
            return data

        (desc,) = json.load(archive.extractfile("index.json"))["manifests"]
        manifest = json.loads(blob(desc))
        config = json.loads(blob(manifest["config"]))
        if (config["os"], config["architecture"], config["config"]["User"]) != (
            "linux",
            "amd64",
            "1000:1000",
        ):
            raise ValueError("Unexpected builder platform or user")
        installed = None
        for layer in manifest["layers"]:
            with tarfile.open(fileobj=io.BytesIO(blob(layer)), mode="r|gz") as contents:
                for entry in contents:
                    if entry.name.removeprefix("./") == "usr/local/bin/flashbake":
                        installed = contents.extractfile(entry).read()
        if installed != binary.read_bytes():
            raise ValueError(
                "The CI image must contain the measured release executable"
            )

    dest = DIST / "flashbake-builder-linux-amd64.tar"
    if image.resolve() != dest.resolve():
        shutil.copyfile(image, dest)
    print(dest)
    return dest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gnu", type=Path, default=ROOT / "target/release/flashbake")
    parser.add_argument(
        "--builder", type=Path, help="CI archive from package-builder.sh"
    )
    parser.add_argument(
        "--musl",
        type=Path,
        default=ROOT / "target/x86_64-unknown-linux-musl/release/flashbake",
    )
    opts = parser.parse_args()
    DIST.mkdir(exist_ok=True)
    records = sorted((ROOT / "benchmarks").glob("linux-amd64-*.json"))
    for record in records:
        meta = json.loads(record.read_text())["environment"]
        if meta["flashbake_binary"] != f"sha256:{sha(opts.gnu)}":
            raise ValueError(f"{record.name} refers to a different measured executable")
    files = [
        pack("flashbake-linux-amd64", opts.gnu),
        pack("flashbake-linux-amd64-musl", opts.musl),
        pack("flashbake-source"),
    ]
    if opts.builder:
        files.append(include_builder(opts.builder, opts.gnu))
    (DIST / "SHA256SUMS").write_text("".join(f"{sha(p)}  {p.name}\n" for p in files))


if __name__ == "__main__":
    main()
