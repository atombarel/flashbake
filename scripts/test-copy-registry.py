#!/usr/bin/env python3
"""Exercise remote-only layers in fresh jobs against an isolated registry."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile
import uuid


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True, stderr=subprocess.STDOUT)


def fixtures(seed):
    """Inputs made on the host: the CI image has no dd or ln."""
    seed = Path(seed)
    (seed / "payload").write_bytes(os.urandom(2 << 20))
    (seed / "symlink/real").mkdir(parents=True)
    (seed / "symlink/app").symlink_to("real")
    (seed / "existing/app/node_modules").mkdir(parents=True)
    (seed / "existing/app/node_modules").chmod(0o711)
    (seed / "file/app").mkdir(parents=True)
    (seed / "file/app/node_modules").touch()
    (seed / "workdir/app").mkdir(parents=True)
    (seed / "workdir/app").chmod(0o750)
    (seed / "named/etc").mkdir(parents=True)
    (seed / "named/etc/passwd").write_text("dev:x:123:456::/:/bin/sh\n")
    (seed / "named/etc/group").write_text("dev:x:456:\n")


def check(image, seed):
    fixtures(seed)
    subprocess.run(["docker", "pull", "-q", "registry:2"], check=True, stdout=subprocess.DEVNULL)
    registry = subprocess.check_output(["docker", "run", "-d", "--rm", "registry:2"], text=True).strip()
    try:
        # Share only the registry network namespace. The job receives no socket.
        host = "127.0.0.1:5000"
        prefix = host + "/" + uuid.uuid4().hex
        base, tag, cache = prefix + "/base:v1", prefix + "/out:v1", prefix + "/out:cache"

        def job(script):
            return docker("run", "--rm", "--network", "container:" + registry,
                          "-e", "FLASHBAKE_INSECURE_REGISTRIES=" + host,
                          "-e", "FLASHBAKE_POD_CACHE_WRITE=1", "-v", f"{seed}:/seed:ro",
                          "--entrypoint", "sh",
                          image, "-ec", "mkdir /work; cd /work; " + script)

        job(f"""cp /seed/payload payload
printf 'FROM scratch\nCOPY payload /payload\nWORKDIR /app\n' >Dockerfile
flashbake build --push -t {base} .
""")
        recipe = f"""mkdir node_modules
echo foo >node_modules/module
echo app >server.js
cat >Dockerfile <<'EOF'
FROM {base}
COPY --chown=10001:10001 node_modules ./node_modules
COPY --chown=10001:10001 . .
USER 10001:10001
EOF
flashbake build --push -t {tag} """
        first = job(recipe + f"--cache-to type=registry,ref={cache} .")
        before = docker("logs", registry)
        cached = job(recipe + f"--cache-from type=registry,ref={cache} .")
        after = docker("logs", registry)
        payload = r'GET .+/blobs/.+ HTTP/1.1" 200 [0-9]{7,}'
        assert re.search(payload, before), "first build must inspect the base"
        assert len(re.findall(payload, before)) == len(re.findall(payload, after))
        rebuilt = job(recipe + ".")
        assert cached.count("CACHED COPY") == 2, cached
        ids = [re.findall(r"sha256:[0-9a-f]{64}", s)[-1] for s in (first, cached, rebuilt)]
        assert len(set(ids)) == 1, ids
        logs = docker("logs", registry)
        assert re.search(r'POST .+mount=.+from=.+base HTTP/1.1" 201', logs)
        job(recipe + f""".
flashbake save -o /flashbake/saved.tar {tag}
test "$(wc -c </flashbake/saved.tar)" -gt 2097152
tar tf /flashbake/saved.tar | grep -q '^manifest.json$'
""")
        print("PASS cross-repo mount, fresh cache, deterministic rebuild, deferred save", ids[0])
        for case in ["symlink", "existing", "file", "workdir", "named"]:
            source = prefix + "/base:" + case
            job(f"""cp -a /seed/{case} tree
printf 'FROM scratch\nCOPY --chown=77:88 tree /\nWORKDIR /app\n' >Dockerfile
flashbake build --push -t {source} .
""")
            test = recipe.replace(base, source)
            if case == "named":
                test = test.replace("--chown=10001:10001", "--chown=dev:dev")
            full = job("export FLASHBAKE_COPY_STRICT=1; " + test + f"--cache-to type=registry,ref={cache} .")
            fast = job(test + f"--cache-from type=registry,ref={cache} .")
            digests = [re.findall(r"sha256:[0-9a-f]{64}", s)[-1] for s in (full, fast)]
            assert digests[0] == digests[1], (case, digests)
            print("PASS", case, digests[0])
    finally:
        docker("rm", "-fv", registry)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", help="Flashbake CI image")
    try:
        with tempfile.TemporaryDirectory() as seed:
            os.chmod(seed, 0o755)
            check(parser.parse_args().image, seed)
    except subprocess.CalledProcessError as e:
        print(e.output)
        raise
