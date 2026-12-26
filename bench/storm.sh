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
emit_conditions
half=$((NODE_CPUS / 2))
hold=$(c_sbatch --parsable -c"$half" --mem=1G -t 30 -J hold -o /dev/null --wrap 'sleep 900')
wait_state "$hold" RUNNING
# They need all CPUs for a long time, so they neither start nor hold back short jobs.
for ((w = 0; w < 8; w++)); do
  (for ((i = 0; i < PENDING / 8; i++)); do
    c_sbatch -c"$NODE_CPUS" --mem=64M -t 60 -o /dev/null --wrap true >/dev/null
  done) &
done
wait

measure() { # measure LABEL
  local i t0 t1 f=$WORK/$1.sbatch.us g=$WORK/$1.srun.us fail=0
  : >"$f"
  : >"$g"
  for ((i = 0; i < N; i++)); do
    t0=${EPOCHREALTIME/./}
    c_sbatch -H -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null || fail=$((fail + 1))
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$f"
    t0=${EPOCHREALTIME/./}
    timeout 60 "$BIN/srun" -p "$PART" -c1 --mem=64M -t1 true || fail=$((fail + 1))
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$g"
  done
  emit "$1_sbatch" "$(stats_ms "$f" | jq -c --argjson f "$fail" '. + {failures: $f}')"
  emit "$1_srun" "$(stats_ms "$g")"
}

measure calm

askers=()
rm -f "$WORK"/asked.*
for ((w = 0; w < ASKERS; w++)); do
  (
    n=0
    trap 'echo "$n" >"$WORK/asked.$w"; exit 0' TERM
    while :; do c_squeue >/dev/null 2>&1 && n=$((n + 1)); done
  ) &
  askers+=($!)
done
sleep 1
t0=${EPOCHREALTIME/./}
measure storm
t1=${EPOCHREALTIME/./}
kill -TERM "${askers[@]}"
wait "${askers[@]}" 2>/dev/null || true
emit storm_queries "$(cat "$WORK"/asked.* | jq -sc --argjson us $((t1 - t0)) --argjson a "$ASKERS" --argjson p "$PENDING" \
  '{askers: $a, jobs_listed: $p, queries: add, queries_per_s: (add / $us * 1e6 | round)}')"
