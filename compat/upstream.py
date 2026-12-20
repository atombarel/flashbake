"""One verified release archive per project, shared by both builders."""

import hashlib
import json
import shutil
import subprocess
import tarfile
from pathlib import Path

HERE = Path(__file__).parent
PROJECTS = json.loads((HERE / "projects.json").read_text())


def unpack(source, folder):
    folder.mkdir()
    archive = folder / "source.tar.gz"
    url = f"https://codeload.github.com/{source['repo']}/tar.gz/{source['ref']}"
    subprocess.run(
        [
            "curl",
            "-fsSL",
            "--retry",
            "3",
            "--max-time",
            "120",
            "--proto",
            "=https",
            url,
            "-o",
            str(archive),
        ],
        check=True,
        timeout=510,
    )
    with archive.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != source["sha256"]:
            raise ValueError(f"source checksum mismatch: {url}")
    with tarfile.open(archive) as tar:
        tar.extractall(folder, filter="data")
    archive.unlink()
    (root,) = folder.iterdir()
    if not root.is_dir() or root.is_symlink():
        raise ValueError("invalid project root")
    return root


def prepare(name, tmp):
    project = PROJECTS[name]
    root = unpack(project, tmp / "source")
    if "theme" in project:
        theme = unpack(project["theme"], tmp / "theme")
        (root / "realworld").rmdir()
        theme.rename(root / "realworld")
    if not project["original"]:
        dest = root / "Dockerfile"
        dest.unlink(missing_ok=True)
        shutil.copyfile(HERE / "projects" / (name + ".Dockerfile"), dest)
    return root
