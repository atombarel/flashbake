#!/bin/sh
# End-to-end scripts for a disposable Linux worker with Docker, crun, uidmap
# and user namespaces. CI runs them on every push, in one job.
#
#   FLASHBAKE_BIN        static flashbake (default target/release/flashbake)
#   FLASHBAKE_POD_IMAGE  pod CI image from ci/Dockerfile.pod (default fb-pod:test)
#   E2E_ONLY             space-separated script names to run (default all)
#
# Each script logs to target/e2e/<name>.log. The run continues after a
# failure and exits nonzero if any script failed.
set -u
cd "$(dirname "$0")/.."
FLASHBAKE_BIN=$(realpath "${FLASHBAKE_BIN:-target/release/flashbake}")
export FLASHBAKE_BIN
image=${FLASHBAKE_POD_IMAGE:-fb-pod:test}
logs=target/e2e
mkdir -p "$logs"
failed=

run() {
    name=$1
    shift
    case " ${E2E_ONLY:-$name} " in *" $name "*) ;; *) return ;; esac
    start=$(date +%s)
    if "$@" >"$logs/$name.log" 2>&1; then
        status=pass
    else
        status=FAIL
        failed="$failed $name"
    fi
    printf '%-16s %s %5ss\n' "$name" "$status" "$(($(date +%s) - start))"
}

# Native engine without RUN, then rootless RUN with crun.
run examples sh scripts/test-examples.sh --docker
run platforms python3 scripts/test-platforms.py
run linux sh scripts/test-linux.sh
run attributes sh scripts/test-attributes.sh
run ssh sh scripts/test-ssh.sh
# Build contexts and sources.
run contexts python3 scripts/test-contexts.py
# Registries: push, pull, FROM, TLS, pipelined pulls and remote caches.
run registry sh scripts/test-registry.sh
run registry-tls python3 scripts/test-registry-tls.py
run pipeline python3 scripts/test-pipeline.py
run cache python3 scripts/test-cache.py
run cache-registry python3 scripts/test-cache-registry.py
# Docker integration: the docker shim, --load and the Engine socket.
run docker sh scripts/test-docker.sh
run docker-stream python3 scripts/test-docker-stream.py
# The disposable pod image, in fresh jobs without a Docker socket.
run pod python3 scripts/test-pod.py "$image"
run copy-registry python3 scripts/test-copy-registry.py "$image"
run lazy-registry python3 scripts/test-lazy-registry.py "$image"

if [ -n "$failed" ]; then
    for name in $failed; do
        printf '\n==> %s (last 40 lines of %s/%s.log)\n' "$name" "$logs" "$name"
        tail -n 40 "$logs/$name.log"
    done
    echo "failed:$failed" >&2
    exit 1
fi
