FROM golang:1.24 AS build
WORKDIR /src
COPY . .
ENV CGO_ENABLED=0 GOMAXPROCS=4
RUN --mount=type=cache,target=/go/pkg/mod \
    --mount=type=cache,target=/root/.cache/go-build \
    go build -mod=readonly -trimpath -ldflags="-s -w" -o /hugo .
FROM alpine:3.22
COPY --from=build /hugo /usr/bin/hugo
USER 1001:1001
WORKDIR /tmp
ENV HOME=/tmp
CMD ["sh","-ec","hugo new site demo && cd demo && echo '{{ .Title }}' > layouts/index.html && echo \"title = 'CI journal'\" > hugo.toml && hugo && cat public/index.html"]
