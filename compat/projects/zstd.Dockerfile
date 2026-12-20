FROM gcc:14-bookworm AS build
WORKDIR /src
COPY . .
RUN make -j4 -C programs HAVE_ZLIB=0 HAVE_LZMA=0 HAVE_LZ4=0 zstd && strip programs/zstd
FROM debian:bookworm-slim
COPY --from=build /src/programs/zstd /usr/local/bin/
COPY README.md /input
USER 1001:1001
CMD ["sh","-ec","zstd -q /input -o /tmp/out.zst && zstd -qd /tmp/out.zst -o /tmp/out && cmp /input /tmp/out && echo roundtrip"]
