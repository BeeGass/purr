#!/usr/bin/env bash
# Container entrypoint: boots the VM, relays the guest's output and turns what
# happened into an exit status.
#
#   entry.sh CPUS MEM_MB TIMEOUT_SECONDS SCRIPT SHOW_CONSOLE SYSTEMD
#
# Exit status: the script's own; 124 on timeout; 125 if the guest or QEMU
# failed before an exit status was reported.
set -euo pipefail

cpus=$1 mem=$2 limit=$3 script=$4 show_console=$5 systemd=$6

work=$(mktemp -d /tmp/vm.XXXXXX)
ctl=$work/ctl
console=$work/console.log
mkdir "$ctl"
: >"$ctl/stdout"
: >"$ctl/stderr"
: >"$console"

harness_fail() {
    echo "vm: $2" >&2
    if ((show_console == 0)); then
        echo "vm: end of the guest console:" >&2
        tail -n 30 "$console" >&2
    fi
    exit "$1"
}

cmdline="console=ttyS0 root=/dev/vda rw rootfstype=ext4 init=/init"
cmdline+=" panic=-1 oops=panic tsc=reliable no_timer_check"
# Without the CMOS RTC driver the wall clock stays on kvm-clock; setting it from
# the emulated RTC would leave it up to half a second off the host.
cmdline+=" initcall_blacklist=cmos_init"
cmdline+=" cryptomgr.notests VM_SCRIPT=$(printf '%s' "$script" | base64 -w0)"
cmdline+=" VM_SYSTEMD=$systemd"
((show_console)) || cmdline+=" quiet"

# Past the file size limit QEMU should see a failed write, which the guest
# notices, rather than die on a signal.
trap '' XFSZ
gnutimeout --kill-after=5 "$limit" qemu-system-x86_64 \
    -machine q35,accel=kvm,usb=off,sata=off,smbus=off,vmport=off,i8042=off \
    -cpu host -smp "$cpus" -m "${mem}M" \
    -nodefaults -no-user-config -display none -monitor none -no-reboot \
    -kernel /vm/vmlinuz -append "$cmdline" \
    -drive file=/vm/rootfs.qcow2,format=qcow2,if=virtio,snapshot=on \
    -serial "file:$console" \
    -fsdev local,id=vmin,path=/input,security_model=none,readonly=on \
    -device virtio-9p-pci,fsdev=vmin,mount_tag=vmin \
    -fsdev local,id=vmout,path=/output,security_model=none \
    -device virtio-9p-pci,fsdev=vmout,mount_tag=vmout \
    -fsdev "local,id=vmctl,path=$ctl,security_model=none" \
    -device virtio-9p-pci,fsdev=vmctl,mount_tag=vmctl \
    </dev/null &
qemu=$!

# GNU tail reads to the end once more after the watched process has gone.
follow() {
    gnutail --pid="$qemu" --sleep-interval=0.1 -n +1 -f "$1"
}
follow "$ctl/stdout" &
tails=($!)
follow "$ctl/stderr" >&2 &
tails+=($!)
if ((show_console)); then
    follow "$console" >&2 &
    tails+=($!)
fi

rc=0
wait "$qemu" || rc=$?
wait "${tails[@]}" || true

if ((rc == 124 || (rc == 137 && SECONDS >= limit))); then
    harness_fail 124 "timed out after ${limit}s, guest killed"
fi
if grep -q 'Kernel panic' "$console"; then
    harness_fail 125 "guest kernel panic"
fi
((rc == 0)) || harness_fail 125 "qemu exited with status $rc"
[[ -f $ctl/status ]] || harness_fail 125 "guest stopped without reporting an exit status"
status=$(<"$ctl/status")
if [[ ! $status =~ ^[0-9]{1,3}$ ]] || ((status > 255)); then
    harness_fail 125 "unreadable exit status from guest"
fi
if [[ -f $ctl/note ]]; then
    cat "$ctl/note" >&2
fi
exit "$status"
