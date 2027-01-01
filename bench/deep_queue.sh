#!/usr/bin/env bash
# (d) About 10,000 pending jobs that cannot start: client latencies and the
# scheduler cycle times that sdiag reports.
SCENARIO=deep_queue
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
PENDING=${PENDING:-10000}
SUBMITTERS=${SUBMITTERS:-16}
OBSERVE=${OBSERVE:-75}

up
emit_conditions pending="$PENDING" submitters="$SUBMITTERS" observe="$OBSERVE"
blocker >/dev/null

t0=${EPOCHREALTIME/./}
fill_queue "$PENDING" "$SUBMITTERS" -c1 -t1
t1=${EPOCHREALTIME/./}
pending=$(pending_count "$PENDING")
emit queue_fill "$(jq -nc --argjson n "$PENDING" --argjson s "$SUBMITTERS" --argjson us $((t1 - t0)) \
  --argjson p "$pending" \
  '{jobs: $n, submitters: $s, total_s: ($us / 1e6), jobs_per_s: ($n / $us * 1e6 | floor), failures: 0, pending_after: $p}')"

sleep 5
reset_scheduler_stats
reset_at=$SECONDS
listed=$(c_squeue -h -t PD -o %i)
mapfile -t ids <<<"$listed"
((${#ids[@]} == PENDING))

timed() { # timed METRIC COUNT COMMAND...   ({id} is replaced by a pending job id)
  local metric=$1 count=$2 i f=$WORK/t.us t0 t1
  shift 2
  : >"$f"
  for ((i = 0; i < count; i++)); do
    local cmd=("${@//\{id\}/${ids[i * PENDING / count]}}")
    t0=${EPOCHREALTIME/./}
    "${cmd[@]}" >/dev/null
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$f"
  done
  emit "$metric" "$(stats_ms "$f")"
}

timed squeue_all 20 c_squeue
timed squeue_one_job 50 c_squeue -j '{id}'
timed scontrol_show_job 50 c_scontrol show job '{id}'
timed sinfo 20 c_sinfo
timed sbatch_deep_queue 100 c_sbatch -c1 --mem=64M -t1 -o /dev/null --wrap true
timed scancel_pending "$((PENDING < 50 ? PENDING : 50))" c_scancel '{id}'

# Keep the queue changing so both schedulers have reason to run, then read the
# cycle statistics accumulated since the reset.
while ((SECONDS - reset_at < OBSERVE)); do
  c_sbatch -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null
  sleep 4
done
emit sched_stats "$(sdiag_json | jq -c --argjson s $((SECONDS - reset_at)) '. + {window_s: $s}')"
c_sdiag >"$RESULTS_DIR/$RUN_TAG.sdiag.txt"
