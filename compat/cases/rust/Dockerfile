FROM rust:1-alpine AS builder
WORKDIR /src
COPY Cargo.toml .
COPY src src
RUN --mount=type=cache,target=/src/target cargo build --offline --release && cp target/release/total /total
FROM scratch
COPY --from=builder /total /total
USER 65532:65532
ENTRYPOINT ["/total"]
