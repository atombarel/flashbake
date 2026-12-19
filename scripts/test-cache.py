#!/usr/bin/env python3
"""Exercise remote cache transports against private, in-process HTTP fixtures."""

import json
import os
import subprocess
import tempfile
import threading
import xml.etree.ElementTree as ET
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLASHBAKE_BIN", ROOT / "target/release/flashbake")).resolve()


def check():
    objects, finished, parts = {}, {}, {}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def respond(self, code, body=b""):
            self.send_response(code)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def data(self):
            return self.rfile.read(int(self.headers["Content-Length"]))

        def do_POST(self):
            assert self.path.startswith("/twirp/github.actions.results.api.v1.CacheService/")
            assert self.headers["Authorization"] == "Bearer test-token"
            method = self.path.rsplit("/", 1)[1]
            data = json.loads(self.data())
            key = data["key"]
            assert data["version"] and key.startswith("flashbake-")
            payload = {"ok": True}
            signed = f"{addr}/azure/{key}?sig=signed-object-secret"
            if method == "CreateCacheEntry":
                assert key not in finished
                payload["signed_upload_url"] = signed
            elif method == "FinalizeCacheEntryUpload":
                assert data["size_bytes"] == len(objects["/azure/" + key])
                finished[key] = signed
                payload["entry_id"] = str(len(finished))
            else:
                assert method == "GetCacheEntryDownloadURL"
                payload["ok"] = False
                for candidate in reversed(finished):
                    if candidate.startswith(data["restore_keys"][0]):
                        payload.update(ok=True, signed_download_url=finished[candidate])
                        break
            self.respond(200, json.dumps(payload).encode())

        def object(self):
            assert not self.headers.get("Authorization")
            url = urlsplit(self.path)
            params = parse_qs(url.query)
            if url.path.startswith("/cache-test/"):
                assert params["X-Amz-Algorithm"] == ["AWS4-HMAC-SHA256"]
                assert params["X-Amz-Credential"][0].startswith("example/")
                assert params["X-Amz-Security-Token"] == ["temporary-token"]
                assert params["X-Amz-Signature"]
            else:
                assert url.path.startswith("/azure/")
                assert params["sig"] == ["signed-object-secret"]
            return url.path, params

        def do_GET(self):
            path, _ = self.object()
            if path in objects:
                self.respond(200, objects[path])
            else:
                self.respond(404)

        do_HEAD = do_GET

        def do_PUT(self):
            path, params = self.object()
            body = self.data()
            if params.get("comp") == ["block"]:
                parts[(path, params["blockid"][0])] = body
            elif params.get("comp") == ["blocklist"]:
                ids = [node.text for node in ET.fromstring(body)]
                objects[path] = b"".join(parts[(path, i)] for i in ids)
            else:
                if path.startswith("/azure/"):
                    assert self.headers["x-ms-blob-type"] == "BlockBlob"
                objects[path] = body
            self.respond(201)

    with (
        ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server,
        tempfile.TemporaryDirectory() as tmp,
    ):
        addr = f"http://127.0.0.1:{server.server_port}"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        root = Path(tmp)
        app = root / "app"
        app.mkdir()
        (app / "Dockerfile").write_text("FROM scratch\nCOPY source /input\n")
        env = dict(
            os.environ,
            FLASHBAKE_ENGINE="native",
            FLASHBAKE_OFFLINE="0",
            ACTIONS_RUNTIME_TOKEN="test-token",
            ACTIONS_RESULTS_URL=addr,
            AWS_ACCESS_KEY_ID="example",
            AWS_SECRET_ACCESS_KEY="fake-secret",
            AWS_SESSION_TOKEN="temporary-token",
            NO_PROXY="127.0.0.1",
        )
        s3 = f"type=s3,bucket=cache-test,region=eu-west-1,endpoint_url={addr},use_path_style=true,prefix=objects/"
        gha = "type=gha,scope=private,version=2"

        def run(cache, *args):
            result = subprocess.run(
                [BIN, "build", "-o", "type=cacheonly", *args, app],
                check=False,
                cwd=root,
                env=dict(env, FLASHBAKE_CACHE=cache),
                capture_output=True,
                text=True,
                timeout=40,
            )
            assert result.returncode == 0, result.stderr
            assert not any(
                token in result.stderr
                for token in ("test-token", "fake-secret", "signed-object-secret")
            )
            return result.stderr

        for i, size in enumerate((20, 9 * 1024 * 1024)):
            (app / "source").write_bytes(os.urandom(size))
            run("origin", "--cache-to", s3, "--cache-to", gha)
            for backend, source in [("s3", s3), ("gha", gha)]:
                logs = run(f"{backend}-{i}", "--cache-from", source)
                assert "CACHED COPY" in logs, logs
        assert len(parts) == 2, "large GHA blob did not use block upload"
        assert "/cache-test/objects/manifests/flashbake/index.json" in objects
        server.shutdown()
        thread.join()
    print("S3 and GitHub Actions v2 cache fixtures passed")


if __name__ == "__main__":
    check()
