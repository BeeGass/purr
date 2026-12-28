#!/usr/bin/env bash
# The only device directory used by these tests belongs to a fresh VM.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/in"
node=$(cargo test -p purr-node --test node --no-run --locked --message-format=json-render-diagnostics |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | grep '/node-' | tail -n 1)
install -m755 "$node" "$work/in/node"
cat >"$work/in/check.sh" <<'GUEST'
#!/usr/bin/env bash
set -euo pipefail
[[ ${PURR_VM:-} == 1 && ! -e /dev/nvidia0 ]]
ln -s /dev/null /dev/nvidia0
export PURR_MANAGED_GPU_TEST=1 PURR_TEST_THREADS=1
exec /in/node gpu_mode:: mps_broker::
GUEST
tests/vm/run.sh --cpus 2 --mem 1792 --timeout 120 --out "$work/out" "$work/in" check.sh
