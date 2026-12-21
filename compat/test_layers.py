import io
import json
import tarfile
import tempfile
import unittest
from pathlib import Path

from layers import changed_scope
from run import manifest


def add(tar, name, data=b""):
    item = tarfile.TarInfo(name)
    item.size = len(data)
    tar.addfile(item, io.BytesIO(data))


class LayerTests(unittest.TestCase):
    def test_skip_common_layers_and_compare_visible_descendants(self):
        with tempfile.TemporaryDirectory() as work:
            folder = Path(work)
            sides = []
            for n, names in enumerate([["etc/.wh.old", "app/.wh..wh..opq"], ["bin/new"]]):
                path = folder / str(n)
                blob = io.BytesIO()
                with tarfile.open(fileobj=blob, mode="w:gz") as layer:
                    for name in names:
                        add(layer, name)
                with tarfile.open(path, "w") as image:
                    add(image, "manifest.json", json.dumps([{"Layers": ["base", "top"]}]).encode())
                    add(image, "base", b"never decoded")
                    add(image, "top", blob.getvalue())
                sides.append({"ids": ["shared", str(n)], "layers": path})
            exact, trees, skip = changed_scope(*sides)
            self.assertEqual((exact, trees, skip), ({"/bin/new"}, {"/app", "/etc/old"}, 1))
            root = folder / "root"
            with tarfile.open(root, "w") as tar:
                for path in [
                    "bin/new",
                    "app/file",
                    "app/scoped",
                    "apple/ignored",
                    "etc/old/child",
                    "etc/other",
                ]:
                    add(tar, path)
            self.assertEqual(
                set(manifest(root, ("/app/scoped",), exact=exact, trees=trees)),
                {"/bin/new", "/app/file", "/etc/old/child"},
            )
