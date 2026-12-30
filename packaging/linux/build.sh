#!/usr/bin/env bash
# Builds dist/bin/{purr,purr-daemon}, dist/lib/libpmi{,2}.so, and dist/completions/* for the
# processor of this machine, in a container whose C library is old enough for every distribution
# since 2018. Needs docker.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
docker run --rm -v "$PWD:/src" -w /src almalinux:8 bash -euo pipefail -c '
    dnf install -y -q gcc
    curl -fsSL -o /tmp/rustup-init "https://static.rust-lang.org/rustup/dist/$(uname -m)-unknown-linux-gnu/rustup-init"
    chmod +x /tmp/rustup-init
    /tmp/rustup-init -y -q --profile minimal --default-toolchain none
    . "$HOME/.cargo/env"
    CARGO_TARGET_DIR=/tmp/target cargo build --release --locked -p purr --bin purr --bin purr-daemon
    CARGO_TARGET_DIR=/tmp/target-pmi cargo build --release --locked --manifest-path packaging/pmi/Cargo.toml
    install -D -m 755 /tmp/target/release/purr dist/bin/purr
    install -D -m 755 /tmp/target/release/purr-daemon dist/bin/purr-daemon
    install -D -m 755 /tmp/target-pmi/release/libpurr_pmi.so dist/lib/libpmi.so
    install -D -m 755 /tmp/target-pmi/release/libpurr_pmi.so dist/lib/libpmi2.so
    mkdir -p dist/completions
    dist/bin/purr completions bash > dist/completions/purr.bash
    dist/bin/purr completions zsh > dist/completions/_purr
    dist/bin/purr completions fish > dist/completions/purr.fish
    chown -R --reference=Cargo.toml dist'
