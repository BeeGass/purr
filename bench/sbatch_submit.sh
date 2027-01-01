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
emit_conditions n="$N" submitters="$SUBMITTERS" per_submitter="$PER_SUBMITTER"

# Query outside the timed interval. Include jobs that finished during submission.
observed_jobs() {
  local actual
  actual=$(c_squeue -h -r -t all -o %i | awk '
    NF != 1 || $1 !~ /^[1-9][0-9]*$/ || seen[$1]++ { exit 1 }
    END { print NR }') || return 1
  [[ $actual == "$1" ]] || { echo "expected $1 distinct jobs, observed $actual" >&2; return 1; }
  echo "$actual"
}

sequential() { # sequential LABEL [sbatch options...]
  local label=$1 i f=$WORK/seq.us t0 t1 start end observed
  shift
  : >"$f"
  start=${EPOCHREALTIME/./}
  for ((i = 0; i < N; i++)); do
    t0=${EPOCHREALTIME/./}
    c_sbatch "$@" -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$f"
  done
  end=${EPOCHREALTIME/./}
  observed=$(observed_jobs "$N")
  emit "sbatch_sequential_latency_$label" "$(stats_ms "$f" |
    jq -c --argjson total $((end - start)) --argjson observed "$observed" \
      '. + {total_s: ($total / 1e6), observed_jobs: $observed}')"
}

parallel() { # parallel LABEL [sbatch options...]
  local label=$1 start end total=$((SUBMITTERS * PER_SUBMITTER)) prior=0 observed
  shift
  # The sequential held jobs remain queued for the parallel held phase.
  [[ $label == held ]] && prior=$N
  start=${EPOCHREALTIME/./}
  fill_queue "$total" "$SUBMITTERS" "$@" -c1 -t1
  end=${EPOCHREALTIME/./}
  observed=$(observed_jobs "$((total + prior))")
  emit "sbatch_parallel_total_$label" "$(jq -nc --argjson s "$SUBMITTERS" --argjson n "$total" \
    --argjson us $((end - start)) --argjson observed "$observed" \
    '{submitters: $s, jobs: $n, observed_jobs: $observed, total_s: ($us / 1e6),
      jobs_per_s: (($n / $us * 1e9 | round) / 1000), failures: 0}')"
}

sequential held -H
parallel held -H
# Live jobs are not drained: the next fresh instance (or teardown) discards them.
fresh
sequential live
fresh
parallel live
