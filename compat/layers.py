"""Find paths affected by non-shared image layers without extracting them."""

import json
import tarfile
from pathlib import PurePosixPath


def touched(archive, skip):
    paths = set()
    subtrees = set()
    with tarfile.open(archive) as image:
        with image.extractfile("manifest.json") as config:
            (entry,) = json.load(config)
        for layer in entry["Layers"][skip:]:
            with image.extractfile(layer) as blob, tarfile.open(fileobj=blob, mode="r|*") as tar:
                for item in tar:
                    path = PurePosixPath("/", item.name.lstrip("/"))
                    if path.name == ".wh..wh..opq":
                        subtrees.add(str(path.parent))
                    elif path.name.startswith(".wh."):
                        subtrees.add(str(path.with_name(path.name[4:])))
                    elif path.name:
                        paths.add(str(path))
                        if item.islnk():
                            paths.add("/" + item.linkname.removeprefix("./").lstrip("/"))
    return paths, subtrees


def changed_scope(left, right):
    skip = 0
    for a, b in zip(left["ids"], right["ids"]):
        if a != b:
            break
        skip += 1
    paths, trees = set(), set()
    for side in (left, right):
        if side.get("skip") != skip:
            side["touched"] = touched(side["layers"], skip)
            side["skip"] = skip
        paths.update(side["touched"][0])
        trees.update(side["touched"][1])
    return paths, trees, skip


def categories(diff):
    groups = {}
    for path, (left, right) in diff.items():
        if left is None:
            kind = "added"
        elif right is None:
            kind = "missing"
        elif left[0] != right[0]:
            kind = "type"
        elif left[1:4] != right[1:4]:
            kind = "owner/mode"
        elif left[4] != right[4]:
            kind = "link"
        else:
            kind = "content"
        group = groups.setdefault(kind, {"count": 0, "examples": []})
        group["count"] += 1
        if len(group["examples"]) < 5:
            group["examples"].append(path)
    return groups
