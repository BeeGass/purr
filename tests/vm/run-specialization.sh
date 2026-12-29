#!/usr/bin/env bash
# No affinity or cgroup changes on the host. Each guest owns its controller.
set -euo pipefail
cd -- "$(dirname -- "$0")/../.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/in"
binary=$(cargo build -p purr --locked --message-format=json |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | grep '/purr$' | tail -n 1)
install -m755 "$binary" "$work/in/purr"
install -m644 tests/vm/{lib,specialization}.sh "$work/in"
for threads in 1 2; do
    echo "$threads" > "$work/in/threads"
    tests/vm/run.sh --cpus 4 --sockets 2 --threads "$threads" --mem 1792 --timeout 120 \
        --out "$work/out-$threads" "$work/in" specialization.sh
done
