#!/usr/bin/env bash
# Runs the tests that need root, each in a throwaway virtual machine of its own, see README.md.
# Give the cargo profile as an argument to test another build than the default.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."

# Use the same optimizations and debug assertions as the workspace tests.
profile=${1:-test}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/in"

built() { # cargo arguments: where the executable is that this builds
    cargo "$@" --profile "$profile" --message-format=json |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1
}
install -m 755 "$(built build -p purr --bin purr)" "$work/in/purr"
if [[ -n ${PURR_V3_VERSION:-} ]]; then
    install -m 755 "$PURR_V3_VERSION" "$work/in/purr-v3"
fi
install -m 755 "$(built test -p purr-node --test node --no-run)" "$work/in/node"
install -m 755 tests/vm/{node,system,service,hosts,ssh,pool,usage,rank-shell,nic-affinity,hybrid,cxl,tenant-fabric,delegated,gpu-cleanup,mig-layout,mail,reboot}.sh "$work/in"
cc -shared -O2 -Wall -Wextra -Werror -fPIC tests/vm/mig-nvml.c -o "$work/in/libnvidia-ml.so.1"
if [[ -n ${PURR_VM_OPENSSL:-} ]]; then
    install -m 755 "$PURR_VM_OPENSSL" "$work/in/fixture-openssl"
fi
if [[ -n ${PURR_VM_MODULES:-} ]]; then
    for module in inet_diag tcp_diag; do
        install -m 644 "$PURR_VM_MODULES/kernel/net/ipv4/$module.ko.zst" \
            "$work/in/$(basename "$PURR_VM_MODULES")-$module.ko.zst"
    done
fi
install -m 644 tests/vm/lib.sh "$work/in"
cp -r packaging "$work/in"

declare -A options=([node.sh]="" [system.sh]="" [pool.sh]="" [service.sh]=--systemd [ssh.sh]=--systemd
    [hosts.sh]="--systemd --mem 3500" [usage.sh]="" [rank-shell.sh]="" [nic-affinity.sh]="" [hybrid.sh]=""
    [cxl.sh]="" [tenant-fabric.sh]="" [delegated.sh]="" [reboot.sh]=""
    [gpu-cleanup.sh]="" [mig-layout.sh]="--cpus 2 --mem 1536" [mail.sh]="--cpus 2 --mem 1792")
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
run node.sh system.sh ssh.sh
run service.sh hosts.sh pool.sh
run usage.sh rank-shell.sh
run nic-affinity.sh hybrid.sh
run cxl.sh tenant-fabric.sh delegated.sh reboot.sh
run gpu-cleanup.sh mig-layout.sh mail.sh
exit "$status"
