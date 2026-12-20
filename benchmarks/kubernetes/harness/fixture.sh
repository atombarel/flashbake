set -eu
cd /data
registry=$1
case=$2
phase=$3
app=v2
dep=v1
if [ "$phase" = cold ];then app=v1;fi
if [ "$phase" = deps ];then dep=v2;fi
cd "$case"
case $case in
A)
echo "console.log(require('express/package.json').version,'$app')" >server.js
echo "$dep" >node_modules/bench-version
cat >Dockerfile <<DOCK
FROM $registry/base/ubuntu-node:v1
COPY node_modules ./node_modules
COPY . .
ENV NODE_ENV=production
LABEL job=copy-only
USER 10001:10001
DOCK
;;
B)
if [ "$dep" = v1 ];then cp ../tools/package*.json .;else cp ../tools/new.json package.json;cp ../tools/new-lock.json package-lock.json;fi
echo "console.log(require('express/package.json').version,'$app')" >server.js
cat >Dockerfile <<DOCK
FROM $registry/base/node:22-bookworm-slim
WORKDIR /app
COPY package*.json ./
RUN npm ci --no-audit --no-fund
COPY server.js .
USER 10001:10001
CMD ["node","server.js"]
DOCK
;;
C)
echo "package main; import \"fmt\"; func main(){fmt.Println(\"$app\",dep)}" >main.go
echo "package main; const dep=\"$dep\"" >dep.go
cat >Dockerfile <<DOCK
FROM $registry/base/golang:1.24-bookworm AS build
WORKDIR /src
COPY *.go ./
RUN CGO_ENABLED=0 go build -trimpath -o /service main.go dep.go
FROM $registry/base/static:nonroot
COPY --from=build /service /service
ENTRYPOINT ["/service"]
DOCK
;;
D)
echo "print('$app')" >main.py
echo 'requests==2.32.5' >requirements.txt
if [ "$dep" = v2 ];then echo 'click==8.2.1' >> requirements.txt;fi
cat >Dockerfile <<DOCK
FROM $registry/base/python:3.12-slim
WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir --disable-pip-version-check -r requirements.txt
COPY main.py .
CMD ["python","main.py"]
DOCK
;;
E)
echo "$app" >revision
pkg="git curl ca-certificates python3"
if [ "$dep" = v2 ];then pkg="$pkg jq";fi
cat >Dockerfile <<DOCK
FROM $registry/base/debian:bookworm-slim
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends $pkg && rm -rf /var/lib/apt/lists/*
COPY revision /revision
CMD ["git","--version"]
DOCK
;;
F)
echo "<h1>$app</h1>" >index.html
echo "/* $dep */" >style.css
cat >Dockerfile <<DOCK
FROM $registry/base/alpine:3.22 AS build
COPY index.html style.css /site/
RUN cat /site/style.css /site/index.html > /out.html
FROM scratch
COPY --from=build /out.html /index.html
DOCK
;;
esac
