#!/usr/bin/env bash
# Runs the tests that need root, each in a throwaway virtual machine of its own, see README.md.
# Give the cargo profile as an argument to test another build than the default.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."

profile=${1:-dev}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/in"

built() { # cargo arguments: where the executable is that this builds
    cargo "$@" --profile "$profile" --message-format=json |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1
}
install -m 755 "$(built build -p purr)" "$work/in/purr"
install -m 755 "$(built test -p purr-node --test node --no-run)" "$work/in/node"
install -m 755 tests/vm/{system,service,hosts}.sh "$work/in"
install -m 644 tests/vm/lib.sh "$work/in"
cp -r packaging "$work/in"

declare -A options=([node]="" [system.sh]="" [service.sh]=--systemd [hosts.sh]="--systemd --mem 3500")
status=0
run() { # run SCRIPT...: all of them at once
    local script
    local -A running
    for script; do
        # shellcheck disable=SC2086 # several options
        tests/vm/run.sh ${options[$script]} --timeout 900 --out "$work/out-$script" \
            "$work/in" "$script" >"$work/$script.log" 2>&1 &
        running[$script]=$!
    done
    for script; do
        if wait "${running[$script]}"; then
            echo "ok      $script: $(tail -n 1 "$work/$script.log")"
        else
            echo "FAILED  $script"
            # The first failed assertion can be far above the journals of all five hosts.
            cat "$work/$script.log"
            status=1
        fi
    done
}
run node system.sh
run service.sh hosts.sh
exit "$status"
