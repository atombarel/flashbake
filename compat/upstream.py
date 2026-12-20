"""One verified release archive per project, shared by both builders."""

import hashlib
import json
import shutil
import subprocess
import tarfile
from pathlib import Path

HERE = Path(__file__).parent
PROJECTS = json.loads((HERE / "projects.json").read_text())


OFFICIAL = json.loads((HERE / "services.json").read_text())
PROJECTS.update(OFFICIAL)


def unpack(source, folder):
    folder.mkdir()
    archive = folder / "source.tar.gz"
    url = f"https://codeload.github.com/{source['repo']}/tar.gz/{source['ref']}"
    download(url, archive, source["sha256"])
    with tarfile.open(archive) as tar:
        tar.extractall(folder, filter="data")
    archive.unlink()
    (root,) = folder.iterdir()
    if not root.is_dir() or root.is_symlink():
        raise ValueError("invalid project root")
    return root


def download(url, archive, digest):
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
        if hashlib.file_digest(f, "sha256").hexdigest() != digest:
            raise ValueError(f"source checksum mismatch: {url}")


def prepare_release(name, project, tmp, root, platform):
    release = project["release"]
    arch = platform.split("/")[1]
    archive = tmp / "release.tar.gz"
    download(release["url"].format(arch=arch), archive, release[arch])
    if name == "official-grafana":
        archive.rename(root / archive.name)
    elif name == "official-prometheus":
        dest = root / ".build" / f"linux-{arch}"
        dest.mkdir(parents=True, exist_ok=True)
        version = project["ref"].removeprefix("v")
        with tarfile.open(archive) as tar:
            for binary in ("prometheus", "promtool"):
                member = tar.getmember(f"prometheus-{version}.linux-{arch}/{binary}")
                if not member.isfile():
                    raise ValueError(f"invalid release binary: {binary}")
                with tar.extractfile(member) as src, (dest / binary).open("wb") as out:
                    shutil.copyfileobj(src, out)
                (dest / binary).chmod(0o755)
    else:
        raise ValueError(f"unknown release layout: {name}")


def prepare(name, tmp, platform):
    project = PROJECTS[name]
    root = unpack(project, tmp / "source")
    root = root / project.get("context", "")
    if "release" in project:
        prepare_release(name, project, tmp, root, platform)
    if "theme" in project:
        theme = unpack(project["theme"], tmp / "theme")
        (root / "realworld").rmdir()
        theme.rename(root / "realworld")
    if not project["original"]:
        dest = root / "Dockerfile"
        dest.unlink(missing_ok=True)
        shutil.copyfile(HERE / "projects" / (name + ".Dockerfile"), dest)
    if not (root / "Dockerfile").is_file():
        raise ValueError("missing Dockerfile")
    return root
