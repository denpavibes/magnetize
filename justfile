set shell := ["bash", "-euo", "pipefail", "-c"]

fmt:
    cargo fmt --check

lint:
    cargo clippy --all-targets --all-features -- -D warnings

test:
    cargo nextest run

cov:
    cargo llvm-cov nextest \
        --ignore-filename-regex '(src/main\.rs|src/bot/wire\.rs)' \
        --fail-under-lines 85

check: fmt lint cov