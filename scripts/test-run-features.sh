#!/bin/sh
# Invoked by test-linux.sh in its private work directory, with Alpine cached.
set -eu
bin=$1
export FLASHBAKE_ENGINE=native FLASHBAKE_OFFLINE=1
mkdir -p features/input
echo ignored >features/input/private
echo input/private >features/.dockerignore
echo source >features/input/public
FLASHBAKE_TEST_TOKEN="not-a-layer-$$-$(date +%s)"
export FLASHBAKE_TEST_TOKEN
printf '%s' "$FLASHBAKE_TEST_TOKEN" >token
cat >features/Dockerfile <<'EOF'
FROM alpine:3.22 AS seed
RUN mkdir /seed && echo ready >/seed/item
FROM alpine:3.22 AS test
WORKDIR /work
RUN ln -s /work/real /work/link
RUN --mount=type=bind,source=input,target=src,rw \
    --mount=type=bind,from=seed,source=/seed/item,target=single \
    --mount=type=tmpfs,target=tmp,size=10m \
    --mount=type=cache,from=seed,source=/seed,target=link/cache,sharing=private,id=prefilled \
    --mount=type=secret,id=file,required,uid=12,gid=34,mode=0440,target=/token \
    --mount=type=secret,id=variable,env=TOKEN,required=true \
    --mount=type=secret,id=optional \
    --security=sandbox <<'SCRIPT'
set -eu
test "$(cat src/public)" = source
test ! -e src/private
echo changed >src/public
test "$(cat single)" = ready
test "$(cat link/cache/item)" = ready
echo done >link/cache/flag
test "$(stat -c '%u:%g:%a' /token)" = 12:34:440
test "$(cat /token)" = "$TOKEN"
test ! -e /run/secrets/optional
test -n "$HTTP_PROXY"
test -n "$https_proxy"
test "$(ulimit -n)" = 512
test -d /sys/devices/system/cpu
grep -qx '192.0.2.10 example.test' /etc/hosts
grep -qx '::1 v6.test' /etc/hosts
grep -q ' /dev/shm .*size=32768k' /proc/mounts
grep -q ' /work/tmp .*size=10240k' /proc/mounts
echo ephemeral >tmp/transient
echo committed >file
ln file hardlink
mkfifo pipe
echo step-output
echo step-error >&2
SCRIPT
RUN --mount=type=cache,sharing=private,id=prefilled,target=cache \
    test "$(cat cache/flag)" = done && test ! -e /token && test -z "$TOKEN" && \
    test ! -e tmp/transient && test ! -e single && test ! -e src/public && \
    test -p pipe && test file -ef hardlink
RUN <<SCRIPT /bin/sh
set -eu
echo 'app:x:123:234:Test:/work:/bin/sh' >> /etc/passwd
echo 'extra:x:345:app' >> /etc/group
SCRIPT
USER app
RUN <<'SCRIPT'
#!/bin/sh
set -eu
test "$(id -u)" = 123
test "$(id -g)" = 234
id -G | grep -qw 345
grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
SCRIPT
EOF
build() {
    "$bin" build --network=none --add-host example.test:192.0.2.10 --add-host 'v6.test=[::1]' \
        --shm-size=32m --ulimit nofile=512:1024 --secret id=file,src=token \
        --secret id=variable,env=FLASHBAKE_TEST_TOKEN --build-arg "HTTP_PROXY=$1" \
        --build-arg "https_proxy=$1" --progress=rawjson -o "type=local,dest=$2" features
}
build http://example.invalid:8000 out-f 2>features.log || { cat features.log; exit 1; }
test "$(cat features/input/public)" = source
test "$(cat out-f/work/file)" = committed
test out-f/work/file -ef out-f/work/hardlink
test -p out-f/work/pipe
test ! -e out-f/token
test ! -e out-f/work/tmp/transient
test ! -e out-f/work/src/public
test ! -e out-f/work/real/cache/flag
test ! -e out-f/work/single
if grep -R -F -a -q "$FLASHBAKE_TEST_TOKEN" "$FLASHBAKE_CACHE/v2/steps" "$FLASHBAKE_CACHE/v2/images" "$FLASHBAKE_CACHE/v2/blobs" features.log; then
    echo 'a secret was persisted' >&2
    exit 1
fi
if command -v python3 >/dev/null; then
    python3 - <<'PYTHON'
import base64, json
events = [json.loads(s) for s in open("features.log")]
steps = {v["digest"]: v for e in events for v in e.get("vertexes", [])}
logs = [l for event in events for l in event.get("logs", [])]
for stream, marker in ((1, b"step-output"), (2, b"step-error")):
    data = b"".join(base64.b64decode(log["data"]) for log in logs if log["stream"] == stream)
    assert marker in data, (stream, data)
for log in logs:
    step = steps[log["vertex"]]
    assert step["digest"].startswith("sha256:") and step["started"] and step["completed"]
    assert log["timestamp"]
PYTHON
fi
export FLASHBAKE_TEST_TOKEN=different
build http://example.invalid:9000 out-f-warm 2>warm.log || { cat warm.log; exit 1; }
test "$(grep -c 'CACHED RUN' warm.log)" = 6
cat >features/Dockerfile <<'EOF'
FROM alpine:3.22
RUN --mount=type=secret,id=missing,required true
EOF
if "$bin" build --network=none features 2>missing.log; then exit 1; fi
grep -q missing missing.log
cat >features/Dockerfile <<'EOF'
FROM alpine:3.22
RUN grep -Eq '^NoNewPrivs:[[:space:]]+0$' /proc/self/status
EOF
"$bin" build --network=none -q --security-opt no-new-privileges=false features >/dev/null
cat >features/Dockerfile <<'EOF'
FROM alpine:3.22
ARG TEXT=expanded
RUN cat <<'A' > /one && cat <<-B > /two
$TEXT
A
	$TEXT
	B
RUN test "$(cat /one)" = '$TEXT' && test "$(cat /two)" = expanded
RUN <<'PROGRAM'
#!/usr/bin/awk -f
BEGIN { print "ok" >"/awk-result" }
PROGRAM
RUN test "$(cat /awk-result)" = ok && test ! -e /dev/.flashbake-script
EOF
"$bin" build --network=none -q features >/dev/null
if command -v python3 >/dev/null; then
    printf 'FROM alpine:3.22\nRUN echo failure >&2; exit 29\n' >features/Dockerfile
    if FLASHBAKE_TIMINGS=1 "$bin" build --network=none --progress rawjson features 2>failure.jsonl; then exit 1; fi
    python3 - <<'PYTHON'
import json
events = [json.loads(s) for s in open("failure.jsonl")]
assert any(v.get("error") for event in events for v in event.get("vertexes", []))
PYTHON
fi
# Docker config defaults and CLI overrides are available in both cases.
mkdir -p proxy
cat >proxy/config.json <<'EOF'
{"proxies":{"default":{"httpProxy":"http://default.invalid","httpsProxy":"https://default.invalid","allProxy":"socks://all.invalid","noProxy":"local","ftpProxy":"ftp://ftp.invalid"}}}
EOF
cat >features/Dockerfile <<'EOF'
FROM alpine:3.22
RUN test "$HTTP_PROXY" = "$http_proxy" && test "$http_proxy" = http://explicit.invalid && \
    test "$HTTPS_PROXY" = https://default.invalid && test "$https_proxy" = "$HTTPS_PROXY" && \
    test "$ALL_PROXY" = socks://all.invalid && test "$all_proxy" = "$ALL_PROXY" && \
    test "$NO_PROXY" = local && test "$no_proxy" = "$NO_PROXY" && \
    test "$FTP_PROXY" = ftp://ftp.invalid && test "$ftp_proxy" = "$FTP_PROXY"
EOF
DOCKER_CONFIG="$PWD/proxy" "$bin" build --network=none --build-arg HTTP_PROXY=http://explicit.invalid -t proxy-test features
if "$bin" inspect proxy-test | grep -q '"ALL_PROXY='; then exit 1; fi
# Separate content stores communicate over a private worker pipe.
cat >worker <<'SCRIPT'
#!/bin/sh
exec env FLASHBAKE_CACHE="$PEER_STORE" "$PEER_BIN" "$@"
SCRIPT
chmod +x worker
export PEER_BIN="$bin" PEER_STORE="$PWD/peer"
cat >features/Dockerfile <<'EOF'
FROM alpine:3.22
RUN --mount=type=bind,source=input/public,target=/file --mount=type=secret,id=variable,env=TOKEN,required \
    test -n "$TOKEN" && cp /file /result
RUN test ! -e /file && test -z "$TOKEN" && test "$(cat /result)" = source
EOF
FLASHBAKE_WORKER="$PWD/worker" "$bin" build --network=none --secret id=variable,env=FLASHBAKE_TEST_TOKEN -q -o peer-result features >/dev/null
test "$(cat peer-result/result)" = source
test -z "$(ls -A "$PEER_STORE/v2/images")"
test -z "$(ls -A "$PEER_STORE/v2/work")"
# Only explicitly granted CDI devices may change the OCI environment.
mkdir devices
export FLASHBAKE_CDI_DIR="$PWD/devices"
cat >devices/fixture.yaml <<'YAML'
cdiVersion: "0.6.0"
kind: "testing.example/fixture"
containerEdits:
  env: ["ALL_DEVICES=available"]
devices:
  - name: "test"
    annotations:
      org.mobyproject.buildkit.device.class: "demo"
    containerEdits:
      env: ["TEST_DEVICE=enabled"]
YAML
cat >features/Dockerfile <<'EOF'
# syntax=docker/dockerfile:1-labs
FROM alpine:3.22
RUN --device=testing.example/fixture=test,required=true \
    test "$TEST_DEVICE" = enabled && test "$ALL_DEVICES" = available
RUN --device=demo,required test "$TEST_DEVICE" = enabled
RUN --device=testing.example/fixture=* test "$TEST_DEVICE" = enabled
RUN --device=/dev/null,required=true test -c /dev/null && test -z "$TEST_DEVICE"
EOF
if "$bin" build --network=none features 2>denied.log; then exit 1; fi
grep -q 'requires --allow' denied.log
"$bin" build --network=none --allow device -q features >/dev/null
cat >features/Dockerfile <<'EOF'
FROM alpine:3.22
RUN --security=insecure grep -Eq '^NoNewPrivs:[[:space:]]+0$' /proc/self/status
EOF
if "$bin" build --network=none features 2>denied.log; then exit 1; fi
grep -q 'requires --allow' denied.log
"$bin" build --network=none --allow security.insecure -q features >/dev/null
# Stage a waits for a grandchild on the other branch. A sequential worker or
# a barrier between batches of ready stages would time out here.
cat >features/Dockerfile <<'EOF'
FROM alpine:3.22 AS a
RUN --mount=type=cache,id=sync,target=/shared \
    touch /shared/a && timeout 15 sh -c 'until test -f /shared/b; do sleep .1; done' && echo a >/a
FROM alpine:3.22 AS prepare
RUN echo prepared >/ready
FROM prepare AS b
RUN test -s /ready
RUN --mount=type=cache,id=sync,target=/shared \
    touch /shared/b && timeout 15 sh -c 'until test -f /shared/a; do sleep .1; done' && echo b >/b
FROM scratch
COPY --from=a /a /
COPY --from=b /b /
EOF
FLASHBAKE_JOBS=2 "$bin" build --network=none -q -o type=local,dest=rendezvous features >/dev/null
test "$(cat rendezvous/a rendezvous/b)" = "$(printf 'a\nb')"
echo "native RUN options passed (uid $(id -u))"
