# SPDX-FileCopyrightText: The endjine authors
# SPDX-License-Identifier: CC0-1.0

# just manual: https://github.com/casey/just/#readme

_default:
    @just --list

# Format source code
fmt:
    cargo fmt --all

# Run clippy
clippy:
    CARGO_BUILD_WARNINGS=deny cargo clippy --locked --workspace --no-deps --all-targets
    CARGO_BUILD_WARNINGS=deny cargo hack clippy --locked --workspace --no-deps --no-default-features --all-targets
    CARGO_BUILD_WARNINGS=deny cargo clippy --locked --workspace --no-deps --all-targets --all-features

# Run unit tests
test:
    RUST_BACKTRACE=1 cargo test --locked --workspace -- --nocapture
    RUST_BACKTRACE=1 cargo test --locked --workspace --all-features -- --nocapture

# Set up (and update) tooling
setup:
    # Ignore rustup failures, because not everyone might use it
    rustup self update || true
    # cargo-edit is needed for `cargo upgrade`
    cargo install just cargo-deny cargo-edit cargo-hack
    pip install -U pre-commit
    #pre-commit install --hook-type commit-msg --hook-type pre-commit

# Upgrade (and update) dependencies
upgrade: setup
    pre-commit autoupdate --freeze
    cargo upgrade --incompatible --pinned
    cargo update

# Run pre-commit hooks
pre-commit:
    pre-commit run --all-files

# Audit dependencies
audit-dependencies:
    cargo deny check
