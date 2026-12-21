#!/usr/bin/env python3
"""Exercise the scratch CI image in disposable containers with Docker defaults."""
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

image = sys.argv[1]
examples = Path(__file__).resolve().parents[1] / "examples"


def job(script, output, error=None):
    command = [
        "docker", "run", "--rm", "-i", "-e", "FLASHBAKE_TIMINGS=1",
        "-e", "JOB_SECRET=private", "-v", f"{examples}:/examples:ro",
        "-v", f"{output}:/exports", image, "sh", "-c",
        # The job runs as root; let the runner read and remove its exports.
        'sh -eu; rc=$?; /flashbake/bin/chmod -R a+rwX /exports; exit "$rc"',
    ]
    proc = subprocess.run(command, input=script, text=True, timeout=300,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    print(proc.stdout, flush=True)
    if error:
        assert proc.returncode and error in proc.stdout
    else:
        proc.check_returncode()
        assert "runtime: pod" in proc.stdout
    return proc.stdout


def changes(path, count):
    with tarfile.open(path) as archive:
        def blob(desc):
            return archive.extractfile("blobs/" + desc["digest"].replace(":", "/"))

        index = json.load(archive.extractfile("index.json"))
        manifest = json.load(blob(index["manifests"][0]))
        for descriptor in manifest["layers"][-count:]:
            with tarfile.open(fileobj=blob(descriptor), mode="r|*") as layer:
                yield {e.name: (e.uid, e.gid, e.mode,
                                layer.extractfile(e).read() if e.name == "app/uid" else None)
                       for e in layer}


with tempfile.TemporaryDirectory() as output:
    archive = Path(output) / "image.tar"
    # The ignored file remains available to the next RUN. Neither its bytes
    # nor a whiteout for a transient file should reach the combined layer.
    logs = job("""
        mkdir /flashbake/ctx
        cd /flashbake/ctx
        cp /flashbake/bin/sh sh
        echo base >old
        printf 'FROM scratch\\nCOPY sh /bin/sh\\nCOPY old /old\\n' >Dockerfile
        flashbake build -t localbase .
        cat >Dockerfile <<'DF'
FROM localbase
RUN echo hidden >/ignored && echo gone >/transient
RUN test -s /ignored && /flashbake/bin/rm /old /transient && echo kept >/visible
DF
        for pass in 1 2; do
            flashbake build --single-snapshot --ignore-path=/ignored -o type=oci,dest=/exports/image.tar .
        done
    """, output)
    assert logs.count("CACHED RUN") == 2
    _, _, combined = changes(archive, 4)
    assert {".wh.old", "visible"} <= combined.keys()
    assert not {"ignored", ".wh.ignored", "transient", ".wh.transient"} & combined.keys()

    job("""
        id
        test ! -S /var/run/docker.sock
        grep -E '^Seccomp:[[:space:]]+2$' /proc/self/status
        rm /flashbake/.pod-root
        flashbake build /examples/node
    """, output, "no eligible RUN runtime")
    job("""
        rm /flashbake/.pod-root
        FLASHBAKE_RUNTIME=pod flashbake build /examples/node
    """, output, "pod mode requires /flashbake/.pod-root")

    build = "flashbake build --no-cache -o type=oci,dest=/exports/image.tar"
    logs = job(f"{build} /examples/node", output)
    assert logs.count("pod extract and baseline") == 1
    assert logs.count("scan RUN changes") == 2
    first, second = changes(archive, 2)
    assert first["app"][:3] == (1000, 1000, 0o755)
    assert first["app/index.js"][:3] == (1000, 1000, 0o644)
    assert second["app/uid"] == (1000, 1000, 0o644, b"1000\n")
    # An all-hit solve must leave the running job intact. Base layers are
    # streamed into / without spooling raw tars into the store. Corrupt raw
    # tars left by older versions must be rejected and removed on the next miss.
    logs = job("""
        cp -r /examples/node /flashbake/ctx
        flashbake build /flashbake/ctx
        touch /must-survive
        flashbake build /flashbake/ctx
        test -f /must-survive
        ! ls /flashbake/store/v2/work/pod-* 2>/dev/null
        for blob in /flashbake/store/v2/blobs/sha256/*; do
            echo corrupt >"/flashbake/store/v2/work/pod-${blob##*/}"
        done
        planted=$(ls /flashbake/store/v2/work | wc -l)
        echo '// invalidate COPY' >>/flashbake/ctx/index.js
        flashbake build /flashbake/ctx
        test ! -f /must-survive
        test "$(cat /app/uid)" = 1000
        test "$(ls /flashbake/store/v2/work | wc -l)" -lt "$planted"
    """, output)
    assert logs.count("CACHED RUN") == 2
    assert logs.count("install flattened pod layers") == 2
    job("""
        mkdir /job
        cd /job
        cat >Dockerfile <<'DF'
FROM alpine:3.22
RUN test -z "$JOB_SECRET" && echo ignored >/exports/note && echo ignored >/job/note && touch /gone
RUN setsid sh -c 'trap "" TERM; echo $$ >/pid; exec sleep 45' & while ! test -s /pid; do sleep 0.01; done
RUN --network=none ! kill -0 $(cat /pid) && rm /gone && test -e /proc/self/status && test -e /etc/hosts
DF
    """ + build + " .\ntest -f /job/note && test -f /exports/note", output)
    first, second, third = changes(archive, 3)
    assert set(first) == {"gone"} and set(second) == {"pid"} and set(third) == {".wh.gone"}

    job("""
        mkdir /job
        cd /job
        cat >Dockerfile <<'DF'
FROM alpine:3.22 AS base
RUN echo original >/value && touch /restore
FROM base AS changed
RUN echo modified >/value && rm /restore && mkdir /added && echo file >/added/input
FROM base
RUN --mount=type=bind,from=changed,source=/added,target=/input --mount=type=tmpfs,target=/scratch --mount=type=secret,id=TOKEN,required=true test "$(cat /value)" = original && test -f /restore && test ! -e /added && test "$(cat /input/input)" = file && test "$(cat /run/secrets/TOKEN)" = private && test "$(stat -c %a /run/secrets/TOKEN)" = 400 && touch /scratch/temp /done
RUN test ! -e /input && test ! -e /scratch && test ! -e /run/secrets/TOKEN
DF
    """ + build + " --secret id=TOKEN,env=JOB_SECRET .", output)
    first, second = changes(archive, 2)
    assert set(first) == {"done"} and not second
    # Freeze before the second command overwrites /data. Only the last
    # instruction changes in the following build, exercising cached replay.
    logs = job("""
        mkdir /job
        cd /job
        cat >Dockerfile <<'DF'
FROM alpine:3.22
RUN dd if=/dev/zero of=/data bs=1M count=4
RUN echo replaced >/data
RUN cat /data
DF
    """ + build + """ .
        sed -i 's|RUN cat /data|RUN grep replaced /data|' Dockerfile
        flashbake build .
    """, output)
    assert "background RUN compression" in logs and logs.count("CACHED RUN") == 2
    with tarfile.open(archive) as outer:
        def read_blob(desc):
            return outer.extractfile("blobs/" + desc["digest"].replace(":", "/"))

        index = json.load(outer.extractfile("index.json"))
        manifest = json.load(read_blob(index["manifests"][0]))
        with tarfile.open(fileobj=read_blob(manifest["layers"][-3]), mode="r|*") as layer:
            member = next(iter(layer))
            assert member.name == "data" and layer.extractfile(member).read() == bytes(4 << 20)
