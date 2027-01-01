#!/usr/bin/env bash
# What the daemons cost when nobody asks: memory, CPU time and voluntary context switches,
# with an empty queue and with PENDING jobs in it.
SCENARIO=footprint
source "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/lib.sh"
PENDING=${PENDING:-10000}
WATCH=${WATCH:-30}

up
emit_conditions pending="$PENDING" watch="$WATCH"

# Require a complete inventory before reading any totals. The Purr adapter
# runs a combined daemon. Slurm lists its controller, helpers and node daemons.
daemon_pids() {
  "$ADAPTER" daemon-pids | awk -v nodes="$NODES" '
    NF != 2 || $2 !~ /^[1-9][0-9]*$/ || seen[$2]++ {exit 1}
    {n[$1]++; print $2}
    END {
      combined = (NR == 1 && n["purr"] == 1)
      separate = (n["slurmctld"] == 1 && n["slurmd"] == nodes &&
                  NR == 1 + nodes + n["slurmscriptd"])
      if (!combined && !separate) exit 1
    }' | sort -n
}

# In /proc/PID/stat, strip the PID and parenthesized command before indexing
# user ticks, kernel ticks and process start time. A recycled PID invalidates
# the interval. Each thread status must contribute its own switch counter.
counters() {
  local pid
  local -a files=()
  for pid in "$@"; do files+=("/proc/$pid/stat" "/proc/$pid"/task/*/status); done
  awk -v expected="$#" '
    FILENAME ~ /\/stat$/ {
      sub(/^.*\) /, "")
      if ($12 !~ /^[0-9]+$/ || $13 !~ /^[0-9]+$/ || $20 !~ /^[0-9]+$/) exit 1
      ticks += $12 + $13
      starts = starts "/" $20
      processes++
      next
    }
    FNR == 1 {threads++}
    $1 == "voluntary_ctxt_switches:" {
      if ($2 !~ /^[0-9]+$/) exit 1
      switches += $2
      statuses++
    }
    END {
      if (processes != expected || threads < expected || statuses != threads) exit 1
      printf "%.0f %.0f %s\n", ticks, switches, starts
    }' "${files[@]}"
}

pss_kib() {
  local pid
  local -a files=()
  for pid in "$@"; do files+=("/proc/$pid/smaps_rollup"); done
  awk -v expected="$#" '
    $1 == "Pss:" {
      if ($2 !~ /^[0-9]+$/ || $3 != "kB") exit 1
      sum += $2
      samples++
    }
    END {if (samples != expected || sum <= 0) exit 1; print sum}' "${files[@]}"
}

watch() { # watch METRIC JOBS
  local before after t0 t1 c0 c1 w0 w1 starts0 starts1 initial final kb hz summary
  local -a pids
  sleep 5
  initial=$(daemon_pids)
  mapfile -t pids <<<"$initial"
  hz=$(getconf CLK_TCK)
  t0=${EPOCHREALTIME/./}
  before=$(counters "${pids[@]}")
  sleep "$WATCH"
  t1=${EPOCHREALTIME/./}
  after=$(counters "${pids[@]}")
  kb=$(pss_kib "${pids[@]}")
  final=$(daemon_pids)
  read -r c0 w0 starts0 <<<"$before"
  read -r c1 w1 starts1 <<<"$after"
  [[ $initial == "$final" && $starts0 == "$starts1" ]] || { echo "daemon identity changed" >&2; exit 1; }
  ((t1 > t0 && hz > 0 && c1 >= c0 && w1 >= w0)) || { echo "invalid resource interval" >&2; exit 1; }
  summary=$(jq -nc --argjson w "$((w1 - w0))" --argjson c "$((c1 - c0))" \
    --argjson us "$((t1 - t0))" --argjson kb "$kb" --argjson n "${#pids[@]}" --argjson jobs "$2" --argjson hz "$hz" \
    '{jobs: $jobs, processes: $n, pss_kib: $kb, elapsed_us: $us,
      cpu_ticks: $c, clock_ticks_per_s: $hz, voluntary_switches: $w,
      memory_mb: (($kb / 1024 * 10 | round) / 10), wakeups_per_s: (($w / $us * 1e7 | round) / 10),
      cpu_percent: (($c / $hz / $us * 1e10 | round) / 100)}')
  emit "$1" "$summary"
}

watch footprint_empty 0
# Occupy all CPUs and verify that the original workload stayed pending during the sample.
blocker >/dev/null
fill_queue "$PENDING" 8 -c1 -t1
pending_count "$PENDING" >/dev/null
watch footprint_queue "$PENDING"
pending_count "$PENDING" >/dev/null
