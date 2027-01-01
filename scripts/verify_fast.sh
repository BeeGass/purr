#!/usr/bin/env bash
# Run the local verification stages or dispatch a single just recipe under the same allocation rules.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

usage() {
  echo "Usage: $0 [--stage 0|1|2|all] or $0 -- COMMAND [ARG...]" >&2
  exit 2
}

dispatch() {
  # A scheduled invocation re-enters with the allocation's job ID.
  [[ -z "${SLURM_JOB_ID:-}" && -z "${PURR_JOB_ID:-}" ]] || return 0
  local host
  host=$(hostname -s)
  local resources=(--cpus "${VERIFY_CPUS:-4}" --mem "${VERIFY_MEM:-8G}" --time "${VERIFY_TIME:-30m}")
  if [[ "$host" == [Mm]anifold ]]; then
    command -v purr >/dev/null 2>&1 || {
      echo "Manifold requires purr for this check. Restore the scheduler CLI and run purr doctor." >&2
      exit 127
    }
    resources+=(--shards "${VERIFY_SHARDS:-1}")
  elif ! command -v purr >/dev/null 2>&1; then
    return 0
  fi
  exec purr run "${resources[@]}" --name "verify-${REPO_ROOT##*/}" -- "$@"
}

if [[ "${1:-}" == -- ]]; then
  shift
  (( $# > 0 )) || usage
  dispatch "$@"
  exec "$@"
fi

case "${1:-}" in
  "") (( $# == 0 )) || usage; STAGE=all ;;
  --stage) (( $# == 2 )) || usage; STAGE=$2 ;;
  --stage=*) (( $# == 1 )) || usage; STAGE=${1#*=} ;;
  *) usage ;;
esac
case "$STAGE" in
  0|1|all) dispatch "$REPO_ROOT/scripts/verify_fast.sh" --stage "$STAGE" ;;
  2) ;;  # Tool discovery only.
  *) usage ;;
esac

MIN_FREE_GB="${VERIFY_MIN_FREE_GB:-5}"

check_free_space() {
  local target_dir="$1"
  local probe="$target_dir"
  while [[ ! -e "$probe" && "$probe" != "/" ]]; do
    probe="$(dirname "$probe")"
  done
  local avail_kb
  avail_kb="$(df -Pk "$probe" | awk 'NR==2 {print $4}')"
  local min_kb=$((MIN_FREE_GB * 1024 * 1024))
  if [[ -n "$avail_kb" && "$avail_kb" -lt "$min_kb" ]]; then
    echo "DISK_BUDGET_FAIL: '${target_dir}' (${probe}) has $((avail_kb / 1024)) MiB free (< ${MIN_FREE_GB} GiB). Redirect CARGO_TARGET_DIR / TMPDIR." >&2
    exit 2
  fi
}

if [[ "$STAGE" != "2" ]]; then
  check_free_space "${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
  check_free_space "${TMPDIR:-/tmp}"
fi

CHECK_CFG_FLAGS="--check-cfg=cfg(kani) --check-cfg=cfg(miri) --check-cfg=cfg(loom) --check-cfg=cfg(fuzzing) --check-cfg=cfg(verus_keep_ghost) --check-cfg=cfg(creusot) --check-cfg=cfg(flux) --check-cfg=cfg(no_panic)"
export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }${CHECK_CFG_FLAGS}"
if [[ -x "${REPO_ROOT}/scripts/rustc-wrapper.sh" ]]; then
  export RUSTC_WRAPPER="${REPO_ROOT}/scripts/rustc-wrapper.sh"
elif ! command -v sccache >/dev/null 2>&1; then
  export RUSTC_WRAPPER=""
fi
export PYTHONDONTWRITEBYTECODE=1

run_stage0() {
  echo "=== [Stage 0] Polyglot AST Guardrails, Non-Vacuity Self-Test, Seam Doctor & Strict Lints ==="
  python3 -B scripts/check_api_guardrails.py --strict
  python3 -B scripts/test_guardrails_non_vacuous.py scripts/check_api_guardrails.py
  python3 -B scripts/ecosystem_seam_doctor.py --hub .
  python3 -B scripts/check_main_promotion.py --self-test
  bash scripts/check_no_harness.sh --self-test
  python3 -B scripts/check_workflows.py
  python3 -B scripts/pin_release_manifests.py --self-test
  python3 -B scripts/pin_release_manifests.py --verify-no-unpinned
  python3 -B scripts/test_pin_release_manifests.py
  python3 -B scripts/test_model_shards.py
  python3 -B scripts/test_ci_scope.py
  python3 -B scripts/test_release_notes.py
  python3 -B scripts/release_notes.py >/dev/null
  python3 -B scripts/test_simulation_runs.py
  python3 -B bench/test_gate.py
  for installer in install.sh install-transition.sh install-coexist.sh; do
    sh -n "$installer"
    bash -n "$installer"
  done
  bash tests/verify-dispatch.sh
  if [[ "$(uname -s)" == Linux ]]; then
    sh tests/installers.sh
  fi

  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets --locked --offline -- -D warnings
  cargo check --workspace --no-default-features --locked --offline

  for each in bench/plots bench/controllers packaging/windows proof/tla/tools policy packaging/lua packaging/pmi; do
    cargo fmt --manifest-path "$each/Cargo.toml" -- --check
    cargo clippy --locked --offline --manifest-path "$each/Cargo.toml" --all-targets -- -D warnings
  done

  if command -v shellcheck >/dev/null 2>&1; then
    mapfile -t sh_files < <(git ls-files '*.sh')
    if [[ ${#sh_files[@]} -gt 0 ]]; then
      shellcheck -x -S warning "${sh_files[@]}"
    fi
  fi
}

run_stage1() {
  echo "=== [Stage 1] Unit/Integration/Doc Suites, Standalone Crates & Release No-Panic Gate ==="
  # Note: purr-cli::{launch,query} and purr-node::node use custom `harness = false` runners,
  # which `cargo-nextest` rejects during listing; cap threads for cgroup safety.
  export RUST_TEST_THREADS="${VERIFY_TEST_THREADS:-4}"
  # The workspace suite includes doctests.
  cargo test --workspace --locked --offline
  CARGO_PROFILE_RELEASE_LTO=thin cargo test -p purr-sys --test ffi_and_zero_alloc --release --locked --offline
  CARGO_PROFILE_RELEASE_LTO=thin cargo test -p purr-core --test layout_and_seam_invariants --release --locked --offline
  CARGO_PROFILE_RELEASE_LTO=thin cargo test -p purr-net --test wire_and_token_security --release --locked --offline
  CARGO_PROFILE_RELEASE_LTO=thin cargo test -p purr-store --test layout_and_wire_bounds --release --locked --offline

  for each in bench/plots bench/controllers packaging/windows policy packaging/lua packaging/pmi; do
    cargo test --locked --offline --manifest-path "$each/Cargo.toml"
  done
  bash bench/controllers/check.sh
  python3 -B -m unittest discover -s sdk/python -p 'test_*.py' -v
  (
    sdk_dist=$(mktemp -d)
    trap 'rm -rf "$sdk_dist"' EXIT
    python3 -B packaging/python/build_dist.py "$sdk_dist"
  )

  if command -v cargo-deny >/dev/null 2>&1; then
    cargo deny --offline check advisories bans licenses sources
  else
    echo "  [DEFERRED_EXTERNAL(CARGO_DENY)] 'cargo-deny' not installed on host"
  fi
}

probe_external() {
  local gate_id="$1"
  local bin_name="$2"
  if command -v "$bin_name" >/dev/null 2>&1; then
    echo "  [AVAILABLE] ${gate_id} (${bin_name})"
  else
    echo "  [DEFERRED_EXTERNAL(${gate_id})] '${bin_name}' not installed on host"
  fi
}

run_stage2() {
  echo "=== [Stage 2] External Formal, UB, Supply-Chain, Hardware, GPU, ASM, Bloat, SemVer & Lean-4 Verifiers ==="
  probe_external "CARGO_KANI" "cargo-kani"
  probe_external "CARGO_CAREFUL" "cargo-careful"
  probe_external "CARGO_MUTANTS" "cargo-mutants"
  probe_external "CARGO_AUDITABLE" "cargo-auditable"
  probe_external "CARGO_DENY" "cargo-deny"
  probe_external "CARGO_AUDIT" "cargo-audit"
  probe_external "CARGO_SEMVER_CHECKS" "cargo-semver-checks"
  probe_external "VALGRIND_CTGRIND" "valgrind"
  probe_external "FLUX" "cargo-flux"
  probe_external "CARGO_NO_PANIC" "cargo-no-panic"
  probe_external "LEAN4_LAKE" "lake"
  probe_external "LEAN4CHECKER" "lean4checker"
  probe_external "JAVA_TLC" "java"
  probe_external "CARGO_SHOW_ASM" "cargo-asm"
  probe_external "LLVM_MCA" "llvm-mca"
  probe_external "OBJDUMP" "objdump"
  probe_external "CARGO_LLVM_LINES" "cargo-llvm-lines"
  probe_external "CARGO_BLOAT" "cargo-bloat"
  probe_external "GUNGRAUN" "gungraun"
  probe_external "SHELLCHECK" "shellcheck"
  probe_external "NVCC" "nvcc"
  probe_external "CLANG_TIDY" "clang-tidy"
}

case "$STAGE" in
  0) run_stage0 ;;
  1) run_stage1 ;;
  2) run_stage2 ;;
  all)
    run_stage0
    run_stage1
    run_stage2
    ;;
esac
