# shellcheck shell=bash
# Helpers shared by the scenario scripts. Nothing here knows how the system
# under test works: client commands come from $BIN, start/stop and process
# lists from $ADAPTER. Set SCENARIO before sourcing.
set -euo pipefail
export LC_ALL=C

BENCH_DIR=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
BIN=${BIN:-/usr/bin}
ADAPTER=${ADAPTER:-$BENCH_DIR/adapter-slurm.sh}
SYSTEM=${SYSTEM:-slurm}
export BIN

# The scripts may run inside a job of the machine's own scheduler. Forget
# every variable that would point a client at it.
for _v in $(compgen -e); do
  case $_v in
  SLURM* | SBATCH_* | SRUN_* | SALLOC_* | SQUEUE_* | SCANCEL_* | SINFO_* | SCONTROL_* | SACCT_* | SDIAG_*)
    unset "$_v"
    ;;
  esac
done
eval "$("$ADAPTER" client-env)"
export SLURM_CONF BENCH_PARTITION BENCH_ROOT
PART=$BENCH_PARTITION
NODES=${BENCH_NODES:-1}
NODE_CPUS=${BENCH_NODE_CPUS:-32}
WORK=$BENCH_ROOT/work/$SCENARIO
mkdir -p "$WORK"
cd "$WORK"
RESULTS_DIR=${RESULTS_DIR:-$BENCH_DIR/results}
RUN_TAG=${RUN_TAG:-$SCENARIO-${BENCH_PROFILE:-default}}
mkdir -p "$RESULTS_DIR"
RESULTS_FILE=$RESULTS_DIR/$RUN_TAG.jsonl
: >"$RESULTS_FILE"

# Every client call goes through these wrappers. Submissions are pinned to the
# private partition, which no other cluster has.
_safe() {
  [[ ${SLURM_CONF:-} == "$BENCH_ROOT"/* ]] || {
    echo "refusing to run a client: SLURM_CONF=${SLURM_CONF:-unset}" >&2
    exit 99
  }
}
c_sbatch() { _safe; "$BIN/sbatch" -p "$PART" "$@"; }
c_srun() { _safe; "$BIN/srun" -p "$PART" "$@"; }
c_squeue() { _safe; "$BIN/squeue" "$@"; }
c_scancel() { _safe; "$BIN/scancel" "$@"; }
c_scontrol() { _safe; "$BIN/scontrol" "$@"; }
c_sinfo() { _safe; "$BIN/sinfo" "$@"; }
c_sdiag() { _safe; "$BIN/sdiag"; }

# Microsecond wall clock without forking: t=${EPOCHREALTIME/./}

# emit METRIC JSON_OBJECT: one JSON line per metric.
emit() {
  jq -nc --arg scenario "$SCENARIO" --arg system "$SYSTEM" \
    --arg profile "${BENCH_PROFILE:-default}" --arg metric "$1" --argjson data "$2" \
    '{scenario: $scenario, system: $system, profile: $profile, metric: $metric} + $data' |
    tee -a "$RESULTS_FILE"
}

# stats_ms FILE: summary of a file with one duration in microseconds per line.
stats_ms() {
  sort -n "$1" | awk '
    { v[NR] = $1 / 1000; s += $1 / 1000 }
    function pct(q,   i) { i = int(NR * q + 0.999999); if (i < 1) i = 1; return v[i] }
    END {
      if (NR == 0) { print "{\"n\":0}"; exit }
      printf "{\"n\":%d,\"unit\":\"ms\",\"min\":%.2f,\"p50\":%.2f,\"p90\":%.2f,\"p99\":%.2f,\"max\":%.2f,\"mean\":%.2f}\n",
        NR, v[1], pct(0.50), pct(0.90), pct(0.99), v[NR], s / NR
    }'
}

emit_conditions() {
  local cpus load avail swap
  cpus=$(awk '/^Cpus_allowed_list/ {print $2}' /proc/self/status)
  load=$(cut -d' ' -f1-3 /proc/loadavg)
  avail=$(awk '/^MemAvailable/ {print int($2 / 1024)}' /proc/meminfo)
  swap=$(awk '/^SwapTotal/ {t = $2} /^SwapFree/ {f = $2} END {print int((t - f) / 1024)}' /proc/meminfo)
  emit conditions "$(jq -nc --arg cpus "$cpus" --argjson ncpu "$(nproc)" --arg load "$load" \
    --argjson avail "$avail" --argjson swap "$swap" --arg time "$(date -Is)" \
    --argjson adapter "$("$ADAPTER" describe)" \
    '{time: $time, cpus_allowed: $cpus, cpu_count: $ncpu, host_loadavg: $load,
      host_mem_available_mb: $avail, host_swap_used_mb: $swap} + $adapter')"
}

down() { "$ADAPTER" down; }

# Start a fresh instance and tear it down when the script exits.
up() {
  trap down EXIT
  "$ADAPTER" up
  "$ADAPTER" guard
}

fresh() {
  down
  "$ADAPTER" up
  "$ADAPTER" guard
}

# Wait until nothing is pending, running or completing.
wait_empty() {
  local deadline=$((SECONDS + ${1:-120})) out
  while :; do
    out=$(c_squeue -h -o %i)
    [[ -z $out ]] && return 0
    ((SECONDS < deadline)) || return 1
    sleep "${2:-0.05}"
  done
}

# sdiag_json: scheduler statistics from `sdiag` (times in microseconds).
sdiag_json() {
  c_sdiag | awk '
    /^Main schedule statistics/ { sec = "main"; next }
    /^Main scheduler exit/ { sec = ""; next }
    /^Backfilling stats/ { sec = "bf"; next }
    /^Backfill exit/ { sec = ""; next }
    sec != "" && /:/ {
      key = $0; val = $0
      sub(/:[^:]*$/, "", key); sub(/^.*:[ \t]*/, "", val)
      gsub(/^[ \t]+/, "", key); gsub(/\([^)]*\)/, "", key); gsub(/[ \t]+$/, "", key)
      gsub(/[^A-Za-z0-9]+/, "_", key); sub(/_$/, "", key)
      if (val ~ /^[0-9]+$/) { n++; out[n] = "\"" sec "_" tolower(key) "\":" val }
    }
    END {
      printf "{"
      for (i = 1; i <= n; i++) printf "%s%s", (i > 1 ? "," : ""), out[i]
      print "}"
    }'
}

job_state() { c_squeue -h -t all -j "$1" -o %T 2>/dev/null || true; }

# wait_state JOBID STATE [TIMEOUT_S]
wait_state() {
  local deadline=$((SECONDS + ${3:-60}))
  while [[ $(job_state "$1") != "$2" ]]; do
    ((SECONDS < deadline)) || return 1
    sleep 0.05
  done
}

# Occupy every CPU of every node until cancelled. Prints the job id.
blocker() {
  local id
  id=$(c_sbatch --parsable -N "$NODES" --exclusive --mem=1G -t 30 -J blocker -o /dev/null --wrap 'sleep 900')
  wait_state "$id" RUNNING
  echo "$id"
}

# fill_queue COUNT SUBMITTERS: COUNT one-CPU jobs running `true`.
fill_queue() {
  local count=$1 par=$2 w i n per
  per=$((count / par))
  for ((w = 0; w < par; w++)); do
    n=$per
    ((w < count % par)) && n=$((per + 1))
    (
      fails=0
      for ((i = 0; i < n; i++)); do
        c_sbatch -c1 --mem=64M -t1 -o /dev/null --wrap true >/dev/null 2>>"$WORK/fill.err" || fails=$((fails + 1))
      done
      echo "$fails" >"$WORK/fill.fail.$w"
    ) &
  done
  wait
  cat "$WORK"/fill.fail.* | awk '{s += $1} END {print s + 0}'
  rm -f "$WORK"/fill.fail.*
}
