FROM rust:1.96-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY bundles ./bundles
RUN cargo build --release --bin openharness

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git ripgrep \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /src/target/release/openharness /usr/local/bin/openharness
EXPOSE 8787
ENTRYPOINT ["openharness"]
CMD ["serve", "--host", "0.0.0.0", "--port", "8787"]
