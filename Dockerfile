# One multi-stage image carries all three binaries; Compose picks the command.

FROM rust:1-slim-bookworm AS builder

WORKDIR /build

RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations

RUN cargo build --release --locked --bins

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home notifier

COPY --from=builder /build/target/release/notifier-api /usr/local/bin/notifier-api
COPY --from=builder /build/target/release/notifier-worker /usr/local/bin/notifier-worker
COPY --from=builder /build/target/release/notifier-migrate /usr/local/bin/notifier-migrate

USER notifier
EXPOSE 8080 8081

CMD ["/usr/local/bin/notifier-api"]
