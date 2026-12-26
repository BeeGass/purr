#!/usr/bin/env bash
# Builds dist/purr for the processor of this machine, in a container whose C library is old enough
# for every distribution since 2018. Needs docker.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
docker run --rm -v "$PWD:/src" -w /src almalinux:8 bash -euo pipefail -c '
    dnf install -y -q gcc
    curl -fsSL -o /tmp/rustup-init "https://static.rust-lang.org/rustup/dist/$(uname -m)-unknown-linux-gnu/rustup-init"
    chmod +x /tmp/rustup-init
    /tmp/rustup-init -y -q --profile minimal --default-toolchain none
    . "$HOME/.cargo/env"
    CARGO_TARGET_DIR=/tmp/target cargo build --release --locked -p purr
    install -D -m 755 /tmp/target/release/purr dist/purr
    chown -R --reference=Cargo.toml dist'
