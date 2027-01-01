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
emit_conditions count="$COUNT" submitters="$SUBMITTERS" variants="$VARIANTS"

submit_separate() { fill_queue "$COUNT" "$SUBMITTERS" -J burst -c1 -t1; }
submit_array() { c_sbatch -J burst --array="1-$COUNT" -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null; }

completed() { c_squeue -h -r -t all -o '%j %T' | awk '$1 == "burst" && $2 == "COMPLETED"' | wc -l; }

result() { # result METRIC MAKESPAN_US SUBMIT_US
  local ok submitters=$SUBMITTERS
  ok=$(completed)
  [[ $ok == "$COUNT" ]] || { echo "completed $ok of $COUNT jobs" >&2; exit 1; }
  [[ $1 == burst_array_* ]] && submitters=1
  emit "$1" "$(jq -nc --argjson n "$COUNT" --argjson us "$2" --argjson sub "$3" \
    --argjson ok "$ok" --argjson w "$submitters" \
    '{jobs: $n, completed: $ok, failures: 0, makespan_s: ($us / 1e6), jobs_per_s: (($n / $us * 1e7 | round) / 10),
      submit_s: ($sub / 1e6), submitters: $w}')"
}

for v in $VARIANTS; do
  case $v in separate_idle | array_idle | separate_drain | array_drain) ;; *) exit 2 ;; esac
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
    wait_empty "${SCENARIO_TIMEOUT:-300}" 0.1
    t2=${EPOCHREALTIME/./}
    result "burst_$v" $((t2 - t1)) $((ts - t0))
  else
    t0=${EPOCHREALTIME/./}
    "submit_$shape"
    ts=${EPOCHREALTIME/./}
    wait_empty "${SCENARIO_TIMEOUT:-300}" 0.1
    t2=${EPOCHREALTIME/./}
    result "burst_$v" $((t2 - t0)) $((ts - t0))
  fi
done
