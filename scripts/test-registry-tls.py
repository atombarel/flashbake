#!/usr/bin/env python3
"""A local mTLS registry verifies host-specific identities and retry boundaries."""

import hashlib
import json
import os
import ssl
import subprocess
import tempfile
import threading
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLASHBAKE_BIN", ROOT / "target/release/flashbake")).resolve()
MEDIA = "application/vnd.oci.image."


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def check(root):
    def openssl(*arguments):
        subprocess.run(["openssl", *arguments], cwd=root, check=True, capture_output=True)

    openssl(
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-x509",
        "-days",
        "1",
        "-keyout",
        "ca.key",
        "-out",
        "ca.crt",
        "-subj",
        "/CN=Flashbake test CA",
    )
    for role, ext in (("server", "serverAuth"), ("client", "clientAuth")):
        openssl(
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            f"{role}.key",
            "-out",
            f"{role}.csr",
            "-subj",
            f"/CN={role}",
        )
        (root / "extensions").write_text(f"extendedKeyUsage={ext}\nsubjectAltName=IP:127.0.0.1\n")
        openssl(
            "x509",
            "-req",
            "-in",
            f"{role}.csr",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            f"{role}.cert",
            "-days",
            "1",
            "-extfile",
            "extensions",
        )
    config = json.dumps(
        {
            "os": "linux",
            "architecture": "arm",
            "variant": "v7",
            "config": {},
            "rootfs": {"type": "layers", "diff_ids": []},
        }
    ).encode()
    manifest = json.dumps(
        {
            "schemaVersion": 2,
            "mediaType": MEDIA + "manifest.v1+json",
            "config": {
                "mediaType": MEDIA + "config.v1+json",
                "digest": digest(config),
                "size": len(config),
            },
            "layers": [],
        }
    ).encode()

    def descriptor(data):
        return {
            "mediaType": json.loads(data)["mediaType"],
            "size": len(data),
            "digest": digest(data),
        }

    def index(*entries):
        return json.dumps(
            {"schemaVersion": 2, "mediaType": MEDIA + "index.v1+json", "manifests": list(entries)}
        ).encode()

    # Platform metadata is optional at both levels. Skip an unrelated branch
    # without fetching it, then use the image config to identify the leaf.
    wrong = {
        **descriptor(manifest),
        "digest": digest(b"other"),
        "platform": {"os": "linux", "architecture": "arm", "variant": "v6"},
    }
    nested = index(
        wrong, {**descriptor(manifest), "platform": {"os": "linux", "architecture": "arm"}}
    )
    outer = index(descriptor(nested))
    counts = Counter()

    class Registry(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            assert self.connection.getpeercert()["subject"][0][0][1] == "client"
            counts[self.path] += 1
            if self.path.rstrip("/") == "/v2":
                status, body, media = 200, b"{}", "application/json"
            elif self.path.endswith("/manifests/latest"):
                if counts[self.path] <= 2:
                    status = 503 if counts[self.path] == 1 else 429
                    body, media = b'{"errors":[]}', "application/json"
                else:
                    status, body, media = 200, manifest, MEDIA + "manifest.v1+json"
            elif self.path.endswith("/manifests/nested"):
                status, body, media = 200, outer, MEDIA + "index.v1+json"
            elif self.path.endswith(digest(nested)):
                status, body, media = 200, nested, MEDIA + "index.v1+json"
            elif self.path.endswith(digest(manifest)):
                status, body, media = 200, manifest, MEDIA + "manifest.v1+json"
            elif self.path.endswith(digest(config)):
                status, body, media = 200, config, "application/octet-stream"
            else:
                status, body, media = 404, b'{"errors":[]}', "application/json"
            self.send_response(status)
            self.send_header("Content-Type", media)
            self.send_header("Docker-Distribution-Api-Version", "registry/2.0")
            self.send_header("Docker-Content-Digest", digest(body))
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
        addr = f"127.0.0.1:{server.server_port}"
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.verify_mode = ssl.CERT_REQUIRED
        tls.load_cert_chain(root / "server.cert", root / "server.key")
        tls.load_verify_locations(root / "ca.crt")
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        certs = root / "certs.d" / addr
        certs.mkdir(parents=True)
        (certs / "ca.crt").write_bytes((root / "ca.crt").read_bytes())
        policy = root / "registries.json"
        policy.write_text(json.dumps({addr: {"retries": 2}}))
        env = dict(
            os.environ,
            FLASHBAKE_ENGINE="native",
            FLASHBAKE_OFFLINE="0",
            FLASHBAKE_CACHE=str(root / "cache"),
            FLASHBAKE_CERTS_DIR=str(certs.parent),
            FLASHBAKE_REGISTRY_CONFIG=str(policy),
            NO_PROXY="127.0.0.1",
        )

        def pull(tag):
            return subprocess.run(
                [BIN, "pull", "--platform=linux/arm/v7", "--no-unpack", f"{addr}/demo:{tag}"],
                check=False,
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )

        assert pull("latest").returncode != 0 and not counts
        for file in ("client.cert", "client.key"):
            (root / file).rename(certs / file)
        success = pull("latest")
        assert success.returncode == 0, (success.stderr, counts)
        assert counts["/v2/demo/manifests/latest"] == 3, counts
        success = pull("nested")
        assert success.returncode == 0, (success.stderr, counts)
        assert not counts["/v2/demo/manifests/" + wrong["digest"]]
        assert counts["/v2/demo/manifests/" + digest(manifest)] == 1
        assert pull("missing").returncode != 0
        assert counts["/v2/demo/manifests/missing"] == 1, counts
        server.shutdown()
        thread.join()
    print("Registry mTLS, nested indexes, transient retries and permanent errors passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        check(Path(tmp))
