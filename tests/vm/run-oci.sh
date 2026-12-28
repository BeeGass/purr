#!/usr/bin/env bash
# Only copies the runtime. All invocations happen as a job owner in the guest.
set -euo pipefail
cd -- "$(dirname -- "$0")/../.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/in"
cargo build -p purr --locked --offline --message-format=json |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' > "$work/files"
binary=$(grep '/purr$' "$work/files" | tail -n 1)
cp "$binary" "$work/in/purr"
root=${PURR_VM_OCI_ROOT:-}
for item in bin/busybox bin/runc lib/x86_64-linux-gnu/libseccomp.so.2; do
    src="$root/usr/$item"
    [[ -f $src ]] || src="$root/$item"
    cp -L "$src" "$work/in/"
done
cp tests/vm/{lib,oci}.sh "$work/in/"
tests/vm/run.sh --cpus 2 --mem 1792 --timeout 150 --out "$work/out" "$work/in" oci.sh
