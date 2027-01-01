#!/usr/bin/env bash
# Recompute the decision without rewriting any archived results.
set -euo pipefail
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
cp bench/results/controller-study/confirmation/{followup,followcal,warm}.csv "$tmp/"
python3 -IB bench/controllers/promotion.py "$tmp"
