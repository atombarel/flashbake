#!/bin/sh
# Run only inside a fresh, disposable container. Never mount the host root.
set -eu
docker run --rm --pull=never --network=none -i "$1" sh -eu -s -- "$2" <<'JOB'
test "$(id -u)" = 0
test -f /flashbake/.pod-root
test -s "$SSL_CERT_FILE"
test -w "$FLASHBAKE_CACHE"
test -w "$TMPDIR"
test "$(readlink /kaniko/executor)" = /flashbake/bin/flashbake
test -x /kaniko/executor
test "$(flashbake --version)" = "flashbake $1"
mkdir /flashbake/context
cat >/flashbake/context/Dockerfile <<'DF'
FROM scratch
RUN ["/flashbake/bin/sh", "-ec", "echo ok >/result"]
DF
flashbake build --no-cache -o type=oci,dest=/flashbake/image.tar /flashbake/context
test "$(cat /result)" = ok
tar tf /flashbake/image.tar | grep -Fx index.json
JOB

# A fresh container is required because a pod RUN replaces the job root.
docker run --rm --pull=never --network=none -i "$1" sh -eu -s <<'JOB'
mkdir /flashbake/context
cat >/flashbake/context/Dockerfile <<'DF'
FROM scratch
RUN ["/flashbake/bin/sh", "-ec", "echo ok >/ignored"]
RUN ["/flashbake/bin/sh", "-ec", "test -s /ignored && echo ok >/result"]
DF
/kaniko/executor --context=dir:///flashbake/context --no-push \
    --single-snapshot --ignore-path=/ignored --digest-file=/flashbake/digest
grep -Eq '^sha256:[0-9a-f]{64}$' /flashbake/digest
test "$(cat /result)" = ok
JOB
