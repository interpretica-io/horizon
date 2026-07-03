FROM rust:1.92-bookworm AS builder
WORKDIR /app

# Cache dependencies: build a dummy binary that has the same deps as ours.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && echo 'fn main() {}' > src/main.rs \
    && cargo build --release \
    && rm -rf src target/release/horizon target/release/deps/horizon-*

# Real build.
COPY src ./src
COPY migrations ./migrations
RUN touch src/main.rs && cargo build --release

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /app/target/release/horizon /usr/local/bin/horizon
RUN mkdir -p /app/logs /app/secrets /app/hooks.d
EXPOSE 8080
ENTRYPOINT ["horizon"]
CMD ["serve", "/app/settings.json"]
