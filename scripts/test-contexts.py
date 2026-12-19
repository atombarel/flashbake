#!/usr/bin/env python3
"""Offline fixtures for Git, HTTP contexts and conditional remote ADDs."""

import bz2
import gzip
import hashlib
import io
import lzma
import os
import socket
import subprocess
import tarfile
import tempfile
import threading
import time
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("FLASHBAKE_BIN", ROOT / "target/release/flashbake")).resolve()


def archive():
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w") as tar:
        for path, content in [
            ("Dockerfile", b"FROM scratch\nCOPY message /received\n"),
            ("message", b"context"),
        ]:
            item = tarfile.TarInfo(path)
            item.size, item.uid, item.gid = len(content), 101, 202
            tar.addfile(item, io.BytesIO(content))
    return data.getvalue()


def http(root, build):
    contents = archive()
    payload = b"web content"
    pin = hashlib.sha256(payload).hexdigest()
    requests = Counter()
    files = {
        "/gzip": gzip.compress(contents),
        "/xz": lzma.compress(contents),
        "/bzip2": bz2.compress(contents),
        "/plain": contents,
        "/file": payload,
        "/date": payload,
        "/recipe": b"FROM scratch\nLABEL context=remote\n",
    }

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            path = urlsplit(self.path).path
            requests[path] += 1
            date = "Tue, 03 Jan 2023 18:30:00 GMT"
            if (
                self.headers.get("If-None-Match") == '"cached"'
                or self.headers.get("If-Modified-Since") == date
            ):
                requests["conditional-" + path] += 1
                self.send_response(304)
                self.end_headers()
                return
            data = files[path]
            self.send_response(200)
            if path == "/date":
                self.send_header("Last-Modified", date)
            else:
                self.send_header("ETag", '"cached"')
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        addr = f"http://127.0.0.1:{server.server_port}"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        for fmt in ["plain", "gzip", "xz", "bzip2"]:
            build("-o", fmt, f"{addr}/{fmt}")
            assert (root / fmt / "received").read_bytes() == b"context"
        build("-t", "remote", f"{addr}/recipe")
        recipe = root / "app/Dockerfile"
        recipe.write_text(f"""FROM scratch
ADD {addr}/file?signature=do-not-log /etag
ADD {addr}/date /last-modified
ADD --unpack=true {addr}/gzip /unpacked/
ADD {addr}/gzip /compressed
COPY --from=assets /message /named
""")
        for dest in ["first", "second"]:
            display = build("--build-context", f"assets={addr}/bzip2", "-o", dest, "app")
            assert "do-not-log" not in display
            assert (root / dest / "etag").read_bytes() == payload
            assert (root / dest / "last-modified").read_bytes() == payload
            assert (root / dest / "unpacked/message").read_bytes() == b"context"
            assert (root / dest / "compressed").read_bytes() == files["/gzip"]
            assert (root / dest / "named").read_bytes() == b"context"
        assert requests["conditional-/file"] and requests["conditional-/date"]
        recipe.write_text(f"FROM scratch\nADD --checksum=sha256:{pin} {addr}/file /file\n")
        build("-o", "verified", "app")
        build("-o", "cached", "app", offline=True)
        assert (root / "cached/file").read_bytes() == payload
        recipe.write_text(f"FROM scratch\nADD --checksum=sha256:{'0' * 64} {addr}/file /file\n")
        assert "checksum mismatch" in build("app", fail=True)
        server.shutdown()
        thread.join()


def git(root, build):
    src = root / "fixture.git"
    src.mkdir()
    folder = src / "sub"
    folder.mkdir()
    (folder / "Dockerfile").write_text("FROM scratch\nCOPY value /result\n")
    (folder / "value").write_text("from git")

    def cmd(*args):
        return subprocess.check_output(["git", *args], cwd=src, text=True).strip()

    cmd("init", "--quiet", "-b", "main")
    cmd("add", "sub")
    cmd(
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "-m",
        "temporary fixture",
    )
    commit = cmd("rev-parse", "HEAD")
    build("-o", "pinned", f"{src.as_uri()}?branch=main&subdir=sub&checksum={commit}", offline=True)
    assert (root / "pinned/result").read_text() == "from git"
    assert "checksum mismatch" in build(f"{src.as_uri()}?checksum=0000000", fail=True, offline=True)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    server = subprocess.Popen(
        [
            "git",
            "daemon",
            "--export-all",
            "--listen=127.0.0.1",
            f"--port={port}",
            f"--base-path={root}",
            str(src),
        ],
        cwd=root,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                    break
            except OSError:
                time.sleep(0.02)
        address = f"git://127.0.0.1:{port}/fixture.git"
        build("-o", "git-context", address + "#main:sub")
        assert (root / "git-context/result").read_text() == "from git"
        recipe = root / "app/Dockerfile"
        recipe.write_text(
            f"FROM scratch\nADD --checksum={commit} {address} /source/\n"
            f"ADD --keep-git-dir=true {address} /checkout/\n"
        )
        build("-o", "git-add", "app")
        assert not (root / "git-add/source/.git").exists()
        assert (root / "git-add/checkout/.git/HEAD").read_text().strip() == commit
        assert (root / "git-add/source/sub/value").read_text() == "from git"
        recipe.write_text(f"FROM scratch\nADD {src.as_uri()} /host/\n")
        assert "cannot select host files" in build("app", fail=True)
    finally:
        server.terminate()
        server.wait(timeout=5)


def compressed_load(root, build):
    (root / "app/Dockerfile").write_text("FROM scratch\nCOPY proof /proof\n")
    (root / "app/proof").write_text("expected contents")
    build("-o", "type=oci,dest=base.tar,name=compression:fixture", "app", offline=True)
    data = (root / "base.tar").read_bytes()
    for name, compress in (("gzip", gzip.compress), ("bzip2", bz2.compress), ("xz", lzma.compress)):
        env = dict(
            os.environ,
            FLASHBAKE_ENGINE="native",
            FLASHBAKE_OFFLINE="1",
            FLASHBAKE_CACHE=str(root / ("cache-" + name)),
        )
        subprocess.run(
            [BIN, "load", "-i", "-"],
            cwd=root,
            env=env,
            input=compress(data),
            check=True,
            stdout=subprocess.DEVNULL,
            timeout=30,
        )
        dest = root / ("loaded-" + name)
        subprocess.run(
            [BIN, "build", "-q", "-o", dest, "-"],
            cwd=root,
            env=env,
            input=b"FROM compression:fixture\n",
            check=True,
            timeout=30,
            stdout=subprocess.DEVNULL,
        )
        assert (dest / "proof").read_text() == "expected contents"


def main():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "app").mkdir()

        def build(*args, fail=False, offline=False):
            env = dict(
                os.environ,
                FLASHBAKE_ENGINE="native",
                FLASHBAKE_CACHE=str(root / "store"),
                FLASHBAKE_OFFLINE="1" if offline else "0",
                NO_PROXY="127.0.0.1",
            )
            result = subprocess.run(
                [BIN, "build", *args],
                check=False,
                cwd=root,
                env=env,
                text=True,
                capture_output=True,
                timeout=30,
            )
            assert (result.returncode != 0) == fail, (args, result.stderr)
            return result.stderr

        http(root, build)
        git(root, build)
        compressed_load(root, build)
    print("Remote contexts, conditional downloads, checksums, Git ADD and compressed load passed")


if __name__ == "__main__":
    main()
