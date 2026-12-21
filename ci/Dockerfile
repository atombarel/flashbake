# Debian 13 slim, linux/amd64. Only the release executable enters the context.
FROM debian:13-slim@sha256:110eb7328fd5fe79e6ffe98b9049db1d444f645f6978f5b3575aefdf998d4dea
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates crun git openssh-client uidmap util-linux && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --create-home --uid 1000 --user-group --shell /bin/sh flashbake && \
    ln -s flashbake /usr/local/bin/docker
COPY --link --chmod=0755 flashbake /usr/local/bin/flashbake
ENV HOME=/home/flashbake
USER 1000:1000
WORKDIR /home/flashbake
RUN flashbake --version && test -w "$HOME" && command -v crun && command -v unshare && \
    command -v git && command -v ssh-agent
LABEL org.opencontainers.image.title="Flashbake" \
      org.opencontainers.image.description="Daemonless native OCI builder for Linux amd64" \
      org.opencontainers.image.version="0.1.3" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.source="https://github.com/atombarel/flashbake"
CMD ["flashbake", "--help"]
