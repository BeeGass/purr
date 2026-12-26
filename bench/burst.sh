#!/usr/bin/env bash
# (c) Makespan of COUNT `true` jobs as separate sbatch jobs and as one array.
#   *_idle:  from the first submit call to the last job finished, idle cluster.
#   *_drain: jobs are queued behind a blocker first; time from cancelling the
#            blocker to the last job finished (scheduling and launch only).
SCENARIO=burst
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
COUNT=${COUNT:-1000}
SUBMITTERS=${SUBMITTERS:-8}
VARIANTS=${VARIANTS:-"separate_idle array_idle separate_drain array_drain"}

up
emit_conditions

submit_separate() {
  local w i n per=$((COUNT / SUBMITTERS))
  for ((w = 0; w < SUBMITTERS; w++)); do
    n=$per
    ((w < COUNT % SUBMITTERS)) && n=$((per + 1))
    (
      for ((i = 0; i < n; i++)); do
        c_sbatch -J burst -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null
      done
    ) &
  done
  wait
}
submit_array() { c_sbatch -J burst --array="1-$COUNT" -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null; }

completed() { c_squeue -h -r -t all -o '%j %T' | awk '$1 == "burst" && $2 == "COMPLETED"' | wc -l; }

result() { # result METRIC MAKESPAN_US SUBMIT_US
  emit "$1" "$(jq -nc --argjson n "$COUNT" --argjson us "$2" --argjson sub "$3" \
    --argjson ok "$(completed)" --argjson w "$SUBMITTERS" \
    '{jobs: $n, completed: $ok, makespan_s: ($us / 1e6), jobs_per_s: (($n / $us * 1e7 | round) / 10),
      submit_s: ($sub / 1e6), submitters: $w}')"
}

for v in $VARIANTS; do
  fresh
  shape=${v%_*}
  if [[ $v == *_drain ]]; then
    bl=$(blocker)
    t0=${EPOCHREALTIME/./}
    "submit_$shape"
    ts=${EPOCHREALTIME/./}
    sleep 3
    t1=${EPOCHREALTIME/./}
    c_scancel "$bl"
    wait_empty 300 0.1
    t2=${EPOCHREALTIME/./}
    result "burst_$v" $((t2 - t1)) $((ts - t0))
  else
    t0=${EPOCHREALTIME/./}
    "submit_$shape"
    ts=${EPOCHREALTIME/./}
    wait_empty 300 0.1
    t2=${EPOCHREALTIME/./}
    result "burst_$v" $((t2 - t0)) $((ts - t0))
  fi
done
