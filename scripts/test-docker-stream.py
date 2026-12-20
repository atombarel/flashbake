#!/usr/bin/env python3
"""Rootless Linux test for the Engine socket, using busybox-static and zstd."""

import gzip
import hashlib
import io
import json
import os
import platform
import random
import shutil
import subprocess
import tarfile
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from socketserver import ThreadingUnixStreamServer

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLASHBAKE_BIN", ROOT / "target/release/flashbake")).resolve()
MEDIA = "application/vnd.oci.image."


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def pack(files):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as archive:
        for name, data in files.items():
            entry = tarfile.TarInfo(name)
            entry.mode = 0o755
            entry.size = len(data)
            archive.addfile(entry, io.BytesIO(data))
    return buf.getvalue()


def fixture(expand=False):
    files = {}

    def add(data, kind):
        key = digest(data)
        files["blobs/sha256/" + key[7:]] = data
        return {"digest": key, "size": len(data), "mediaType": MEDIA + kind}

    rng = random.Random(12)
    raw = []
    for name in ("plain", "gz", "zstd"):
        items = {name: rng.randbytes(1024 * 1024)}
        if expand and name == "zstd":
            items["expanded"] = bytes(8 * 1024 * 1024)
        if name == "plain":
            items["bin/sh"] = Path(shutil.which("busybox")).read_bytes()
        raw.append(pack(items))
    layers = [
        add(raw[0], "layer.v1.tar"),
        add(gzip.compress(raw[1], mtime=0), "layer.v1.tar+gzip"),
        add(subprocess.check_output(["zstd", "-qc"], input=raw[2]), "layer.v1.tar+zstd"),
    ]
    config = {
        "os": "linux",
        "architecture": {"x86_64": "amd64", "aarch64": "arm64"}[platform.machine()],
        "config": {},
        "rootfs": {"type": "layers", "diff_ids": [digest(data) for data in raw]},
    }
    manifest = {
        "schemaVersion": 2,
        "mediaType": MEDIA + "manifest.v1+json",
        "config": add(json.dumps(config).encode(), "config.v1+json"),
        "layers": layers,
    }
    desc = add(json.dumps(manifest).encode(), "manifest.v1+json")
    # Send the manifest after the layers, as the daemon is allowed to do.
    files["index.json"] = json.dumps({"schemaVersion": 2, "manifests": [desc]}).encode()
    return files, desc["digest"], [d["digest"][7:] for d in layers]


def check(work, mode):
    files, base, layers = fixture()
    if mode == "corrupt":
        key = "blobs/sha256/" + layers[1]
        bad = bytearray(files[key])
        bad[4] ^= 1  # valid gzip, wrong digest
        files[key] = bad
    archive = pack(files)
    calls = []
    uploads = []
    connections = []

    class Engine(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def respond(self, data=b""):
            calls.append(self.path)
            connections.append(self.connection)
            self.send_response(200)
            if "/get?platform=" in self.path:
                self.send_header("Connection", "close")
            self.send_header("Api-Version", "1.52")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            try:
                self.wfile.write(data)
            except BrokenPipeError:
                pass

        def do_HEAD(self):
            if mode == "small":
                # Close without advertising it to exercise stale-connection recovery.
                self.close_connection = True
            self.respond()

        def do_GET(self):
            if "/get?platform=" in self.path:
                self.respond(archive)
            elif self.path.endswith("/json"):
                key = uploads[-1] if uploads and "child" in self.path else base
                self.respond(json.dumps({"Id": key}).encode())
            else:
                self.send_error(404)

        def do_POST(self):
            data = self.rfile.read(int(self.headers["Content-Length"]))
            with tarfile.open(fileobj=io.BytesIO(data)) as tar:
                info = json.load(tar.extractfile("index.json"))["manifests"][0]
                uploads.append(info["digest"])
                body = json.load(tar.extractfile("blobs/sha256/" + info["digest"][7:]))
                layer = body["layers"][-1]
                assert layer["mediaType"] == MEDIA + "layer.v1.tar"
                blob = tar.extractfile("blobs/sha256/" + layer["digest"][7:]).read()
                assert digest(blob) == layer["digest"]
            self.respond(b'{"stream":"Loaded"}\n')

    cache = work / mode
    socket = str(work / (mode + ".sock"))
    env = dict(os.environ, DOCKER_HOST="unix://" + socket, FLASHBAKE_ENGINE="native",
               FLASHBAKE_OFFLINE="1", FLASHBAKE_TIMINGS="1", FLASHBAKE_CACHE=str(cache),
               FLASHBAKE_TMPFS_MIB="1" if mode == "small" else "96")
    for key in ("DOCKER_CONTEXT", "DOCKER_API_VERSION", "DOCKER_DEFAULT_PLATFORM",
                "FLASHBAKE_SNAPSHOTTER"):
        env.pop(key, None)
    with ThreadingUnixStreamServer(socket, Engine) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.02,))
        thread.start()
        try:
            run = subprocess.run(
                [work / "docker", "build", "--no-cache", "--network=none", "-q",
                 "-t", "child:test", work / "context"],
                env=env, capture_output=True, timeout=30, text=True,
            )
        finally:
            server.shutdown()
            thread.join()
    assert calls.count("/_ping") == 1, (calls, run.stderr)
    assert len(connections) >= 3 and connections[1] is connections[2], calls
    assert (connections[0] is connections[1]) == (mode != "small")
    store = cache / "v2"
    if mode == "corrupt":
        assert run.returncode and "corrupt Docker layer" in run.stderr, run.stderr
        for folder in ("blobs/sha256", "snapshots", "indexes"):
            assert not (store / folder / layers[1]).exists()
        assert not uploads
    else:
        assert run.returncode == 0, run.stderr
        assert uploads == [run.stdout.strip()], (uploads, calls, run.stdout, run.stderr)
        assert run.stderr.count("snapshot during Docker transfer") == (3 if mode == "stream" else 0), run.stderr
        for key in layers:
            assert (store / "indexes" / key).is_file()
            assert (store / "snapshots" / key).is_dir() == (mode == "small")
    print("Docker", mode, "passed")


def check_registry(work):
    # A tag missing in the daemon must still stream from the registry.
    # The compressed zstd fits the smaller quota, its extracted content does not.
    files, manifest, layers = fixture(expand=True)

    class Missing(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_HEAD(self):
            self.send_response(200)
            self.send_header("Api-Version", "1.52")
            self.end_headers()

        def do_GET(self):
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()

    class Registry(Missing):
        def do_GET(self):
            if self.path == "/v2/":
                content, kind = b"{}", "application/json"
            elif "/manifests/" in self.path:
                content = files["blobs/sha256/" + manifest[7:]]
                kind = MEDIA + "manifest.v1+json"
            elif "/blobs/" in self.path:
                content = files["blobs/sha256/" + self.path.split(":")[-1]]
                kind = "application/octet-stream"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(content)))
            self.send_header("Docker-Content-Digest", digest(content))
            self.end_headers()
            self.wfile.write(content)

    socket = str(work / "missing.sock")
    with ThreadingUnixStreamServer(socket, Missing) as engine, \
            ThreadingHTTPServer(("127.0.0.1", 0), Registry) as registry:
        threads = [threading.Thread(target=s.serve_forever, args=(0.02,))
                   for s in (engine, registry)]
        for thread in threads:
            thread.start()
        try:
            ctx = work / "context"
            (ctx / "Dockerfile").write_text(
                f"FROM 127.0.0.1:{registry.server_port}/demo:v1\n"
                "RUN test -s /expanded && test -s /plain && test -s /gz && test -s /zstd\n"
            )
            for limit in (96, 6):
                cache = work / f"registry-{limit}"
                env = {k: v for k, v in os.environ.items()
                       if not k.startswith(("FLASHBAKE_", "DOCKER_"))}
                env.update(DOCKER_HOST="unix://" + socket, NO_PROXY="127.0.0.1",
                           FLASHBAKE_ENGINE="native", FLASHBAKE_CACHE=str(cache),
                           FLASHBAKE_TIMINGS="1", FLASHBAKE_TMPFS_MIB=str(limit))
                run = subprocess.run(
                    [work / "docker", "build", "--no-cache", "--network=none",
                     "-o", "type=cacheonly", ctx], env=env, text=True,
                    capture_output=True, timeout=30,
                )
                assert run.returncode == 0, run.stderr
                assert run.stderr.count("snapshot during registry transfer") == 3, run.stderr
                store = cache / "v2"
                assert all((store / "indexes" / key).exists() for key in layers)
                assert (store / "snapshots" / layers[2]).exists() == (limit == 6), run.stderr
                assert not list((store / "work").iterdir())
        finally:
            engine.shutdown()
            registry.shutdown()
            for thread in threads:
                thread.join()
    print("Docker registry fallback passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=os.getenv("TMPDIR", "/var/tmp")) as tmp:
        work = Path(tmp)
        (work / "docker").symlink_to(BIN)
        (work / "context").mkdir()
        (work / "context/Dockerfile").write_text(
            "FROM local:test\nRUN test -s /plain && test -s /gz && test -s /zstd && echo ok >/done\n"
        )
        for mode in ("stream", "small", "corrupt"):
            check(work, mode)
        check_registry(work)
