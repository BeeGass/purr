#!/bin/sh
# Builds the Lean model and its proofs, audits what they rest on, and compares the model
# with the Rust scheduler. `PURR_CONFORM_CASES` raises the number of random problems.
set -eu

cd "$(dirname -- "$0")"
if ! command -v lake >/dev/null 2>&1; then
    PATH="$HOME/.elan/bin:$PATH"
fi
if ! command -v lake >/dev/null 2>&1; then
    echo "proof/check.sh needs Lean: install elan, which reads proof/lean-toolchain" >&2
    exit 1
fi

echo "== build"
lake build

echo "== audit"
lake env lean AuditRunner.lean

echo "== compare with the Rust scheduler"
cd ..
PURR_CONFORM="$PWD/proof/.lake/build/bin/conform" \
    cargo test -p purr-core --test lean_conformance --test scheduler_counterexamples
