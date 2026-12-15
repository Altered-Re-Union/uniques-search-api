## Multi-stage build for Cloud Run.
##
## Example:
##   docker build -t uniques-http-api .

# Pinned to Rust 1.86 (workspace MSRV, edition 2024). Keep code compatible with
# 1.86 (avoid Rust 1.88+ let-chains) unless bumping this image and CI together.
# Optionally pin `@sha256:...` digests when hardening release builds.
FROM rust:1.86-bookworm AS builder

WORKDIR /app

# Copy workspace manifest and crates (index-core is a path dependency).
COPY Cargo.toml Cargo.lock ./
COPY index-core/ ./index-core/
COPY cli-indexer/ ./cli-indexer/
COPY uniques-http-api/ ./uniques-http-api/

RUN cargo build --release --locked -p uniques-http-api

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates \
  && rm -rf /var/lib/apt/lists/*

RUN useradd --create-home --uid 10001 --shell /usr/sbin/nologin app

ENV APP_ENV=production
ENV CONFIG_DIR=/app/config
ENV PORT=8080

WORKDIR /app

COPY --from=builder /app/target/release/uniques-http-api /app/uniques-http-api
COPY uniques-http-api/config/default.toml /app/config/default.toml
COPY deployment/production.toml /app/config/production.toml

RUN chown -R app:app /app

USER app

EXPOSE 8080

ENTRYPOINT ["/app/uniques-http-api"]
