#!/bin/sh
set -eu
: "${BENCH_CONTEXT:?}" "${BENCH_NAMESPACE:?}"
kubectl_bench() { kubectl --context "$BENCH_CONTEXT" "$@"; }
test -s owner
uid=$(kubectl_bench get ns "$BENCH_NAMESPACE" --ignore-not-found -o jsonpath='{.metadata.uid}')
if test -n "$uid"; then
  test "$uid" = "$(cat owner)"
  kubectl_bench delete namespace "$BENCH_NAMESPACE" --wait=true --timeout=180s
fi
for file in pv pv2; do
  test -s "$file" || continue
  vol=$(cat "$file")
  for i in $(seq 1 60); do
    pv=$(kubectl_bench get pv "$vol" -o name --ignore-not-found)
    lh=$(kubectl_bench get volumes.longhorn.io -A --field-selector "metadata.name=$vol" -o name)
    test -z "$pv$lh" && break
    sleep 3
  done
  test -z "$pv$lh" || exit 1
done
touch done
