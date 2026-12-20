#!/usr/bin/env python3
"""Verify the pushed COPY fixture directly against a disposable HTTP registry."""
import argparse
import gzip
import hashlib
import json
import tarfile
import urllib.request


class Reader:
    def __init__(self, stream):
        self.stream = stream
        self.sha = hashlib.sha256()
        self.size = 0

    def read(self, size=-1):
        block = self.stream.read(size)
        self.sha.update(block)
        self.size += len(block)
        return block

    def finish(self):
        while self.read(1024 * 1024):
            pass
        return "sha256:" + self.sha.hexdigest()


def manifest(image):
    repo, tag = image.rsplit(":", 1)
    url = "http://" + repo.replace("/", "/v2/", 1)
    req = urllib.request.Request(url + "/manifests/" + tag,
                                 headers={"Accept": "application/vnd.oci.image.manifest.v1+json"})
    with urllib.request.urlopen(req) as response:
        reader = Reader(response)
        body = json.loads(reader.read())
        digest = reader.finish()
        assert digest == response.headers["Docker-Content-Digest"]
        print(image, digest)
    return url, body


def verify(image, base, owner):
    url, body = manifest(image)
    assert body["layers"][:-2] == base["layers"]
    config = body["config"]
    with urllib.request.urlopen(url + "/blobs/" + config["digest"]) as response:
        reader = Reader(response)
        data = json.loads(reader.read())
        assert reader.finish() == config["digest"] and reader.size == config["size"]
    assert data["config"]["User"] == "10001:10001"
    diffs = data["rootfs"]["diff_ids"]
    assert len(diffs) == len(body["layers"])
    for i, layer in enumerate(body["layers"]):
        with urllib.request.urlopen(url + "/blobs/" + layer["digest"]) as response:
            compressed = Reader(response)
            raw = Reader(gzip.GzipFile(fileobj=compressed))
            if i >= len(base["layers"]):
                deps = i == len(base["layers"])
                count = 0
                dependencies = 0
                with tarfile.open(fileobj=raw, mode="r|", bufsize=1024 * 1024) as archive:
                    for member in archive:
                        assert (member.uid, member.gid) == (owner, owner), member.name
                        assert member.mtime == 0
                        if member.name.startswith("app/node_modules/"):
                            dependencies += 1
                        elif deps:
                            assert member.name == "app/node_modules", member.name
                        if member.isfile():
                            if member.name in ("app/server.js", "app/node_modules/bench-version", "app/node_modules/lib/index.js"):
                                assert member.mode == 0o644, member.name
                            count += 1
                assert count > 0 and dependencies > 0
                print("regular files", count, "uid/gid", owner)
            assert raw.finish() == diffs[i]
            assert compressed.finish() == layer["digest"] and compressed.size == layer["size"]
            print(layer["digest"], compressed.size, raw.size)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base")
    parser.add_argument("image")
    parser.add_argument("--owner", type=int, default=0)
    args = parser.parse_args()
    verify(args.image, manifest(args.base)[1], args.owner)
