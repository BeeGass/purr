#!/usr/bin/env bash
# Measure query pressure against a held backlog, then test whether short jobs
# make progress past an equally deep, eligible backlog on a fresh controller.
SCENARIO=storm
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
PENDING=${PENDING:-5000}
ASKERS=${ASKERS:-16}
N=${N:-60}
deadline_s=120

up
emit_conditions n="$N" pending="$PENDING" askers="$ASKERS" backlog=held progress=active deadline_s="$deadline_s"
half=$((NODE_CPUS / 2))
timer=
probe=

cleanup() {
  : >"$WORK/stop"
  if [[ -n $timer ]]; then kill "$timer" 2>/dev/null || true; fi
  if [[ -n $probe ]]; then kill "$probe" 2>/dev/null || true; fi
  wait
  down
}
trap cleanup EXIT

populate() {
  hold=$(c_sbatch --parsable -c"$half" --mem=1G -t 4:00:00 -J hold -o /dev/null --wrap 'sleep 10800')
  wait_state "$hold" RUNNING
  fill_queue "$PENDING" 8 "$@" -J query-load -c"$NODE_CPUS" -t60
  cohort >/dev/null
}

# The foreground submissions are held, so a total pending count could conceal
# a missing member of the original workload.
cohort() {
  local actual
  [[ $(job_state "$hold") == RUNNING ]] || { echo "storm blocker stopped" >&2; return 1; }
  actual=$(c_squeue -h -t PD -o '%j %i' | awk '
    $1 == "probe" {exit 1}
    $1 == "query-load" {
      if (NF != 2 || $2 !~ /^[1-9][0-9]*$/ || seen[$2]++) exit 1
      n++
    }
    END {print n + 0}') || return 1
  [[ $actual == "$PENDING" ]] || { echo "expected $PENDING query-load jobs, observed $actual" >&2; return 1; }
  echo "$actual"
}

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
    timeout "$deadline_s" "$BIN/srun" -p "$PART" -c1 --mem=64M -t1 true
    t1=${EPOCHREALTIME/./}
    echo $((t1 - t0)) >>"$g"
  done
}

report() {
  emit "$1_sbatch" "$(stats_ms "$WORK/$1.sbatch.us")"
  emit "$1_srun" "$(stats_ms "$WORK/$1.srun.us")"
}

start_workers() {
  local w n start end
  askers=()
  reports=()
  rm -f "$WORK"/asked.* "$WORK"/ready.* "$WORK/stop"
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
}

stop_workers() {
  : >"$WORK/stop"
  wait_workers "${askers[@]}"
  # Count through the last successful query, excluding formatting and reaping.
  queries=$(jq -esc --argjson a "$ASKERS" \
    'if length != $a or any(.[]; .[0] < 1 or .[2] <= .[1]) then error("invalid query worker") else
      ((map(.[2]) | max) - (map(.[1]) | min)) as $us |
      map(.[0]) as $counts | ($counts | add) as $n |
      {askers: $a, queries: $n, worker_queries: $counts, elapsed_us: $us, total_s: ($us / 1e6),
       queries_per_s: ($n / $us * 1e6 | round), failures: 0} end' "${reports[@]}")
}

# At the deadline require a live client AND exactly one pending job with
# this name. The cohort check rules out a leftover probe before each run.
pending_probe() {
  local phase=$1 waited=$2 listing name id state reason
  listing=$(c_squeue -h -t PD -o '%j %i %T %R' | awk '$1 == "probe"')
  [[ -n $listing && $listing != *$'\n'* ]] || { echo "ambiguous probe at deadline" >&2; exit 1; }
  read -r name id state reason <<<"$listing"
  [[ $name == probe && $id =~ ^[1-9][0-9]*$ && $state == PENDING && -n $reason ]]
  {
    hostname
    printf '%s\n' "$listing"
    c_sdiag
  } >"$RESULTS_DIR/$RUN_TAG.blocked_$phase.sdiag.txt"
  kill -0 "$probe"
  c_scancel "$id"
  if wait "$probe"; then
    echo "probe completed during cancellation" >&2
    exit 1
  fi
  probe=
  wait_state "$id" CANCELLED 15
  outcome=$(jq -nc --argjson waited "$waited" --argjson id "$id" --arg reason "$reason" \
    '{outcome:"pending", waited_us:$waited, job_id:$id, reason:$reason}')
}

blocked() {
  local phase=$1 start elapsed finished rc=0 outcome counts='[]' after result
  cohort >/dev/null
  if [[ $phase == storm ]]; then start_workers; fi
  # Race only the foreground client and the timer. Waiting on an arbitrary
  # child would let a failed reader look like a completed launch.
  _safe
  start=${EPOCHREALTIME/./}
  "$BIN/srun" -p "$PART" -J probe -c1 --mem=64M -t1 true &
  probe=$!
  sleep "$deadline_s" &
  timer=$!
  wait -n -p finished "$probe" "$timer" || rc=$?
  elapsed=$((${EPOCHREALTIME/./} - start))
  ((rc == 0 && elapsed > 0)) || { echo "failed progress probe or timer ($rc)" >&2; exit 1; }
  if [[ $finished == "$probe" ]]; then
    probe=
    ((elapsed <= deadline_s * 1000000)) || { echo "late probe without pending evidence" >&2; exit 1; }
    kill "$timer" 2>/dev/null || true
    wait "$timer" 2>/dev/null || true
    timer=
    outcome=$(jq -nc --argjson us "$elapsed" '{outcome:"completed", elapsed_us:$us}')
  else
    [[ $finished == "$timer" ]] && ((elapsed >= deadline_s * 1000000)) || exit 1
    timer=
    pending_probe "$phase" "$elapsed"
  fi
  if [[ $phase == storm ]]; then
    stop_workers
    counts=$(jq -c '.worker_queries' <<<"$queries")
  fi
  after=$(cohort)
  result=$(jq -nc --argjson outcome "$outcome" --argjson counts "$counts" --argjson after "$after" \
    '$outcome + {pending_after:$after, askers:($counts | length), worker_queries:$counts}')
  emit "blocked_$phase" "$result"
}

populate -H
measure calm
report calm
cohort >/dev/null
start_workers
measure storm
stop_workers
pending_after=$(cohort)
report storm
summary=$(jq -c --argjson p "$PENDING" --argjson after "$pending_after" \
  '. + {jobs_listed:$p, pending_after:$after}' <<<"$queries")
emit storm_queries "$summary"

fresh
populate
blocked calm
blocked storm
