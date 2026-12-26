#!/usr/bin/env bash
# compare.sh [-r ROUNDS] SCENARIO...: runs each scenario with Slurm as it comes, with Slurm tuned
# for quick starts and with purr, by turns, and puts the results side by side. See README.md.
set -uo pipefail
here=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
rounds=2
if [[ ${1:-} == -r ]]; then
  rounds=$2
  shift 2
fi
binary=$(realpath "${PURR:-$here/../target/release/purr}")
[[ -x $binary ]] || {
  echo "there is no $binary: build it, or set PURR" >&2
  exit 1
}
# Half of the memory in MB that is there, or that the job allows this runs in.
memory() {
  local group=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup | tail -n 1) most limit
  most=$(awk '/^MemAvailable/ {print $2 * 1024}' /proc/meminfo)
  while [[ $group == /sys/fs/cgroup/* ]]; do
    limit=$(cat "$group/memory.max" 2>/dev/null)
    [[ $limit =~ ^[0-9]+$ ]] && ((limit < most)) && most=$limit
    group=${group%/*}
  done
  echo $((most / 2 / 1024 / 1024))
}
export BENCH_NODE_CPUS=${BENCH_NODE_CPUS:-$(nproc)}
export BENCH_NODE_MEM=${BENCH_NODE_MEM:-$(memory)}
export RESULTS_DIR=${RESULTS_DIR:-$here/out}
# The state of both systems, since how long a sync takes depends on the file system.
base=$(mktemp -d "${BENCH_BASE:-/var/tmp}/purr-bench.XXXXXX")
trap 'rm -rf "$base"' EXIT
mkdir -p "$RESULTS_DIR" "$base"/{slurm,purr}-private
export BENCH_LINKS=$base/bin
"$binary" links "$BENCH_LINKS" || exit 1

one() { # one SCENARIO SYSTEM ROUND
  local tag=$1-$2-$3
  if [[ $2 == purr ]]; then
    set -- "$1" purr default "$BENCH_LINKS"
  else
    set -- "$1" slurm "${2/slurm/default}" /usr/bin
  fi
  export BENCH_ROOT=$base/$2-private
  env ADAPTER="$here/adapter-$2.sh" SYSTEM="$2" BENCH_PROFILE="$3" BIN="$4" RUN_TAG="$tag" \
    timeout "${SCENARIO_TIMEOUT:-240}" bash "$here/$1.sh" >"$RESULTS_DIR/$tag.out" 2>&1 ||
    echo "$tag failed: $(tail -2 "$RESULTS_DIR/$tag.out" | tr '\n' ' ')"
  BENCH_PROFILE=$3 "$here/adapter-$2.sh" down
}

for scenario in "$@"; do
  for ((round = 1; round <= rounds; round++)); do
    for system in ${SYSTEMS:-slurm tuned purr}; do one "$scenario" "$system" "$round"; done
  done
  echo "== $scenario on $BENCH_NODE_CPUS CPUs, load $(cut -d' ' -f1-3 /proc/loadavg)"
  for system in ${SYSTEMS:-slurm tuned purr}; do
    for ((round = 1; round <= rounds; round++)); do
      f=$RESULTS_DIR/$scenario-$system-$round.jsonl
      [[ -s $f ]] || continue
      jq -r --arg s "$system" 'select(.metric != "conditions" and .metric != "sched_stats") |
        [$s, .metric, (if .p50 then "p50 \(.p50)", "p90 \(.p90)", "max \(.max) ms"
          elif .makespan_s then "\(.makespan_s) s", "\(.jobs_per_s) jobs/s", "\(.completed) done"
          elif .jobs_per_s then "\(.total_s) s", "\(.jobs_per_s) jobs/s" else (tojson | .[0:160]) end),
         (if (.failures // 0) > 0 then "FAILURES \(.failures)" else empty end)] | @tsv' "$f"
    done
  done | sort -t$'\t' -k2,2 -s | column -t -s$'\t'
done
