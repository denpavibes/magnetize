# Multi-stage build: a cached dependency layer keeps rebuilds fast, and the
# runtime image ships only the release binary plus CA certificates.

FROM rust:1-bookworm AS builder

# `cmake` backs `aws-lc-sys` should the TLS/crypto tree ever pull it in
# (the current lockfile resolves to ring); keeping it makes the builder
# resilient to crypto-provider changes.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Dependency cache layer: stub sources plus the pinned manifest let `cargo
# build` bake every dependency into this layer, so source-only changes
# below recompile just the `magnetize` crate itself.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && printf 'fn main() {}\n' > src/main.rs \
    && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src/ src/
# Drop the stub crate's artifacts so the real build can never silently reuse
# the stub binary (deterministic timestamps would otherwise let `cargo`
# consider it fresh) — dependency layers above stay fully cached.
RUN rm -rf target/release/magnetize target/release/deps/magnetize* \
    target/release/deps/libmagnetize*
RUN cargo build --release --locked

FROM debian:bookworm-slim

# rustls validates against the system trust store; nothing else is installed.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Non-root runtime user matching the compose PUID/PGID convention, plus the
# directory layout both deployments share. No config or secrets are baked in.
RUN groupadd --gid 1000 magnetize \
    && useradd --uid 1000 --gid 1000 --no-create-home --shell /usr/sbin/nologin magnetize \
    && mkdir -p /etc/magnetize \
        /var/magnetize/torrents \
        /var/magnetize/downloads \
        /var/magnetize/staging \
    && chown -R 1000:1000 /etc/magnetize /var/magnetize

COPY --from=builder /build/target/release/magnetize /usr/local/bin/magnetize

USER magnetize
ENTRYPOINT ["/usr/local/bin/magnetize"]
CMD ["--config", "/etc/magnetize/magnetize.toml"]