#!/usr/bin/env bash
# One complete Linux package run per mode with an independent result for each.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -z ${SLURM_JOB_ID:-} && -z ${PURR_JOB_ID:-} && $(hostname -s) == Manifold ]]; then
  exec scripts/verify_fast.sh -- bash scripts/test_commit_modes.sh
fi
if ! systemctl --user show-environment >/dev/null 2>&1; then
  echo 'The live cluster tests require a user systemd session.' >&2
  exit 2
fi
for var in $(compgen -e); do
  case $var in
    PURR_* | SLURM* | SBATCH_* | SRUN_* | SALLOC_* | SQUEUE_* | SCONTROL_* | SCANCEL_*) unset "$var" ;;
  esac
done
umask 077
logs=$(mktemp -d "${TMPDIR:-/tmp}/purr-mode-tests.XXXXXXXX")
echo "Full logs in $logs"
export RUST_TEST_THREADS=${RUST_TEST_THREADS:-4}
failed=0
for mode in disk crash fast; do
  echo "== $mode"
  log="$logs/$mode.log"
  status=0
  PURR_TEST_COMMIT_MODE="$mode" cargo test --offline --locked --no-fail-fast -p purr -- --nocapture >"$log" 2>&1 || status=$?
  if ((status)) || grep -q 'skipped: no systemd user session' "$log" ||
     ! grep -Eq 'Running tests/cluster/main\.rs' "$log"; then
    echo "$mode failed or lacks live cluster coverage (exit $status)" >&2
    grep -E 'FAILED|panicked at|skipped: no systemd|^error' "$log" | tail -20 >&2 || true
    failed=1
  fi
  if ! awk '
    /^test result: ok\./ {passed+=$4; failures+=$6; ignored+=$8; filtered+=$12}
    END {
      printf "%d passed, %d failed, %d ignored, %d filtered\n", passed, failures, ignored, filtered
      exit (passed==0 || failures!=0 || filtered!=0)
    }' "$log"; then
    failed=1
  fi
done
exit "$failed"
