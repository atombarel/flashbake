#!/usr/bin/env python3
"""Check remote max-mode cache compression and the shared image/cache push.

A loopback registry (a `registry` binary, or the registry:2 image through
Docker) sits behind a recording proxy, so the test can count every blob
existence check and upload made by one build.
"""

import collections
import gzip
import http.client
import json
import os
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLASHBAKE_BIN", ROOT / "target/release/flashbake")).resolve()
GZIP = "application/vnd.oci.image.layer.v1.tar+gzip"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait(url, proc=None):
    for _ in range(100):
        try:
            urllib.request.urlopen(url, timeout=1)
            return
        except Exception:
            if proc and proc.poll() is not None:
                break
            time.sleep(0.1)
    raise SystemExit(f"registry at {url} did not start")


def start_registry(work):
    port = free_port()
    binary = shutil.which("docker-registry") or shutil.which("registry")
    if binary:
        config = work / "config.yml"
        config.write_text(
            f"version: 0.1\nstorage:\n  filesystem:\n    rootdirectory: {work}/registry\n"
            f"http:\n  addr: 127.0.0.1:{port}\n"
        )
        proc = subprocess.Popen([binary, "serve", str(config)], stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL)
        stop = proc.terminate
    else:
        cid = subprocess.check_output(
            ["docker", "run", "-d", "--rm", "-p", f"127.0.0.1:{port}:5000", "registry:2"],
            text=True).strip()
        proc = None

        def stop():
            subprocess.run(["docker", "rm", "-f", cid], stdout=subprocess.DEVNULL)
    wait(f"http://127.0.0.1:{port}/v2/", proc)
    return port, stop


def start_proxy(upstream):
    log = []
    lock = threading.Lock()

    class Proxy(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def body(self):
            if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                data = b""
                while True:
                    size = int(self.rfile.readline().split(b";")[0], 16)
                    if size == 0:
                        self.rfile.readline()
                        return data
                    data += self.rfile.read(size)
                    self.rfile.readline()
            return self.rfile.read(int(self.headers.get("Content-Length") or 0))

        def forward(self):
            data = self.body()
            headers = {k: v for k, v in self.headers.items()
                       if k.lower() not in ("transfer-encoding", "content-length", "connection")}
            if data or self.command in ("PUT", "POST", "PATCH"):
                headers["Content-Length"] = str(len(data))
            conn = http.client.HTTPConnection("127.0.0.1", upstream, timeout=60)
            conn.request(self.command, self.path, body=data, headers=headers)
            response = conn.getresponse()
            payload = response.read()
            with lock:
                log.append((self.command, self.path.split("?")[0], response.status, len(data)))
            self.send_response(response.status)
            for k, v in response.getheaders():
                if k.lower() not in ("transfer-encoding", "content-length", "connection"):
                    self.send_header(k, v)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(payload)
            conn.close()

        do_GET = do_HEAD = do_PUT = do_POST = do_PATCH = do_DELETE = forward

    class Server(ThreadingHTTPServer):
        def handle_error(self, *_):
            pass  # Clients drop idle keep-alive connections.

    server = Server(("127.0.0.1", 0), Proxy)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, log


def run(args, env, cwd, ok=True):
    proc = subprocess.run([str(BIN), *args], env=env, cwd=cwd, capture_output=True, text=True)
    if ok and proc.returncode != 0:
        raise SystemExit(f"flashbake {' '.join(args)} failed:\n{proc.stderr}")
    if not ok and proc.returncode == 0:
        raise SystemExit(f"flashbake {' '.join(args)} unexpectedly succeeded")
    return proc.stderr


def fetch(addr, repo, kind, ref, accept=None):
    request = urllib.request.Request(f"http://{addr}/v2/{repo}/{kind}/{ref}")
    if accept:
        request.add_header("Accept", accept)
    with urllib.request.urlopen(request) as response:
        return response.read()


def check(work):
    port, stop = start_registry(work)
    proxy, log = start_proxy(port)
    try:
        addr = f"127.0.0.1:{proxy.server_address[1]}"
        ctx = work / "ctx"
        ctx.mkdir()
        # Compressible, like a Go build cache: the unexported build stage
        # used to be pushed as a plain tar of this size.
        payload = b"".join(b"object %08d: compiled package archive\n" % i for i in range(250_000))
        (ctx / "payload").write_bytes(payload)
        (ctx / "note").write_text("hello\n")
        (ctx / "Dockerfile").write_text(
            "FROM scratch AS build\nCOPY payload /build/payload\nCOPY note /build/note\n"
            "FROM scratch\nCOPY --from=build /build/note /note\n")
        env = {k: v for k, v in os.environ.items()
               if k not in ("DOCKER_HOST", "DOCKER_CONTEXT", "FLASHBAKE_OFFLINE")}
        env.update(FLASHBAKE_ENGINE="native", NO_PROXY="127.0.0.1,localhost",
                   FLASHBAKE_CACHE=str(work / "source"))
        image, cache = f"{addr}/app/img:v1", f"{addr}/app/img:cache"

        run(["build", "-t", image, "--push", "--cache-to",
             f"type=registry,ref={cache},mode=max", "ctx"], env, work)

        manifest = json.loads(fetch(addr, "app/img", "manifests", "cache",
                                    "application/vnd.oci.image.manifest.v1+json"))
        blobs_in_cache = manifest["layers"]
        layers = [d for d in blobs_in_cache if "catalog" not in d["mediaType"]]
        assert len(layers) == 3, blobs_in_cache
        assert all(d["mediaType"] == GZIP for d in layers), layers
        total = sum(d["size"] for d in layers)
        assert total * 10 < len(payload), (total, len(payload))
        records = json.loads(fetch(addr, "app/img", "blobs", manifest["config"]["digest"]))
        assert len(records) == 3 and all(r.get("binding") for r in records.values()), records
        big = max(layers, key=lambda d: d["size"])
        assert gzip.decompress(fetch(addr, "app/img", "blobs", big["digest"])).find(payload) >= 0

        # Both pushes target app/img: one session, each blob checked once.
        heads = collections.Counter(p for m, p, *_ in log if m == "HEAD" and "/blobs/" in p)
        assert heads and max(heads.values()) == 1, heads
        uploads = [p for m, p, *_ in log if m in ("POST", "PUT") and "/blobs/uploads" in p]
        image_manifest = json.loads(fetch(addr, "app/img", "manifests", "v1",
                                          "application/vnd.oci.image.manifest.v1+json"))
        blobs = {d["digest"] for d in [*blobs_in_cache, manifest["config"], image_manifest["config"],
                                       *image_manifest["layers"]]}
        assert len(heads) == len(blobs), (heads, blobs)
        assert len([p for p in uploads if p.endswith("/uploads/")]) <= len(blobs), uploads
        assert not any(d["size"] > len(payload) // 2 for d in layers)

        # A fresh job imports the compressed stage and reads a file out of it.
        (ctx / "Dockerfile").write_text(
            "FROM scratch AS build\nCOPY payload /build/payload\nCOPY note /build/note\n"
            "FROM scratch\nCOPY --from=build /build/note /note\n"
            "COPY --from=build /build/payload /payload\n")
        env["FLASHBAKE_CACHE"] = str(work / "fresh")
        out = run(["build", "--progress=plain", "--cache-from", cache, "-o", "dest", "ctx"],
                  env, work)
        assert "imported 3 cache records" in out, out
        # Stage 0 comes from the cache. A local output uses other layer
        # encodings, so stage 1 copies files out of the imported gzip layers.
        assert "CACHED COPY payload /build/payload" in out, out
        assert "BUILT COPY /build/payload /payload" in out, out
        assert (work / "dest/payload").read_bytes() == payload
        assert (work / "dest/note").read_text() == "hello\n"

        # A failing cache export is skipped only with ignore-error=true.
        dead = f"127.0.0.1:{free_port()}/gone/cache:v1"
        env["FLASHBAKE_CACHE"] = str(work / "source")
        out = run(["build", "-t", f"{addr}/app/img:v2", "--push", "--cache-to",
                   f"type=registry,ref={dead},mode=max,ignore-error=true", "ctx"], env, work)
        assert "cache export skipped" in out, out
        fetch(addr, "app/img", "manifests", "v2", "application/vnd.oci.image.manifest.v1+json")
        run(["build", "-t", f"{addr}/app/img:v3", "--push", "--cache-to",
             f"type=registry,ref={dead},mode=max", "ctx"], env, work, ok=False)
    finally:
        proxy.shutdown()
        stop()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="flashbake-cache-registry-") as tmp:
        check(Path(tmp))
    print("cache registry checks passed")
