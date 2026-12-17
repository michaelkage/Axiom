# syntax=docker/dockerfile:1.7

FROM rust:1.85-slim-bookworm AS coordinator-build
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY runtime-rs/ ./runtime-rs/
RUN cargo build --release --manifest-path runtime-rs/Cargo.toml --bin axiom-cloud-coordinator

FROM node:22-bookworm-slim AS runtime
ENV NODE_ENV=production \
    AXIOM_CLOUD_COORDINATOR_BIN=/usr/local/bin/axiom-cloud-coordinator
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git libssl3 \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=coordinator-build /src/runtime-rs/target/release/axiom-cloud-coordinator /usr/local/bin/axiom-cloud-coordinator
COPY worker-host/ ./worker-host/
COPY desktop/ ./desktop/
RUN chmod 0755 /usr/local/bin/axiom-cloud-coordinator \
    && chown -R node:node /app
USER node
WORKDIR /app/worker-host
EXPOSE 8788
CMD ["node", "cloud-api-entrypoint.cjs"]
