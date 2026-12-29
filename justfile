# Developer entry points. Heavy steps should run under the machine's scheduler.

# Format, lint and test everything.
ci: fmt-check lint test

fmt-check:
    cargo fmt --all --check

lint:
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace

# Build the optimised binary.
release:
    cargo build --release -p purr

# Build the Lean proofs, audit their axioms and compare the model with the Rust code.
prove:
    proof/check.sh

# Check the TLA+ specifications, their mutants and traces of the real state machine.
model:
    proof/tla/check.sh

# Tests that need root, inside a throwaway virtual machine.
vm:
    tests/vm/run-tests.sh
    bash tests/vm/run-policy.sh
    bash tests/vm/run-gpu-mode.sh
    bash tests/vm/run-sockets.sh
    bash tests/vm/run-specialization.sh
    bash tests/vm/run-oci.sh

# Draw the figures of the documentation from the measurements in bench/results.
figures:
    cargo run --manifest-path bench/plots/Cargo.toml

# This takes a few minutes on many cores. What breaks is reported with a seed that repeats it.
#
# Play random histories with failures, and hostile requests, through the real controller.
simulate seeds="200000":
    cargo run --release -p purr-sim -- faults --seeds {{seeds}}
    cargo run --release -p purr-sim -- fuzz --seeds 10000
