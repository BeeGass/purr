#!/usr/bin/env bash
# An independent experiment. No daemon sockets or installed cluster are used.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd -P)
if [[ $(hostname -s) == [Mm]anifold && -z ${PURR_JOB_ID:-} && -z ${SLURM_JOB_ID:-} ]]; then
  exec "$root/scripts/verify_fast.sh" -- bash "$root/bench/controllers/run.sh" "$@"
fi
cd "$root/bench/controllers"
umask 077
if (($# > 1)); then echo "usage: bash bench/controllers/run.sh [candidate|quick|full]" >&2; exit 2; fi
case ${1:-candidate} in
  candidate) seeds=50 ;;
  full) seeds=19; jobs=256; calibrations=8; samples=192 ;;
  quick) seeds=1; jobs=48; calibrations=1; samples=12 ;;
  *) exit 2 ;;
esac
mkdir -p ../out
out=$(mktemp -d "$root/bench/out/controllers.XXXXXXXX")
echo "Results under $out"
cargo build --release --locked
exe="${CARGO_TARGET_DIR:-target}/release/purr-controllers"
rustc -Vv >"$out/compiler.txt"
sha256sum <"$exe" >"$out/binary.sha256"
if ((seeds == 50)); then
  "$exe" followup >"$out/followup.csv"
  "$exe" followcal "$out/diagnostics.csv" >"$out/followcal.csv"
  "$exe" actor >"$out/actor.csv"
  if [[ -n ${FRONTIER_WARM:-} ]]; then
    python3 -IB warm_replay.py "$exe" "$FRONTIER_WARM" --parallel "${TRACE_WORKERS:-1}" > "$out/warm.csv"
    exec python3 -IB promotion.py "$out"
  fi
  echo "Synthetic study only. Set FRONTIER_WARM for the paired history and promotion checks."
  exit 0
fi
"$exe" suite "$seeds" "$jobs" 32 101 >"$out/queue.csv"
"$exe" reference "$seeds" "$jobs" 32 101 >"$out/reference.csv"
"$exe" calibrate "$calibrations" "$samples" >"$out/calibration.csv"
"$exe" reference-actor >"$out/actor.csv"
python3 -IB report.py --first-seed 101 --seeds "$seeds" "$out"
if ((seeds == 19)); then
  "$exe" micro >"$out/cost.csv"
  python3 -IB figure.py "$out/paired.csv" "$out/figures"
else
  "$exe" micro --quick >"$out/cost.csv"
fi
python3 -B check.py "$out" --seeds "$seeds"
