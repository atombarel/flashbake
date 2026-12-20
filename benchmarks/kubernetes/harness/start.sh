#!/bin/sh
set -eu
: "${BENCH_CONTEXT:?}" "${BENCH_NAMESPACE:?}" "${BENCH_STORAGE_CLASS:?}"
python3 -c 'import settings'
test ! -e owner && test ! -e STOP && test ! -e done || exit 1
test -x flashbake
for name in measure verify scope; do
  GOOS=linux GOARCH=amd64 CGO_ENABLED=0 go build -o "$name" "$name.go"
done
bench_kube(){ kubectl --context "$BENCH_CONTEXT" -n "$BENCH_NAMESPACE" "$@"; }
test "$(bench_kube get storageclass "$BENCH_STORAGE_CLASS" -o jsonpath='{.reclaimPolicy}')" = Delete
bench_kube create namespace "$BENCH_NAMESPACE" -o jsonpath='{.metadata.uid}' >owner
for i in bench ${BENCH_SECOND:+second};do
size=32;file=pv
if [ "$i" = second ];then size=16; file=pv2;fi
bench_kube create -f - <<YAML
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $i
spec:
  storageClassName: $BENCH_STORAGE_CLASS
  accessModes: [ReadWriteOnce]
  resources:
    requests:
      storage: ${size}Gi
YAML
bench_kube wait pvc/$i --for=jsonpath='{.status.phase}'=Bound --timeout=90s
bench_kube get pvc $i -o jsonpath='{.spec.volumeName}' >"$file"
done
test ! -f STOP
python3 common.py
bench_kube get service reg -o jsonpath='{.spec.clusterIP}' >ip
bench_kube wait pod/seed --for=condition=Ready --timeout=90s
bench_kube exec seed -- sh -ec 'cd /data; mkdir -p A B C D E F tools base state; cp /usr/local/bin/node base/; node -p "require(\"tls\").rootCertificates.join(\"\\n\")" >tools/ca.pem'
bench_kube exec seed -- cat /proc/self/mountinfo | awk '$5=="/data"{print $3}' >device
test -s device
bench_kube cp package.json seed:/data/A/package.json
bench_kube cp fixtures/a-lock.json seed:/data/A/package-lock.json
bench_kube exec seed -- sh -ec 'cd /data/A; npm ci --ignore-scripts --omit=optional --no-audit --no-fund; du -sb node_modules'
for f in fixtures/package*.json fixtures/new*.json fixture.sh flashbake measure scope verify;do bench_kube cp "$f" "seed:/data/tools/${f##*/}";done
if test -x executor; then bench_kube cp executor seed:/data/tools/executor; fi
python3 - <<'PY'
from common import *
pod('tools','busybox:musl',['sh','-ec','cp /bin/busybox /data/tools/busybox; mkdir -p /data/tools/bin; ln -sf ../busybox /data/tools/bin/sh; chmod 755 /data/tools/busybox'],{'/data':'work'})
k('wait','pod/tools','--for=jsonpath={.status.phase}=Succeeded','--timeout=90s')
daemon('mirror')
PY
bench_kube exec -i mirror -- /data/tools/scope 'sh -s -- '$(cat ip):5000 <mirror.sh >mirror.log 2>&1
bench_kube delete pod mirror --grace-period=1
