#!/usr/bin/env bash
# collect.sh DIRECTORY [RESULTS]: turns what compare.sh has left in DIRECTORY into tables, from which
# bench/plots draws the figures of the documentation. They go to results/ unless RESULTS is given.
# What was measured on other file systems is taken from DIRECTORY/disk-NAME.
set -euo pipefail
from=$(realpath "${1:?directory with the results of compare.sh}")
to=${2:-$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)/results}
mkdir -p "$to"

# table FILE SCENARIOS COLUMNS: one line for each metric that has the first of these columns.
table() {
  local file=$to/$1 scenario system round path
  tr ' ' '\t' <<<"scenario metric system round $3" >"$file"
  for scenario in $2; do
    for system in purr tuned slurm purr-crash purr-fast reference; do
      for path in "$from/$scenario-$system"-[0-9]*.jsonl; do
        [[ -s $path ]] || continue
        round=${path##*-}
        [[ ${round%.jsonl} =~ ^[1-9][0-9]*$ ]] || { echo "Invalid round: $path" >&2; exit 1; }
        jq -r --arg system "$system" --arg round "${round%.jsonl}" --arg columns "$3" '
          ($columns | split(" ")) as $names |
          if (.failures // 0) != 0 or (has("completed") and .completed != .jobs)
            or (has("pending_after") and .pending_after != .jobs)
          then error("failed or incomplete workload in \(input_filename)") else . end |
          select(has($names[0])) |
          [.scenario, .metric, $system, $round] + [.[$names[]] | tostring] | @tsv' "$path" >>"$file"
      done
    done
  done
}

table commands.tsv "srun_true sbatch_submit deep_queue backfill_latency storm" "p50 p90 max n"
table burst.tsv burst "makespan_s jobs jobs_per_s submit_s completed"
rates="jobs_per_s total_s jobs submitters failures"
table submissions.tsv sbatch_submit "$rates"
table queries.tsv storm "queries_per_s askers jobs_listed"
table footprint.tsv footprint "memory_mb jobs processes wakeups_per_s cpu_percent"
table crash.tsv crash_durability "acknowledged missing variant oldest_lost_age_s job_id_reused"
# Preserve latency and parallel rates separately for each storage configuration.
storage() (
  local dest=$to/$1
  to=$(mktemp -d)
  trap 'rm -r "$to"' EXIT
  for disk in "$from"/disk-*; do
    [[ -d $disk ]] || continue
    from=$disk table "$@"
    awk -v OFS='\t' -v disk="${disk##*/disk-}" 'NR == 1 { print $0, "disk"; next } { print $0, disk }' \
      "$to/$1" >"$to/${disk##*/}"
  done
  awk 'FNR > 1 || NR == 1' "$to"/disk-* >"$dest"
)
if compgen -G "$from/disk-*" >/dev/null; then
  storage storage.tsv "srun_true sbatch_submit" "p50 p90 max n"
  storage storage-submissions.tsv sbatch_submit "$rates"
fi
# The table that `purr-sim bench` prints.
if [[ -s $from/scheduler.txt ]]; then
  awk 'BEGIN { OFS = "\t"; print "nodes", "queued", "shapes", "width", "setup_s", "submit_us", "continued_us", "full_ms", "first_ms", "memory_mb" }
    $1 ~ /^[0-9]+$/ { $1 = $1; print }' "$from/scheduler.txt" >"$to/scheduler.tsv"
fi
wc -l "$to"/*.tsv
