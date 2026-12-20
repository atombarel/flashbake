FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release --bin rg -j 4 && cp target/release/rg /rg
FROM debian:bookworm-slim
COPY --from=build /rg /usr/local/bin/
COPY crates/core /corpus/
USER 65532:65532
ENTRYPOINT ["rg","--no-config","--sort","path","-l","fn main","/corpus"]
