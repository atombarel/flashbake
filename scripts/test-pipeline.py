#!/usr/bin/env python3
"""Exercise out-of-order pulls against a loopback registry, without Docker."""

import gzip
import hashlib
import io
import json
import os
import platform
import random
import subprocess
import tarfile
import tempfile
import threading
import time
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLASHBAKE_BIN", ROOT / "target/release/flashbake")).resolve()
MEDIA = "application/vnd.oci.image."


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def layer(i, large=False):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as archive:
        entry = tarfile.TarInfo("value")
        entry.size = 1
        archive.addfile(entry, io.BytesIO(str(i).encode()))
        if large:
            entry = tarfile.TarInfo("payload")
            entry.size = 1024 * 1024
            archive.addfile(entry, io.BytesIO(random.Random(7).randbytes(entry.size)))
    return buf.getvalue()


def check(mode, cache):
    blobs = {}
    requests = Counter()
    gate = threading.Event()

    def blob(data, kind):
        blobs[digest(data)] = data
        return {"digest": digest(data), "size": len(data), "mediaType": MEDIA + kind}

    # Keep a repeated descriptor in the manifest but fetch its content once.
    streaming = mode in ("stream", "late-corruption", "truncated")
    raw = [layer(i, streaming and i == 0) for i in (0, 1, 2, 3, 4, 1)]
    layers = [blob(gzip.compress(data, mtime=0), "layer.v1.tar+gzip") for data in raw]
    if mode == "invalid-archive":
        layers[0] = blob(b"bad gzip", "layer.v1.tar+gzip")
    if streaming:
        del blobs[layers[2]["digest"]]
        layers[2] = blob(raw[2], "layer.v1.tar")
    first = layers[0]["digest"]
    fifth = layers[4]["digest"]
    if mode == "bad-digest":
        blobs[first] = bytes(len(blobs[first]))
    if mode == "late-corruption":
        # A different (but valid) gzip timestamp changes the digest without
        # invalidating the tar, decompressor checksum or declared length.
        data = bytearray(blobs[first])
        data[4] ^= 1
        blobs[first] = bytes(data)
    config = {
        "os": "linux",
        # No binaries or RUN instructions, so all hosts can use this fixture.
        "architecture": "amd64",
        "config": {},
        "rootfs": {"type": "layers", "diff_ids": [digest(data) for data in raw]},
    }
    manifest = json.dumps(
        {
            "schemaVersion": 2,
            "mediaType": MEDIA + "manifest.v1+json",
            "config": blob(json.dumps(config).encode(), "config.v1+json"),
            "layers": layers,
        }
    ).encode()
    store = cache / "v2"

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            path = self.path
            if path == "/v2/":
                data, kind = b"{}", "application/json"
            elif "/manifests/" in path:
                data, kind = manifest, MEDIA + "manifest.v1+json"
            elif "/blobs/" in path:
                key = path.split("/")[-1]
                requests[key] += 1
                if key == first and mode == "overlap":
                    # A batch barrier or manifest-order wait would deadlock here.
                    target = store / "snapshots" / fifth[7:] / "value"
                    deadline = time.monotonic() + 10
                    while not target.is_file():
                        if time.monotonic() >= deadline:
                            self.send_error(400, "fifth layer was not extracted")
                            return
                        time.sleep(0.01)
                    gate.set()
                data, kind = blobs[key], "application/octet-stream"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Content-Type", kind)
            self.send_header("Docker-Content-Digest", digest(data))
            self.end_headers()
            if streaming and path.endswith(first):
                middle = len(data) // 2
                self.wfile.write(data[:middle])
                self.wfile.flush()
                deadline = time.monotonic() + 8
                # Withhold the tail until we see a partial private extraction.
                while not any((store / "work").glob("*/payload")):
                    if time.monotonic() >= deadline:
                        return
                    time.sleep(0.01)
                if any((store / d / first[7:]).exists()
                       for d in ("snapshots", "indexes", "blobs/sha256")):
                    return
                gate.set()
                if mode == "truncated":
                    return
                data = data[middle:]
            self.wfile.write(data)

    env = dict(
        os.environ,
        FLASHBAKE_ENGINE="native",
        FLASHBAKE_CACHE=str(cache),
        NO_PROXY="127.0.0.1,localhost",
    )
    env.pop("FLASHBAKE_OFFLINE", None)
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        tag = f"127.0.0.1:{server.server_port}/demo:v1"
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            flags = ["--no-unpack"] if mode == "blobs" else []
            run = subprocess.run(
                [BIN, "pull", "--platform=linux/amd64", *flags, tag],
                env=env,
                capture_output=True,
                timeout=30,
                check=False,
            )
        finally:
            server.shutdown()
            thread.join()
    assert not list((store / "work").iterdir())
    if streaming:
        assert gate.is_set(), (mode, run.stderr.decode())
    if mode in ("bad-digest", "invalid-archive", "late-corruption", "truncated"):
        assert run.returncode != 0, mode
        assert not list((store / "bases").iterdir())
        assert not (store / "snapshots" / first[7:]).exists()
        assert not (store / "indexes" / first[7:]).exists()
        if mode != "invalid-archive":
            assert not (store / "blobs/sha256" / first[7:]).exists()
    else:
        assert run.returncode == 0, run.stderr.decode()
        assert requests == Counter(blobs.keys()), requests
        (ref,) = (store / "bases").iterdir()
        assert json.loads(ref.read_text())["layers"] == layers
        snapshots = {p.name for p in (store / "snapshots").iterdir()}
        if mode in ("overlap", "stream"):
            assert gate.is_set()
            assert snapshots == {d["digest"][7:] for d in layers}
            ctx = cache.parent / f"{mode}-ctx"
            ctx.mkdir()
            (ctx / "Dockerfile").write_text(f"FROM {tag}\n")
            out = cache.parent / f"{mode}-out"
            subprocess.run(
                [BIN, "build", "--platform=linux/amd64", "-q", "-o", out, ctx],
                env=dict(env, FLASHBAKE_OFFLINE="1"),
                check=True,
            )
            assert (out / "value").read_text() == "1"
        else:
            assert not snapshots
    print(f"{mode} passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/var/tmp") as tmp:
        cases = ["blobs", "bad-digest"]
        if platform.system() == "Linux":
            # Only a Linux pull populates the snapshotter and unpacks layers.
            cases.extend(["overlap", "invalid-archive", "stream", "late-corruption", "truncated"])
        for case in cases:
            check(case, Path(tmp) / case)
