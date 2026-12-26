#!/usr/bin/env bash
# What the daemons cost when nobody asks for anything: memory, CPU time and how often they wake up,
# with an empty queue and with PENDING jobs in it.
SCENARIO=footprint
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
PENDING=${PENDING:-10000}
WATCH=${WATCH:-30}

up
emit_conditions

pids() { "$ADAPTER" daemon-pids | awk '{print $2}'; }
# Memory that is theirs alone, and their part of what they share, in kB.
memory() { for p in $(pids); do cat "/proc/$p/smaps_rollup"; done | awk '/^Pss:/ {s += $2} END {print s}'; }
wakeups() {
  for p in $(pids); do cat "/proc/$p"/task/*/status 2>/dev/null; done |
    awk '/^voluntary_ctxt_switches/ {s += $2} END {print s + 0}'
}
# In clock ticks, of which there are 100 a second.
cpu_time() {
  for p in $(pids); do sed 's/^.*) //' "/proc/$p/stat"; done | awk '{s += $12 + $13} END {print s}'
}

watch() { # watch METRIC JOBS
  local w c t0 t1
  sleep 5
  w=$(wakeups) c=$(cpu_time) t0=${EPOCHREALTIME/./}
  sleep "$WATCH"
  t1=${EPOCHREALTIME/./}
  emit "$1" "$(jq -nc --argjson w $(($(wakeups) - w)) --argjson c $(($(cpu_time) - c)) \
    --argjson us $((t1 - t0)) --argjson kb "$(memory)" --argjson n "$(pids | wc -l)" --argjson jobs "$2" \
    '{jobs: $jobs, processes: $n, memory_mb: (($kb / 1024 * 10 | round) / 10),
      wakeups_per_s: (($w / $us * 1e7 | round) / 10), cpu_percent: (($c / $us * 1e8 | round) / 100)}')"
}

watch footprint_empty 0
# They ask for more than one node has at a time, so they all wait behind the first.
blocker >/dev/null
fill_queue "$PENDING" 8 >/dev/null
watch footprint_queue "$PENDING"
