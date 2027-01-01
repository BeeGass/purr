#!/usr/bin/env bash
# compare.sh [-r ROUNDS] SCENARIO...: runs each scenario with Slurm as it comes, with Slurm tuned
# for quick starts and with purr, by turns, and puts the results side by side. SYSTEMS may also
# name purr-crash and purr-fast, which are purr with that CommitMode. See README.md.
set -euo pipefail
here=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
rounds=3
if [[ ${1:-} == -r ]]; then
  rounds=${2:-}
  shift 2
fi
die() { echo "compare: $*" >&2; exit 2; }
[[ $# -gt 0 && $rounds =~ ^[1-9][0-9]*$ ]] || die "usage: compare.sh [-r ROUNDS] SCENARIO..."
export BENCH_SEED=${BENCH_SEED:-1}
[[ $BENCH_SEED =~ ^(0|[1-9][0-9]{0,8})$ ]] || die "BENCH_SEED must be 0..999999999"
read -r -a systems <<<"${SYSTEMS:-slurm tuned purr}"
((${#systems[@]})) || die "no systems"
for system in "${systems[@]}"; do
  case $system in
  slurm | tuned | contain | purr | purr-crash | purr-fast | reference) ;;
  *) die "unknown system $system" ;;
  esac
done
export BENCH_SYSTEMS="${systems[*]}" BENCH_ROUNDS="$rounds"
BENCH_RUN=$(cat /proc/sys/kernel/random/uuid)
BENCH_REVISION=${BENCH_REVISION:-$(git -C "$here" rev-parse HEAD 2>/dev/null || echo unknown)}
export BENCH_RUN BENCH_REVISION
# Half of the memory in MB that is there, or that the job allows this runs in.
memory() {
  local group most limit
  group=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup | tail -n 1)
  most=$(awk '/^MemAvailable/ {printf "%.0f", $2 * 1024}' /proc/meminfo)
  while [[ $group == /sys/fs/cgroup/* ]]; do
    limit=$(cat "$group/memory.max" 2>/dev/null || true)
    [[ $limit =~ ^[0-9]+$ ]] && ((limit < most)) && most=$limit
    group=${group%/*}
  done
  echo $((most / 2 / 1024 / 1024))
}
export BENCH_NODE_CPUS=${BENCH_NODE_CPUS:-$(nproc)}
export BENCH_NODE_MEM=${BENCH_NODE_MEM:-$(memory)}
mkdir -p "${RESULTS_DIR:-$here/out}"
RESULTS_DIR=$(realpath "${RESULTS_DIR:-$here/out}")
export RESULTS_DIR
for scenario in "$@"; do
  case $scenario in
  srun_true | sbatch_submit | burst | array_boundary | storm | footprint | deep_queue | crash_durability | backfill_latency) ;;
  *) die "unknown scenario $scenario" ;;
  esac
  for system in "${systems[@]}"; do
    if compgen -G "$RESULTS_DIR/$scenario-$system-[0-9]*.jsonl" >/dev/null; then
      die "$scenario-$system already measured here. Choose a fresh RESULTS_DIR"
    fi
  done
done
# The state of both systems, since how long a sync takes depends on the file system.
base=$(mktemp -d "${BENCH_BASE:-/var/tmp}/purr-bench.XXXXXX")
trap 'rm -rf "$base"' EXIT
mkdir -p "$base"/{slurm,purr}-private
if [[ " $BENCH_SYSTEMS " == *" purr"* ]]; then
  binary=$(realpath "${PURR:-$here/../target/release/purr}")
  "$binary" links "$base/bin"
fi
if [[ " $BENCH_SYSTEMS " == *" reference "* ]]; then
  reference=$(realpath "${PURR_REFERENCE:?set PURR_REFERENCE to the released binary}")
  "$reference" links "$base/reference"
fi

one() ( # one SCENARIO SYSTEM ROUND SLOT
  local tag=$1-$2-$3
  local system=$2
  export BENCH_ROUND=$3 BENCH_SLOT=$4
  if [[ $system == purr* || $system == reference ]]; then
    export BENCH_LINKS=$base/bin
    export BENCH_COMMIT_MODE=disk
    [[ $2 == purr-* ]] && BENCH_COMMIT_MODE=${2#purr-}
    if [[ $system == reference ]]; then
      export BENCH_LINKS=$base/reference
      unset PURR_DAEMON_BIN
    fi
    set -- "$1" purr default "$BENCH_LINKS"
  else
    set -- "$1" slurm "${2/slurm/default}" "${BENCH_SLURM_BIN:-/usr/bin}"
  fi
  export BENCH_ROOT=$base/$2-private
  local rc=0
  env ADAPTER="$here/adapter-$2.sh" SYSTEM="$system" BENCH_PROFILE="$3" BIN="$4" RUN_TAG="$tag" \
    timeout "${SCENARIO_TIMEOUT:-240}" bash "$here/$1.sh" >"$RESULTS_DIR/$tag.out" 2>&1 || rc=$?
  BENCH_PROFILE=$3 "$here/adapter-$2.sh" down || rc=$?
  if ((rc)); then
    echo "$tag failed ($rc), see $RESULTS_DIR/$tag.out" >&2
    tail -5 "$RESULTS_DIR/$tag.out" >&2
    exit "$rc"
  fi
  # A partial run, including a teardown failure, must not qualify.
  printf '%s\n' "$BENCH_RUN" >"$RESULTS_DIR/$tag.ok"
)

for scenario in "$@"; do
  for ((round = 1; round <= rounds; round++)); do
    for ((slot = 0; slot < ${#systems[@]}; slot++)); do
      system=${systems[(BENCH_SEED + round - 1 + slot) % ${#systems[@]}]}
      one "$scenario" "$system" "$round" "$slot"
    done
  done
  echo "== $scenario on $BENCH_NODE_CPUS CPUs, load $(cut -d' ' -f1-3 /proc/loadavg)"
  for system in "${systems[@]}"; do
    for ((round = 1; round <= rounds; round++)); do
      f=$RESULTS_DIR/$scenario-$system-$round.jsonl
      [[ -s $f ]] || continue
      jq -r --arg s "$system" 'select(.metric != "conditions" and .metric != "sched_stats") |
        [$s, .metric, (if .p50 then "p50 \(.p50)", "p90 \(.p90)", "max \(.max) ms"
          elif .makespan_s then "\(.makespan_s) s", "\(.jobs_per_s) jobs/s", "\(.completed) done"
          elif .jobs_per_s then "\(.total_s) s", "\(.jobs_per_s) jobs/s" else (tojson | .[0:160]) end),
         (if (.failures // 0) > 0 then "FAILURES \(.failures)" else empty end)] | @tsv' "$f"
    done
  done | sort -t$'\t' -k2,2 -s | {
    if command -v column >/dev/null; then column -t -s$'\t'; else cat; fi
  }
done
