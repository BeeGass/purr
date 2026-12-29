#!/usr/bin/env bash
# Guest-only ABI and command fixtures. Never look for a driver on the host.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /.vmctl && -f /in/purr ]] || exit 2
[[ ! -e /dev/nvidia0 && ! -e /dev/nvidia-caps && ! -e /proc/driver/nvidia ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
install -m 755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
install -d -m 700 /root/fixture /root/mig-state
install -m 755 /in/libnvidia-ml.so.1 /root/fixture/
mkdir -p /etc/slurm /dev/nvidia-caps
fixture=/root/fixture
caps=$fixture/driver/nvidia/capabilities/gpu0/mig
mkdir -p "$caps"/gi{7,8}/ci0
echo 'DeviceFileMinor: 9' >"$caps/gi7/access"
echo 'DeviceFileMinor: 10' >"$caps/gi7/ci0/access"
echo 'DeviceFileMinor: 11' >"$caps/gi8/access"
echo 'DeviceFileMinor: 12' >"$caps/gi8/ci0/access"
mount --bind "$fixture/driver" /proc/driver
printf 'Character devices:\n195 nvidia-frontend\n238 nvidia-caps\n' >"$fixture/devices"
mount --bind "$fixture/devices" /proc/devices
mknod -m 666 /dev/nvidia0 c 195 0
for n in 9 10 11 12; do mknod -m 666 "/dev/nvidia-caps/nvidia-cap$n" c 238 "$n"; done
cat >"$fixture/nvidia-smi" <<'EOF'
#!/bin/bash
set -euo pipefail
cd /root/fixture
[[ $1 == mig && $2 == -i && $3 == GPU-00000000-0000-0000-0000-000000000001 ]]
shift 3
case "$*" in
    -lgi)
        if [[ -e empty && ! -e gi ]]; then echo 'No GPU instances found.'; exit 0; fi
        echo '| GPU instances: |'
        echo '| GPU Name Profile Instance Placement |'
        echo '| ID ID Start:Size |'
        if [[ -e gi ]]; then echo '| 2 MIG 1g.5gb 19 7 0:1 |'; fi
        if [[ ! -e empty ]]; then echo '| 2 MIG 1g.5gb 19 8 1:1 |'; fi
        ;;
    '-cgi 19:0 -C')
        [[ ! -e gi && ! -e ci && ! -e busy && ! -e pending ]]
        echo create >>operations
        touch gi
        echo 'Successfully created GPU instance ID 7 on GPU 2 using profile MIG 1g.5gb (ID 19)'
        if [[ -e partial ]]; then exit 23; fi
        touch ci
        echo 'Successfully created compute instance ID 0 on GPU 2 GPU instance ID 7 using profile MIG 1g.5gb (ID 0)'
        ;;
    '-dci -gi 7 -ci 0')
        [[ -e gi && -e ci && ! -e busy ]]
        echo remove-ci >>operations
        rm ci
        if [[ -e lost ]]; then rm lost; exit 27; fi
        ;;
    '-dgi -gi 7')
        [[ -e gi && ! -e ci && ! -e busy ]]
        echo remove-gi >>operations
        rm gi
        ;;
    *) echo "$*" >unexpected; exit 75 ;;
esac
EOF
cat >/root/provider <<'EOF'
#!/bin/bash
set -eu
export LD_LIBRARY_PATH=/root/fixture
provider=(/usr/local/bin/purr mig-layout --state /root/mig-state \
  --gpu GPU-00000000-0000-0000-0000-000000000001 --layout tiny --slots 19:0 \
  --smi /root/fixture/nvidia-smi)
if [[ ! -e /root/fixture/empty ]]; then
    provider+=(--keep MIG-00000000-0000-0000-0000-000000000008)
fi
if [[ $1 == cas ]]; then
    key=/root/fixture/restore
    if [[ $2 == - ]]; then key=/root/fixture/apply; fi
    if [[ ! -f $key ]]; then printf '%s\n' "$@" >"$key"
    elif [[ ! -f $key.rejected ]]; then
        mapfile -t stale <"$key"
        if "${provider[@]}" "${stale[@]}" 2>"$key.error"; then exit 73; fi
        grep -Eq 'stale MIG comparison|wrong layout or retired' "$key.error"
        touch "$key.rejected"
    fi
fi
exec "${provider[@]}" "$@" 2>>/root/fixture/errors
EOF
cat >/run/meter <<'EOF'
#!/bin/sh
if [ "$1" = --describe ]; then
    echo 'gpu /dev/nvidia-caps/nvidia-cap10 memory 5000'
    exit 0
fi
while :; do echo end; sleep 1; done
EOF
chmod 700 "$fixture/nvidia-smi" /root/provider /run/meter
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=instances
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
GresTypes=gpu
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=512 Gres=gpu:1
PartitionName=main Nodes=ALL Default=YES OverSubscribe=EXCLUSIVE MaxTime=5
EOF
echo 'Name=gpu File=/dev/nvidia-caps/nvidia-cap10' >/etc/slurm/gres.conf
printf 'ConstrainDevices=yes\nConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
cat >/etc/slurm/purr.conf <<'EOF'
GpuMeter=/run/meter
HardwareProfile=managed Partition=main Default=yes Program=/root/provider Layout=tiny Slices=1 TimeoutSeconds=20
EOF
cat >/home/alice/check <<'EOF'
#!/bin/bash
set -eu
export LC_ALL=C
[[ $PURR_HARDWARE_LAYOUT == tiny && $CUDA_VISIBLE_DEVICES == MIG-00000000-0000-0000-0000-000000000007 ]]
# The simulated minors have no backing driver. The unassigned one must
# fail earlier in cgroup BPF, before reaching the device.
for n in 9 10 11 12; do
    err=$(head -c1 "/dev/nvidia-caps/nvidia-cap$n" 2>&1) && exit 31
    if ((n < 11)); then [[ $err == *"No such device or address"* ]]
    else [[ $err == *"Operation not permitted"* || $err == *"Permission denied"* ]]; fi
done
echo "$CUDA_VISIBLE_DEVICES"
EOF
chmod 755 /home/alice/check
# The same user can reach both retained minors outside the job's cgroup.
for n in 11 12; do
    err=$(as alice env LC_ALL=C head -c1 "/dev/nvidia-caps/nvidia-cap$n" 2>&1) && exit 31
    [[ $err == *"No such device or address"* ]]
done
purr daemon >/tmp/instances-log 2>&1 &
daemon=$!
trap 'rc=$?; kill "$daemon" 2>/dev/null || true; if ((rc)); then cat /tmp/instances-log /root/fixture/{errors,operations,unexpected} 2>/dev/null || true; fi' EXIT
idle() { until_true "node ready" sh -c 'sinfo -h -o %T | grep -qx idle'; }
idle
profile=(--hardware-profile=managed --gpus-per-node=1)
if /root/provider inspect </dev/null; then exit 1; fi
[[ $(as alice srun "${profile[@]}" ./check) == MIG-00000000-0000-0000-0000-000000000007 ]]
idle
[[ ! -e $fixture/gi && ! -e $fixture/ci && ! -e $fixture/unexpected ]]
[[ $(cat "$fixture/operations") == $'create\nremove-ci\nremove-gi' ]]
echo 'owned CI visible, retained capabilities fenced, exact restoration passed'
for fault in busy pending partial; do
    touch "$fixture/$fault"
    if as alice srun "${profile[@]}" touch denied; then exit 1; fi
    until_true 'failed preparation drains node' sh -c 'sinfo -h -o %t | grep -Eq "down|drain"'
    [[ ! -e /home/alice/denied && ! -e $fixture/gi && ! -e $fixture/ci && ! -e $fixture/unexpected ]]
    rm "$fixture/$fault"
    scontrol update NodeName=vm1 State=RESUME
    idle
done
[[ $(cat "$fixture/operations") == $'create\nremove-ci\nremove-gi\ncreate\nremove-gi' ]]
[[ -f $fixture/apply.rejected && -f $fixture/restore.rejected ]]
echo 'busy, pending and stale apply/restore rejected, partial default CI rolled back'
job=$(as alice sbatch --parsable "${profile[@]}" --wrap 'touch running; sleep 90')
until_true 'batch job started' test -f /home/alice/running
[[ -f $fixture/gi && -f $fixture/ci ]]
as alice scancel "$job"
idle
[[ ! -e $fixture/gi && ! -e $fixture/ci && ! -e $fixture/unexpected ]]
[[ $(tail -3 "$fixture/operations") == $'create\nremove-ci\nremove-gi' ]]
echo 'cancelled job reaped and restored, retained GI untouched'
touch "$fixture/lost"
before=$(wc -l <"$fixture/operations")
# The default profile also protects a job that omitted --hardware-profile.
batch=$(as alice sbatch --parsable --requeue --gpus-per-node=1 --wrap='echo once >> ran; ./check')
until_true "post-execution cleanup failure is terminal" over "$batch"
[[ $(state "$batch") == NODE_FAIL && $(cat /home/alice/ran) == once ]]
until_true 'restoration error drains node' sh -c 'sinfo -h -o %t | grep -Eq "down|drain"'
[[ ! -e $fixture/gi && ! -e $fixture/ci && ! -e $fixture/lost && ! -e $fixture/unexpected ]]
spool=/var/spool/slurmd/purr
[[ ! -e $spool/hardware-intent-v1 && -s $spool/hardware-clearance-v1 ]]
[[ $(wc -l <"$fixture/operations") == $((before + 3)) ]]
[[ $(tail -3 "$fixture/operations") == $'create\nremove-ci\nremove-gi' ]]
echo 'lost CI deletion receipt reconciled by the daemon without replay'
# Between generations the synthetic site switches to an empty starting board.
touch "$fixture/empty"
scontrol update NodeName=vm1 State=RESUME
idle
[[ $(as alice srun "${profile[@]}" ./check) == MIG-00000000-0000-0000-0000-000000000007 ]]
idle
[[ ! -e $fixture/gi && ! -e $fixture/ci && ! -e $fixture/unexpected ]]
[[ $(tail -3 "$fixture/operations") == $'create\nremove-ci\nremove-gi' ]]
echo 'empty board provisioned, used and returned to its initial state'
[[ $(state "$batch") == NODE_FAIL && $(cat /home/alice/ran) == once ]]
