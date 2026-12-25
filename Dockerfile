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
# After the stub build, purge the stub sources *and* every artifact they
# fingerprinted against (binary, build-script output, deps, fingerprints) so
# the real build can never silently reuse the stub binary: preserved
# build-context mtimes would otherwise let `cargo` consider the cached
# artifacts fresh.
RUN mkdir src \
    && printf 'fn main() {}\n' > src/main.rs \
    && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src \
        target/release/magnetize \
        target/release/build/magnetize* \
        target/release/deps/magnetize* \
        target/release/deps/libmagnetize* \
        target/release/.fingerprint/magnetize* \
        target/release/.fingerprint/libmagnetize*

COPY build.rs ./
COPY src/ src/
# Fresh mtimes on the real sources so preserved timestamps can never trick
# Cargo into skipping the crate's own compilation.
RUN touch src/lib.rs src/main.rs \
    && cargo build --release --locked
# Guard: the stub binary prints no help, so a silently reused stub fails the
# build here instead of shipping a broken image. Also pins the CLI surface:
# both flags in `--help` and a stamped semver in `--version` (version-
# agnostic, so a release bump never breaks the Docker build).
RUN ./target/release/magnetize --help | grep -q -- '--config' \
    && ./target/release/magnetize --help | grep -q -- '--generate-secret' \
    && ./target/release/magnetize --version | grep -Eq '^magnetize [0-9]+\.[0-9]+\.[0-9]+'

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
