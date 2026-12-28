#!/usr/bin/env bash
# Two synthetic render nodes backed by guest null/zero devices.
set -euo pipefail
[[ $PURR_VM == 1 && $EUID == 0 && -d /out && -f /in/purr ]] || exit 2
[[ ! -e /dev/nvidia0 && ! -e /dev/dri/renderD128 && ! -e /dev/dri/renderD129 ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
sys=$(mktemp -d /run/socket-topology.XXXXXXXX)
chmod 755 "$sys"
mkdir -p "$sys"/{bus/pci/devices,devices/system,fs/cgroup,class/drm} /dev/dri
mount --bind /sys/devices/system "$sys/devices/system"
mount --bind /sys/fs/cgroup "$sys/fs/cgroup"
fixture() {
    local render=$1 address=$2 cpus=$3
    local dev=$sys/bus/pci/devices/$address
    mkdir -p "$dev" "$sys/class/drm/$render"
    echo 0x1002 > "$dev/vendor"
    echo "PCI_SLOT_NAME=$address" > "$dev/uevent"
    echo -1 > "$dev/numa_node"
    echo "$cpus" > "$dev/local_cpulist"
    ln -sr "$dev" "$sys/class/drm/$render/device"
}
fixture renderD128 0000:01:00.0 2-3
fixture renderD129 0000:02:00.0 0-1
ln -s /dev/null /dev/dri/renderD128
ln -s /dev/zero /dev/dri/renderD129
mount --rbind "$sys" /sys
install -m755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
mkdir -p /etc/slurm
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=socket-fixture
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
GresTypes=gpu
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) Sockets=2 CoresPerSocket=2 ThreadsPerCore=1 CPUs=4 RealMemory=900 Gres=gpu:2
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=10
EOF
echo 'Name=gpu File=/dev/dri/renderD[128-129]' >/etc/slurm/gres.conf
printf 'ConstrainCores=yes\nConstrainDevices=yes\nConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
purr daemon >/tmp/sockets.log 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
until_true "registered synthetic devices" sh -c 'sinfo -h -o %T | grep -q "^idle$"' || {
    cat /tmp/sockets.log
    exit 1
}
cat >/home/alice/card <<'EOF'
#!/bin/sh
cpu=$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)
socket=$(cat "/sys/devices/system/cpu/cpu$cpu/topology/physical_package_id") || exit 1
echo "$socket/$ROCR_VISIBLE_DEVICES/$SLURM_GPUS_PER_SOCKET"
EOF
chmod 755 /home/alice/card
set -- -N1 -n2 --sockets-per-node=2 --ntasks-per-socket=1 --gpus-per-socket=1
expected=$'0/1/1\n1/0/1'
direct=$(as alice srun "$@" --cpu-bind=threads ./card | sort)
echo "direct $direct"
[[ $direct == "$expected" ]]
id=$(as alice sbatch --parsable "$@" --mem=128M --output=observed \
    --wrap='srun --cpu-bind=threads ./card')
until_true "the step completed" over "$id"
[[ $(state "$id") == COMPLETED && $(sort /home/alice/observed) == "$expected" ]]
if as alice srun "$@" --gpu-bind=none touch bypass; then exit 1; fi
[[ ! -e /home/alice/bypass ]]
echo "Both GPU masks followed the measured physical packages in direct and nested runs"
