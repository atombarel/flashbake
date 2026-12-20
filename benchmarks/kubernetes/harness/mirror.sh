set -eu
host=$1
dockerd --insecure-registry="$host" --host=unix:///var/run/docker.sock >/tmp/dockerd.log 2>&1 &
for i in $(seq 1 60);do docker info >/dev/null 2>&1 && break; sleep 1; done
docker version
for ref in ubuntu:24.04 node:22-bookworm-slim golang:1.24-bookworm python:3.12-slim debian:bookworm-slim alpine:3.22;do
  docker pull "mirror.gcr.io/library/$ref" || docker pull "$ref"
  docker tag "mirror.gcr.io/library/$ref" "$host/base/$ref" 2>/dev/null || docker tag "$ref" "$host/base/$ref"
  docker push "$host/base/$ref"
done
ref=gcr.io/distroless/static-debian12:nonroot
docker pull "$ref"
docker tag "$ref" "$host/base/static:nonroot"
docker push "$host/base/static:nonroot"
cd /data/base
cat >Dockerfile <<DOCK
FROM $host/base/ubuntu:24.04
COPY node /usr/local/bin/node
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends git python3 g++ ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
CMD ["node","server.js"]
DOCK
docker build --progress=plain -t "$host/base/ubuntu-node:v1" .
docker push "$host/base/ubuntu-node:v1"
