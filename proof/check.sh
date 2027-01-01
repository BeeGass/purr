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
export PURR_CONFORM="$PWD/proof/.lake/build/bin/conform"
test -x "$PURR_CONFORM"
echo "== compare placement bounds, accounting windows, guest reports and quorum scans"
cargo test --locked -p purr-sim -p purr-ctld -p purr-core --lib accounting_contract
cargo test --locked -p purr-core --test lean_conformance --test scheduler_counterexamples --test lean_format7_opt --test lean_all_axes_opt
echo "== compare structured command results"
cargo test --locked -p purr-cli --lib agent::structured
echo "== compare the commits that are kept in memory"
cargo test --locked -p purr-store --lib front::
echo "== compare controller reader and durability barriers"
cargo test --locked -p purr-ctld --lib server::flow
echo "== compare Linux cgroup connection programs"
cargo test --locked -p purr-sys --lib bpf::tests
