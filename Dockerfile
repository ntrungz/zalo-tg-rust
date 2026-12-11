# Stage 1: Build the Rust release binary
FROM rust:1-bookworm AS builder
WORKDIR /app

# Cache dependencies before copying source
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release \
    && rm -rf src

COPY src ./src
RUN touch src/main.rs && cargo build --release

# Stage 2: Minimal runtime image with ffmpeg
FROM debian:bookworm-slim AS runner
WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates ffmpeg git \
    && rm -rf /var/lib/apt/lists/*

# Deterministic non-root user
RUN groupadd -g 10001 zalotg \
    && useradd -m -u 10001 -g 10001 -s /usr/sbin/nologin zalotg

COPY --from=builder --chown=zalotg:zalotg /app/target/release/zalo-tg /app/zalo-tg

USER zalotg

CMD ["/app/zalo-tg"]
