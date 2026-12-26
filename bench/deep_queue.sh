#!/usr/bin/env bash
# (d) About 10,000 pending jobs that cannot start: client latencies and the
# scheduler cycle times that sdiag reports.
SCENARIO=deep_queue
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
PENDING=${PENDING:-10000}
SUBMITTERS=${SUBMITTERS:-16}
OBSERVE=${OBSERVE:-75}

up
emit_conditions
bl=$(blocker)

t0=${EPOCHREALTIME/./}
fails=$(fill_queue "$PENDING" "$SUBMITTERS")
t1=${EPOCHREALTIME/./}
pending=$(c_squeue -h -t PD -o %i | wc -l)
emit queue_fill "$(jq -nc --argjson n "$PENDING" --argjson s "$SUBMITTERS" --argjson us $((t1 - t0)) \
  --argjson f "$fails" --argjson p "$pending" \
  '{jobs: $n, submitters: $s, total_s: ($us / 1e6), jobs_per_s: ($n / $us * 1e6 | floor), failures: $f, pending_after: $p}')"

sleep 5
c_sdiag --reset >/dev/null
reset_at=$SECONDS
mapfile -t ids < <(c_squeue -h -t PD -o %i | awk -v n="$PENDING" 'NR % 97 == 0')

timed() { # timed METRIC COUNT COMMAND...   ({id} is replaced by a pending job id)
  local metric=$1 count=$2 i f=$WORK/t.us fail=0 t0 t1
  shift 2
  : >"$f"
  for ((i = 0; i < count; i++)); do
    local cmd=("${@//\{id\}/${ids[i % ${#ids[@]}]}}")
    t0=${EPOCHREALTIME/./}
    "${cmd[@]}" >/dev/null || fail=$((fail + 1))
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$f"
  done
  emit "$metric" "$(stats_ms "$f" | jq -c --argjson f "$fail" '. + {failures: $f}')"
}

timed squeue_all 20 c_squeue
timed squeue_one_job 50 c_squeue -j '{id}'
timed scontrol_show_job 50 c_scontrol show job '{id}'
timed sinfo 20 c_sinfo
timed sbatch_deep_queue 100 c_sbatch -c1 --mem=64M -t1 -o /dev/null --wrap true
timed scancel_pending 50 c_scancel '{id}'

# Keep the queue changing so both schedulers have reason to run, then read the
# cycle statistics accumulated since the reset.
while ((SECONDS - reset_at < OBSERVE)); do
  c_sbatch -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null
  sleep 4
done
emit sched_stats "$(sdiag_json | jq -c --argjson s $((SECONDS - reset_at)) '. + {window_s: $s}')"
c_sdiag >"$RESULTS_DIR/$RUN_TAG.sdiag.txt"
