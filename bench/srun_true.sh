#!/usr/bin/env bash
# (a) Latency of sequential `srun -n1 -c1 --mem=64M -t1 true` on an idle cluster.
SCENARIO=srun_true
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
N=${N:-100}

up
emit_conditions

# Cost of starting one trivial process from this shell, for scale.
f=$WORK/exec.us
: >"$f"
for ((i = 0; i < N; i++)); do
  t0=${EPOCHREALTIME/./}
  /usr/bin/true
  t1=${EPOCHREALTIME/./}
  echo $((t1 - t0)) >>"$f"
done
emit exec_true_baseline "$(stats_ms "$f")"

# One round trip to the controller (squeue on an empty queue).
f=$WORK/rpc.us
: >"$f"
for ((i = 0; i < N; i++)); do
  t0=${EPOCHREALTIME/./}
  c_squeue -h >/dev/null
  t1=${EPOCHREALTIME/./}
  echo $((t1 - t0)) >>"$f"
done
emit squeue_empty_latency "$(stats_ms "$f")"

for i in 1 2 3; do c_srun -n1 -c1 --mem=64M -t1 true; done

f=$WORK/srun.us
: >"$f"
fail=0
for ((i = 0; i < N; i++)); do
  t0=${EPOCHREALTIME/./}
  c_srun -n1 -c1 --mem=64M -t1 true || fail=$((fail + 1))
  t1=${EPOCHREALTIME/./}
  echo $((t1 - t0)) >>"$f"
done
emit srun_true_latency "$(stats_ms "$f" | jq -c --argjson f "$fail" '. + {failures: $f}')"
# Raw samples for the latency distribution.
awk '{printf "%.2f\n", $1 / 1000}' "$f" >"$RESULTS_DIR/$RUN_TAG.samples_ms"
