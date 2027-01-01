# Developer entry points share the scheduler selection in scripts/verify_fast.sh.

# Run the local guardrails, Rust and Python suites, and external tool inventory.
ci:
    scripts/verify_fast.sh --stage all

# Complete each commit mode before starting the next. Requires Linux with a user systemd session.
test-modes:
    scripts/verify_fast.sh -- bash scripts/test_commit_modes.sh

# Compare the release build with stock and tuned Slurm in a private Linux container.
bench-slurm scenario="full":
    VERIFY_CPUS="${VERIFY_CPUS:-8}" VERIFY_MEM="${VERIFY_MEM:-14G}" VERIFY_TIME="${VERIFY_TIME:-8h}" \
        scripts/verify_fast.sh -- bash bench/slurm/run.sh --build {{quote(scenario)}}

# Select one part of local CI.
verify stage="all":
    scripts/verify_fast.sh --stage {{quote(stage)}}

# Six-policy candidates by default. Use "full" or "quick" for the 19 reference policies.
controllers campaign="candidate":
    VERIFY_CPUS="${VERIFY_CPUS:-6}" VERIFY_MEM="${VERIFY_MEM:-12G}" VERIFY_TIME="${VERIFY_TIME:-1h}" \
        scripts/verify_fast.sh -- bash bench/controllers/run.sh {{quote(campaign)}}

# Return the operational verdict, including any unmet or unobserved requirements.
controller-gate:
    scripts/verify_fast.sh -- bash bench/controllers/verdict.sh

fmt-check:
    scripts/verify_fast.sh -- cargo fmt --all --check

lint:
    scripts/verify_fast.sh -- cargo clippy --workspace --all-targets --locked -- -D warnings

test:
    scripts/verify_fast.sh -- cargo test --workspace --locked

# Build the optimised binary.
release:
    scripts/verify_fast.sh -- cargo build --release --locked -p purr

# Build the Lean proofs, audit their axioms and compare the model with the Rust code.
prove:
    scripts/verify_fast.sh -- proof/check.sh

# Check the TLA+ specifications, their mutants and traces of the real state machine.
model:
    VERIFY_CPUS="${VERIFY_CPUS:-8}" VERIFY_MEM="${VERIFY_MEM:-16G}" VERIFY_TIME="${VERIFY_TIME:-6h}" \
        TLC_JOBS="${TLC_JOBS:-3}" TLC_WORKERS="${TLC_WORKERS:-2}" TLC_HEAP="${TLC_HEAP:-3g}" \
        TRACE_JOBS="${TRACE_JOBS:-2}" scripts/verify_fast.sh -- proof/tla/check.sh

alias models := model

# Tests that need root, inside a throwaway virtual machine.
vm:
    scripts/verify_fast.sh -- tests/vm/run-tests.sh
    scripts/verify_fast.sh -- bash tests/vm/run-policy.sh
    scripts/verify_fast.sh -- bash tests/vm/run-gpu-mode.sh
    scripts/verify_fast.sh -- bash tests/vm/run-sockets.sh
    scripts/verify_fast.sh -- bash tests/vm/run-specialization.sh
    scripts/verify_fast.sh -- bash tests/vm/run-oci.sh

# Draw the figures of the documentation from the measurements in bench/results.
figures:
    scripts/verify_fast.sh -- cargo run --locked --manifest-path bench/plots/Cargo.toml

# This takes a few minutes on many cores. What breaks is reported with a seed that repeats it.
#
# Play random histories with failures, and hostile requests, through the real controller.
simulate seeds="200000":
    VERIFY_TIME="${VERIFY_TIME:-2h}" scripts/verify_fast.sh -- cargo run --release --locked -p purr-sim -- faults --seeds {{quote(seeds)}}
    VERIFY_TIME="${VERIFY_TIME:-2h}" scripts/verify_fast.sh -- cargo run --release --locked -p purr-sim -- fuzz --seeds 10000
