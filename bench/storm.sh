#!/usr/bin/env bash
# (f) A storm of queries: ASKERS loops that list all of PENDING waiting jobs as fast as they can.
# How long do submitting and starting a job take meanwhile, compared with before? Half of the
# node's CPUs stay free, so that a job can start at once.
SCENARIO=storm
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
PENDING=${PENDING:-5000}
ASKERS=${ASKERS:-16}
N=${N:-60}

up
emit_conditions n="$N" pending="$PENDING" askers="$ASKERS"
half=$((NODE_CPUS / 2))
hold=$(c_sbatch --parsable -c"$half" --mem=1G -t 4:00:00 -J hold -o /dev/null --wrap 'sleep 10800')
wait_state "$hold" RUNNING
# They need all CPUs for a long time, so they neither start nor hold back short jobs.
fill_queue "$PENDING" 8 -J query-load -c"$NODE_CPUS" -t60

# The foreground submissions are held, so a total pending count could conceal
# a missing member of the original workload.
cohort() {
  local actual
  [[ $(job_state "$hold") == RUNNING ]] || { echo "storm blocker stopped" >&2; return 1; }
  actual=$(c_squeue -h -t PD -o %j | awk '$1 == "query-load" {n++} END {print n + 0}') || return 1
  [[ $actual == "$PENDING" ]] || { echo "expected $PENDING query-load jobs, observed $actual" >&2; return 1; }
  echo "$actual"
}
cohort >/dev/null

measure() { # measure LABEL
  local i t0 t1 f=$WORK/$1.sbatch.us g=$WORK/$1.srun.us
  : >"$f"
  : >"$g"
  for ((i = 0; i < N; i++)); do
    t0=${EPOCHREALTIME/./}
    c_sbatch -H -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$f"
    t0=${EPOCHREALTIME/./}
    timeout 120 "$BIN/srun" -p "$PART" -c1 --mem=64M -t1 true
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$g"
  done
}

report() {
  emit "$1_sbatch" "$(stats_ms "$WORK/$1.sbatch.us")"
  emit "$1_srun" "$(stats_ms "$WORK/$1.srun.us")"
}

measure calm
report calm
cohort >/dev/null

askers=()
reports=()
rm -f "$WORK"/asked.* "$WORK"/ready.* "$WORK/stop"
trap 'touch "$WORK/stop"; wait; down' EXIT
for ((w = 0; w < ASKERS; w++)); do
  reports+=("$WORK/asked.$w")
  (
    n=0
    start=${EPOCHREALTIME/./}
    while [[ ! -e $WORK/stop ]]; do
      c_squeue >/dev/null || exit 1
      end=${EPOCHREALTIME/./}
      n=$((n + 1))
      if ((n == 1)); then : >"$WORK/ready.$w"; fi
    done
    ((n > 0 && end > start))
    printf '[%d,%s,%s]\n' "$n" "$start" "$end" >"$WORK/asked.$w"
  ) &
  askers+=($!)
done
# Every worker must have completed a query before timing the foreground calls.
for ((w = 0; w < ASKERS; w++)); do
  while [[ ! -e $WORK/ready.$w ]]; do
    kill -0 "${askers[w]}" 2>/dev/null || { echo "query worker $w exited before ready" >&2; exit 1; }
    sleep 0.01
  done
done
measure storm
: >"$WORK/stop"
wait_workers "${askers[@]}"
pending_after=$(cohort)
report storm
# Count through the last successful query, excluding report formatting and reaping.
summary=$(jq -esc --argjson a "$ASKERS" --argjson p "$PENDING" --argjson after "$pending_after" \
  'if length != $a or any(.[]; .[0] < 1 or .[2] <= .[1]) then error("invalid query worker") else
    ((map(.[2]) | max) - (map(.[1]) | min)) as $us |
    map(.[0]) as $counts | ($counts | add) as $n |
    {askers: $a, jobs_listed: $p, pending_after: $after, queries: $n, worker_queries: $counts,
     elapsed_us: $us, total_s: ($us / 1e6), queries_per_s: ($n / $us * 1e6 | round),
     failures: 0} end' "${reports[@]}")
emit storm_queries "$summary"
