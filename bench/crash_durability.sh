#!/usr/bin/env bash
# (h) Submit jobs, kill -9 the controller right after the last sbatch returns,
# restart it and count acknowledged jobs that are gone. Jobs are submitted held
# so none of them can start or finish.
#   burst:  N back-to-back submissions, killed immediately
#   single: one submission, killed immediately
#   paced:  10 submissions per second for 12 s, killed immediately
#   wait6s: N submissions, killed 6 s later (control)
SCENARIO=crash_durability
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
N=${N:-100}
PLAN=${PLAN:-"burst burst burst single single single paced wait6s"}

up
emit_conditions

trial=0
for variant in $PLAN; do
  trial=$((trial + 1))
  fresh
  sleep 6 # let the saves caused by startup finish
  ctl=$("$ADAPTER" controller-pid)
  count=$N
  [[ $variant == single ]] && count=1
  [[ $variant == paced ]] && count=120
  ids=()
  acked_at=()
  for ((i = 0; i < count; i++)); do
    id=$(c_sbatch --parsable -H -c1 --mem=64M -t1 -o /dev/null --wrap true)
    acked_at+=("${EPOCHREALTIME/./}")
    ids+=("${id%%;*}")
    [[ $variant == paced ]] && sleep 0.09
  done
  [[ $variant == wait6s ]] && sleep 6
  t_kill=${EPOCHREALTIME/./}
  kill -9 "$ctl"
  while [[ -d /proc/$ctl ]]; do sleep 0.01; done

  "$ADAPTER" start-controller
  present=$(c_squeue -h -t all -o %i)
  missing=0
  oldest_lost_us=0
  max_id=0
  for ((i = 0; i < ${#ids[@]}; i++)); do
    ((ids[i] > max_id)) && max_id=${ids[i]}
    if ! grep -qxF "${ids[i]}" <<<"$present"; then
      missing=$((missing + 1))
      age=$((t_kill - acked_at[i]))
      ((age > oldest_lost_us)) && oldest_lost_us=$age
    fi
  done
  next=$(c_sbatch --parsable -H -c1 --mem=64M -t1 -o /dev/null --wrap true)
  next=${next%%;*}
  reused=false
  ((next <= max_id)) && reused=true
  emit crash_trial "$(jq -nc --argjson t "$trial" --arg v "$variant" --argjson a "${#ids[@]}" \
    --argjson m "$missing" --argjson age "$oldest_lost_us" --argjson span $((t_kill - acked_at[0])) \
    --argjson last $((t_kill - acked_at[-1])) --argjson max "$max_id" --argjson next "$next" \
    --argjson reused "$reused" \
    '{trial: $t, variant: $v, acknowledged: $a, missing: $m, oldest_lost_age_s: ($age / 1e6 * 1000 | round / 1000),
      first_ack_to_kill_s: ($span / 1e6 * 1000 | round / 1000), last_ack_to_kill_ms: ($last / 1000 | round),
      highest_acked_id: $max, next_id_after_restart: $next, job_id_reused: $reused}')"
done
