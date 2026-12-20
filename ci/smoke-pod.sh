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
