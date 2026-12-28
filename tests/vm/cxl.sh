#!/usr/bin/env bash
# A private guest provides a simulated 128 MiB attachment and real memory limits.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /.vmctl && -f /in/purr ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
install -m 755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
mkdir -p /etc/slurm
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=fabric
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=512
PartitionName=main Nodes=ALL Default=YES OverSubscribe=EXCLUSIVE MaxTime=5
EOF
printf 'ConstrainRAMSpace=yes\nAllowedRAMSpace=100\n' >/etc/slurm/cgroup.conf
cat >/etc/slurm/purr.conf <<'EOF'
HardwareProfile=expand Partition=main Program=/root/provider AttachMiB=128
CxlPool=lab CapacityMiB=128 Profiles=main/expand
EOF
printf '%s\n' '- 0 0 - 0' >/root/attachment
cat >/root/provider <<'EOF'
#!/bin/bash
set -eu
case "$1" in
    inspect) cat /root/attachment ;;
    cas) shift
        [[ $* == "$(cat /root/attachment) "* && $# == 10 ]]
        shift 5
        echo "$*" >/root/attachment
        if [[ -e /root/interrupt && $1 != - ]]; then exit 23; fi
        if [[ -e /root/lost-release && $1 == - ]]; then rm /root/lost-release; exit 24; fi
        ;;
    *) exit 2 ;;
esac
EOF
chmod 700 /root/provider
purr daemon >/tmp/fabric-log 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
until_true "ready" sh -c 'sinfo -h -o %T | grep -qx idle' || { cat /tmp/fabric-log; exit 1; }
scontrol show config | grep 'CxlPool.*lab.*CapacityMiB=128'
cat >/home/alice/check <<'EOF'
#!/bin/bash
set -eu
group=$(cut -d: -f3 /proc/self/cgroup)
max=$(cat "/sys/fs/cgroup${group%/*}/memory.max")
echo "$PURR_HARDWARE_PROFILE $PURR_ATTACHED_MIB $max"
[[ $max == $((640 * 1024 * 1024)) ]]
EOF
chmod 755 /home/alice/check
if as alice srun --mem=640M ./check; then exit 1; fi
actual=$(as alice srun --hardware-profile=expand --mem=640M ./check)
echo "$actual"
[[ $actual == "expand 128 671088640" ]]
until_true "baseline restored" grep -qx -- '- 0 0 - 0' /root/attachment
touch /root/interrupt
if as alice srun --hardware-profile=expand --mem=640M touch denied; then exit 1; fi
until_true "rollback after partial attachment" grep -qx -- '- 0 0 - 0' /root/attachment
[[ ! -e /home/alice/denied ]]
rm /root/interrupt
until_true "the provider failure isolated the node" sh -c 'sinfo -h -o %t | grep -Eq "down|drain"'
scontrol update NodeName=vm1 State=RESUME
until_true "the recovered node is idle" sh -c 'sinfo -h -o %T | grep -qx idle'
[[ $(as alice srun --hardware-profile=expand --mem=640M ./check) == "$actual" ]]
echo "pool selection, cgroup extension, rollback and reuse passed"
touch /root/lost-release
batch=$(as alice sbatch --parsable --requeue --hardware-profile=expand --mem=640M --wrap='echo once >> ran; ./check')
until_true "failed post-execution clearance is terminal" over "$batch"
[[ $(state "$batch") == NODE_FAIL && $(cat /home/alice/ran) == once ]]
until_true "daemon verified original attachment" grep -qx -- '- 0 0 - 0' /root/attachment
spool=/var/spool/slurmd/purr
[[ ! -e $spool/hardware-intent-v1 && -s $spool/hardware-clearance-v1 ]]
scontrol update NodeName=vm1 State=RESUME
until_true "recovered hardware can be reused" sh -c 'sinfo -h -o %T | grep -qx idle'
[[ $(as alice srun --hardware-profile=expand --mem=640M ./check) == "$actual" ]]
[[ $(state "$batch") == NODE_FAIL && $(cat /home/alice/ran) == once ]]
echo "recovered CXL clearance did not rerun a completed payload"
