#!/usr/bin/env bash
# Observe both sides of the large-array boundary with real task start markers.
SCENARIO=array_boundary
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
ARRAY_SIZES=${ARRAY_SIZES:-"255 256 257 1000"}
up
emit_conditions sizes="$ARRAY_SIZES"
cat >"$WORK/array-task.sh" <<'TASK'
#!/bin/bash
set -euC
printf '%s\n' "${EPOCHREALTIME/./}" >"$1/$SLURM_ARRAY_TASK_ID.us"
TASK
chmod +x "$WORK/array-task.sh"

for size in $ARRAY_SIZES; do
  [[ $size =~ ^[1-9][0-9]*$ ]]
  fresh
  marks=$(mktemp -d "$WORK/markers.XXXXXX")
  start=${EPOCHREALTIME/./}
  c_sbatch -J boundary --array="1-$size" -c1 --mem=64M -t1 -o /dev/null "$WORK/array-task.sh" "$marks" >/dev/null
  ack=${EPOCHREALTIME/./}
  c_sinfo -h >/dev/null
  next=${EPOCHREALTIME/./}
  wait_empty "${SCENARIO_TIMEOUT:-300}" 0.01
  end=${EPOCHREALTIME/./}
  completed=$(c_squeue -h -r -t all -o '%j %T' | awk '$1 == "boundary" && $2 == "COMPLETED"' | wc -l)
  [[ $completed == "$size" ]] || { echo "completed $completed of $size tasks" >&2; exit 1; }
  first=$end
  for ((task=1; task<=size; task++)); do
    read -r stamp <"$marks/$task.us"
    [[ $stamp =~ ^[0-9]+$ && $stamp -ge $start && $stamp -le $end ]]
    ((stamp >= first)) || first=$stamp
  done
  emit array_timing "$(jq -nc --argjson n "$size" --argjson completed "$completed" \
    --argjson ack "$((ack-start))" --argjson first "$((first-start))" \
    --argjson next "$((next-ack))" --argjson end "$((end-start))" \
    '{jobs:$n, completed:$completed, failures:0, ack_us:$ack, first_task_us:$first,
      sinfo_after_ack_us:$next, makespan_us:$end}')"
done
