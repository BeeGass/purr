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
  PURR_BENCH_RUN_DIR | PURR_DAEMON_BIN) ;;
  PURR_* | SLURM* | SBATCH_* | SRUN_* | SALLOC_* | SQUEUE_* | SCANCEL_* | SINFO_* | SCONTROL_* | SACCT_* | SDIAG_*)
    unset "$_v"
    ;;
  esac
done
client_env=$("$ADAPTER" client-env)
eval "$client_env"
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
c_sdiag() { _safe; "$BIN/sdiag" "$@"; }

# Microsecond wall clock without forking: t=${EPOCHREALTIME/./}

# emit METRIC JSON_OBJECT: one JSON line per metric.
emit() {
  jq -nc --arg scenario "$SCENARIO" --arg system "$SYSTEM" --argjson round "${BENCH_ROUND:-1}" \
    --arg profile "${BENCH_PROFILE:-default}" --arg metric "$1" --argjson data "$2" \
    '{scenario: $scenario, system: $system, profile: $profile, round: $round, metric: $metric} + $data' |
    tee -a "$RESULTS_FILE"
}

# stats_ms FILE: summary of a file with one duration in microseconds per line.
stats_ms() {
  sort -n "$1" | awk '
    { v[NR] = $1 / 1000; s += $1 / 1000; raw[NR] = $1 }
    function pct(q,   i) { i = int(NR * q + 0.999999); if (i < 1) i = 1; return v[i] }
    END {
      if (NR == 0 || v[1] <= 0) exit 1
      printf "{\"n\":%d,\"unit\":\"ms\",\"min\":%.3f,\"p50\":%.3f,\"p90\":%.3f,\"p99\":%.3f,\"max\":%.3f,\"mean\":%.3f,\"failures\":0,\"samples_us\":[",
        NR, v[1], pct(0.50), pct(0.90), pct(0.99), v[NR], s / NR
      for (i=1; i<=NR; i++) printf "%s%d", (i>1 ? "," : ""), raw[i]
      print "]}"
    }'
}

# Record hashes of the binaries actually exercised. A version string is insufficient
# for comparing two builds of the same release.
emit_conditions() { # key=value ... for all workload dimensions
  local cpus load avail swap ctl node mode adapter client_sha controller_sha node_sha
  adapter=$("$ADAPTER" describe)
  if [[ $SYSTEM == purr* || $SYSTEM == reference ]]; then
    ctl=${PURR_DAEMON_BIN:-$BENCH_LINKS/purr}
    node=$ctl
    mode=${BENCH_COMMIT_MODE:-disk}
  else
    ctl=${BENCH_SLURMCTLD:-/usr/sbin/slurmctld}
    node=${BENCH_SLURMD:-/usr/sbin/slurmd}
    mode=slurm
  fi
  client_sha=$(sha256sum "$BIN/sbatch")
  controller_sha=$(sha256sum "$ctl")
  node_sha=$(sha256sum "$node")
  cpus=$(awk '/^Cpus_allowed_list/ {print $2}' /proc/self/status)
  load=$(cut -d' ' -f1-3 /proc/loadavg)
  avail=$(awk '/^MemAvailable/ {print int($2 / 1024)}' /proc/meminfo)
  swap=$(awk '/^SwapTotal/ {t = $2} /^SwapFree/ {f = $2} END {print int((t - f) / 1024)}' /proc/meminfo)
  emit conditions "$(jq -nc --arg cpus "$cpus" --argjson ncpu "$(nproc)" --arg load "$load" \
    --argjson avail "$avail" --argjson swap "$swap" --arg time "$(date -Is)" \
    --argjson adapter "$adapter" --arg mode "$mode" \
    --arg client "${client_sha%% *}" --arg controller "${controller_sha%% *}" --arg node "${node_sha%% *}" \
    --arg kernel "$(uname -r)" --arg filesystem "$(stat -f -c '%T:%i' "$BENCH_ROOT")" \
    --arg run "${BENCH_RUN:-standalone}" --arg revision "${BENCH_REVISION:-unknown}" \
    --arg systems "${BENCH_SYSTEMS:-$SYSTEM}" --argjson rounds "${BENCH_ROUNDS:-1}" \
    --argjson slot "${BENCH_SLOT:-0}" --argjson seed "${BENCH_SEED:-1}" --args \
    '{time: $time, cpus_allowed: $cpus, cpu_count: $ncpu, host_loadavg: $load,
      host_mem_available_mb: $avail, host_swap_used_mb: $swap, mode: $mode,
      client_sha256:$client, controller_sha256:$controller, node_sha256:$node,
      kernel:$kernel, filesystem:$filesystem, run_id:$run, revision:$revision,
      systems:($systems | split(" ")), rounds:$rounds, slot:$slot, seed:$seed,
      workload:($ARGS.positional | map(split("=") | {key:.[0], value:.[1]}) | from_entries)} + $adapter' "$@")"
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

reset_scheduler_stats() { c_sdiag --reset >/dev/null; }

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
  id=$(c_sbatch --parsable -N "$NODES" --exclusive --mem=1G -t 30 -J blocker -o /dev/null --wrap 'sleep 900') || return 1
  wait_state "$id" RUNNING || return 1
  echo "$id"
}

# A bare "wait" masks a failed worker. Reap every worker before reporting failure.
wait_workers() {
  local pid failed=0
  for pid in "$@"; do wait "$pid" || failed=1; done
  return "$failed"
}

pending_count() {
  local actual
  actual=$(c_squeue -h -t PD -o %i | wc -l) || return 1
  [[ $actual == "$1" ]] || { echo "expected $1 pending jobs, observed $actual" >&2; return 1; }
  echo "$actual"
}

# fill_queue COUNT SUBMITTERS [sbatch arguments...]
fill_queue() {
  local count=$1 par=$2 w i n per
  local workers=()
  shift 2
  per=$((count / par))
  for ((w = 0; w < par; w++)); do
    n=$per
    ((w < count % par)) && n=$((per + 1))
    (
      for ((i = 0; i < n; i++)); do
        c_sbatch "$@" --mem=64M -o /dev/null --wrap true >/dev/null || exit 1
      done
    ) &
    workers+=($!)
  done
  wait_workers "${workers[@]}"
}
