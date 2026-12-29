#!/usr/bin/env bash
# Only the executable and a file-writing provider fixture cross into the VM.
set -euo pipefail
cd -- "$(dirname -- "$0")/../.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/in"
cargo build -p purr --locked --offline --message-format=json |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' > "$work/files"
binary=$(grep '/purr$' "$work/files" | tail -n 1)
cp "$binary" "$work/in/purr"
cp tests/vm/{lib,mail}.sh "$work/in/"
tests/vm/run.sh --cpus 2 --mem 1792 --timeout 120 --out "$work/out" "$work/in" mail.sh
