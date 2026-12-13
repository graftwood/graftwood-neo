FROM rust:1-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release -p gw-server -p gw-cache

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/graftwood-server /usr/local/bin/graftwood-server
COPY --from=builder /src/target/release/graftwood-cache /usr/local/bin/graftwood-cache

EXPOSE 8080 8081

ENTRYPOINT ["graftwood-server"]
CMD ["--listen", "0.0.0.0:8080", "--data-dir", "/var/lib/graftwood"]
