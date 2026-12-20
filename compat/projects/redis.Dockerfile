FROM gcc:14-bookworm AS build
WORKDIR /src
COPY . .
ENV SOURCE_DATE_EPOCH=1704067200
# One make process owns the dependency tree for both targets.
RUN make -C src -j4 MALLOC=libc BUILD_TLS=no OPTIMIZATION=-O2 DEBUG= \
    REDIS_LDFLAGS=-Wl,--build-id=none redis-server redis-cli && \
    strip src/redis-server src/redis-cli && cat src/release.h
FROM debian:bookworm-slim
COPY --from=build /src/src/redis-server /src/src/redis-cli /usr/local/bin/
WORKDIR /tmp
USER 1001:1001
CMD ["sh","-ec","redis-server --port 0 --unixsocket /tmp/r.sock --save '' --daemonize yes; for i in $(seq 1 50); do test -S /tmp/r.sock && break; sleep .1; done; redis-cli -s /tmp/r.sock SET counter 41; redis-cli -s /tmp/r.sock INCR counter; redis-cli -s /tmp/r.sock SHUTDOWN NOSAVE"]
