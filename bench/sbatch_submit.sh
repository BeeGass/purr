#!/usr/bin/env bash
# (b) Latency of sequential `sbatch --wrap` submissions and total time for
# parallel submitters. "held" jobs never start, so they measure submission
# alone; "live" jobs start and finish while submission continues.
SCENARIO=sbatch_submit
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
N=${N:-300}
SUBMITTERS=${SUBMITTERS:-8}
PER_SUBMITTER=${PER_SUBMITTER:-125}

up
emit_conditions

sequential() { # sequential LABEL [sbatch options...]
  local label=$1 i f=$WORK/seq.us fail=0 t0 t1 start end
  shift
  : >"$f"
  start=${EPOCHREALTIME/./}
  for ((i = 0; i < N; i++)); do
    t0=${EPOCHREALTIME/./}
    c_sbatch "$@" -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null || fail=$((fail + 1))
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$f"
  done
  end=${EPOCHREALTIME/./}
  emit "sbatch_sequential_latency_$label" "$(stats_ms "$f" |
    jq -c --argjson f "$fail" --argjson total $((end - start)) '. + {failures: $f, total_s: ($total / 1e6)}')"
}

parallel() { # parallel LABEL [sbatch options...]
  local label=$1 w i start end total=$((SUBMITTERS * PER_SUBMITTER)) fail
  shift
  rm -f "$WORK"/par.fail.*
  start=${EPOCHREALTIME/./}
  for ((w = 0; w < SUBMITTERS; w++)); do
    (
      n=0
      for ((i = 0; i < PER_SUBMITTER; i++)); do
        c_sbatch "$@" -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null || n=$((n + 1))
      done
      echo "$n" >"$WORK/par.fail.$w"
    ) &
  done
  wait
  end=${EPOCHREALTIME/./}
  fail=$(cat "$WORK"/par.fail.* | awk '{s += $1} END {print s + 0}')
  emit "sbatch_parallel_total_$label" "$(jq -nc --argjson s "$SUBMITTERS" --argjson n "$total" \
    --argjson us $((end - start)) --argjson f "$fail" \
    '{submitters: $s, jobs: $n, total_s: ($us / 1e6), jobs_per_s: (($n / $us * 1e9 | round) / 1000), failures: $f}')"
}

sequential held -H
parallel held -H
# Live jobs are not drained: the next fresh instance (or teardown) discards them.
fresh
sequential live
fresh
parallel live
