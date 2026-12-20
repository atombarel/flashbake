FROM golang:1.24 AS build
WORKDIR /src
COPY go.mod go.sum ./
RUN go mod download
COPY . .
RUN --mount=type=cache,target=/root/.cache/go-build \
    CGO_ENABLED=0 go build -mod=readonly -trimpath -ldflags="-s -w" -o /out/fzf .
FROM alpine:3.22
COPY --from=build /out/fzf /usr/bin/
USER 1001:1001
CMD ["sh","-ec","printf 'apple\\ncherry\\napricot\\n' | fzf --filter=cry"]
