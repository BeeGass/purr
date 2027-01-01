#!/usr/bin/env bash
# Replay the published arithmetic without downloading datasets or running a live service.
set -euo pipefail
cd "$(dirname "$0")/../.."
study=bench/results/controller-study
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
python3 -IB bench/controllers/report.py --self-test
test -s "$study/frontier.csv"
python3 -B bench/controllers/check.py "$study" --seeds 19
python3 -B bench/controllers/test_check.py
python3 -IB bench/controllers/promotion.py --self-test
# Verify reproducibility of a negative result. This is not a promotion check.
cp "$study/confirmation/"{followup,followcal,warm}.csv "$tmp/"
status=0
python3 -IB bench/controllers/promotion.py "$tmp" || status=$?
test "$status" -eq 1
cmp "$study/confirmation/gates.csv" "$tmp/gates.csv"
cp "$study/queue.csv" "$tmp/"
python3 -IB bench/controllers/report.py --first-seed 101 --seeds 19 "$tmp"
cmp "$study/paired.csv" "$tmp/paired.csv"
python3 -IB bench/controllers/figure.py "$tmp/paired.csv" "$tmp/figures"
python3 -IB bench/controllers/width_figure.py "$tmp/followup.csv" "$tmp/figures"
for theme in light dark; do
  cmp "$tmp/figures/controllers-$theme.svg" ".assets/figures/controllers-$theme.svg"
  cmp "$tmp/figures/wide-jobs-$theme.svg" ".assets/figures/wide-jobs-$theme.svg"
done
