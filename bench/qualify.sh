#!/usr/bin/env bash
# Inside the private benchmark container. A failed workload must not hide the others.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
export RESULTS_DIR=${1:?expected an empty results directory}
selection=${2:-full}
cases=(srun_true sbatch_submit burst array_boundary storm footprint deep_queue crash_durability backfill_latency)
if [[ $selection != full ]]; then
  [[ " ${cases[*]} " == *" $selection "* && $selection != *" "* ]] || exit 2
  cases=("$selection")
fi
[[ -d $RESULTS_DIR && -z $(find "$RESULTS_DIR" -mindepth 1 -print -quit) ]] || {
  echo 'Expected an empty results directory' >&2
  exit 2
}
: "${PURR:?set PURR to the candidate executable}"
: "${BENCH_REVISION:?record the candidate source revision}"
unset N IDLE_N TIMEOUT SUBMITTERS PER_SUBMITTER VARIANTS PENDING ASKERS WATCH OBSERVE PLAN
unset BENCH_SCHED_PARAMS BENCH_DBD_PORT PURR_DAEMON_BIN
export SYSTEMS="slurm tuned purr" BENCH_SEED=0 SCENARIO_TIMEOUT=10800
export BENCH_EXTRA_CONF=MinJobAge=10800 BENCH_NODES=1 BENCH_NODE_CPUS="$(nproc)" BENCH_NODE_MEM=4096
export COUNT=200 ARRAY_SIZES="255 256 257 1000"

status=0
for scenario in "${cases[@]}"; do
  echo "== Measuring $scenario"
  if ! bash "$here/compare.sh" -r 3 "$scenario" >"$RESULTS_DIR/$scenario.log" 2>&1; then
    tail -10 "$RESULTS_DIR/$scenario.log" >&2
    status=2
    continue
  fi
  result=0
  bash "$here/gate.sh" "$RESULTS_DIR" --qualify "$scenario" >"$RESULTS_DIR/$scenario.report" 2>&1 || result=$?
  tail -1 "$RESULTS_DIR/$scenario.report"
  if ((result > status)); then status=$result; fi
done
if [[ $selection == full ]]; then
  # Cross-check all nine workloads against one machine, candidate and pair of Slurm builds.
  result=0
  bash "$here/gate.sh" "$RESULTS_DIR" --qualify full >"$RESULTS_DIR/full.report" 2>&1 || result=$?
  tail -1 "$RESULTS_DIR/full.report"
  if ((result > status)); then status=$result; fi
fi
exit "$status"
