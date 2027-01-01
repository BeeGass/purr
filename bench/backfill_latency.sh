#!/usr/bin/env bash
# (e) A large job is blocked at the head of the queue. How long until a small,
# short job that fits right now actually starts? The job itself records its
# start time, so the number is submit call to job process running. (In nanoseconds, since %6N
# of the coreutils in recent Ubuntu releases drops leading zeros.)
SCENARIO=backfill_latency
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
N=${N:-12}
IDLE_N=${IDLE_N:-8}
TIMEOUT=${TIMEOUT:-150}

up
emit_conditions n="$N" idle_n="$IDLE_N" timeout="$TIMEOUT"
# Identical jitter sequence within a round regardless of the system order.
RANDOM=$((${BENCH_SEED:-1} + ${BENCH_ROUND:-1}))

declare -A sent
submit_timed() { # submit_timed TAG
  rm -f "$WORK/start.$1"
  sent[$1]=${EPOCHREALTIME/./}
  c_sbatch -c1 --mem=64M -t1 -o /dev/null --wrap "date +%s%N >'$WORK/start.$1'" >/dev/null
}

wait_started() { # wait_started TAG...
  local deadline=$((SECONDS + TIMEOUT)) t
  for t in "$@"; do
    while [[ ! -s $WORK/start.$t ]]; do
      ((SECONDS < deadline)) || { echo "job $t did not start" >&2; return 1; }
      sleep 0.02
    done
  done
}

report() { # report METRIC TAG...
  local metric=$1 t f=$WORK/lat.us
  shift
  : >"$f"
  for t in "$@"; do
    [[ -s $WORK/start.$t ]] && echo $(($(<"$WORK/start.$t") / 1000 - sent[$t])) >>"$f"
  done
  emit "$metric" "$(stats_ms "$f" | jq -c --arg s "$(awk '{printf "%s%.0f", (NR > 1 ? " " : ""), $1 / 1000}' "$f")" \
    '. + {samples_ms: ($s | split(" ") | map(tonumber))}')"
}

# Baselines on an idle cluster: after at least 4.5 s of quiet, and immediately
# after the previous job finished.
idle=()
for ((i = 0; i < IDLE_N; i++)); do
  gap=$((4500 + RANDOM % 1000))
  sleep "$((gap / 1000)).$(printf '%03d' $((gap % 1000)))"
  submit_timed "idle$i"
  wait_started "idle$i"
  idle+=("idle$i")
  wait_empty 30
done
report submit_to_start_idle_quiet "${idle[@]}"
b2b=()
for ((i = 0; i < IDLE_N; i++)); do
  submit_timed "b2b$i"
  wait_started "b2b$i"
  b2b+=("b2b$i")
  wait_empty 30
done
report submit_to_start_idle_back_to_back "${b2b[@]}"

head=$(c_sbatch --parsable -c"$((NODE_CPUS / 2))" --mem=1G -t 5:00:00 -J bf-running -o /dev/null --wrap 'sleep 900')
wait_state "$head" RUNNING
big=$(c_sbatch --parsable -N "$NODES" --exclusive --mem=1G -t 1:00:00 -J bf-blocked -o /dev/null --wrap 'sleep 900')
sleep 5
[[ $(job_state "$big") == PENDING ]]

tags=()
for ((i = 0; i < N; i++)); do
  # Jittered gap so submissions land at different phases of the backfill timer.
  gap=$((2000 + RANDOM % 4000))
  sleep "$((gap / 1000)).$(printf '%03d' $((gap % 1000)))"
  submit_timed "s$i"
  tags+=("s$i")
done
wait_started "${tags[@]}"
report submit_to_start_behind_blocked_job "${tags[@]}"
emit sched_stats "$(sdiag_json)"
[[ $(job_state "$big") == PENDING ]] || { echo "blocked job started during the test" >&2; exit 1; }
