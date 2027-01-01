#!/usr/bin/env bash
# See bench/README.md for the evidence requirements and independent baseline selection.
set -euo pipefail
exec python3 -I -B "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")/gate.py" "$@"
