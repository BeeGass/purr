#!/usr/bin/env bash
# Synthetic PCIe / RDMA devices only, inside the disposable guest. Preserve
# the VM's CPU topology and cgroup mount for actual job launch and teardown.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /out && -f /in/purr ]] || exit 2
[[ ! -e /dev/nvidia0 && ! -e /dev/dri/renderD128 && ! -e /dev/dri/renderD129 ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
sys=$(mktemp -d /run/io-topology.XXXXXXXX)
chmod 755 "$sys"
mkdir -p "$sys"/{bus/pci/devices,devices/system,fs/cgroup,class/drm,class/infiniband}
mount --bind /sys/devices/system "$sys/devices/system"
mount --bind /sys/fs/cgroup "$sys/fs/cgroup"
root=$sys/devices/pci0000:00
bridge() {
    local path=$1 type=$2
    mkdir -p "$path"
    printf '\020' | dd of="$path/config" bs=1 seek=6 conv=notrunc status=none
    printf '\001' | dd of="$path/config" bs=1 seek=14 conv=notrunc status=none
    printf '\100' | dd of="$path/config" bs=1 seek=52 conv=notrunc status=none
    printf '\020\000%s' "$type" | dd of="$path/config" bs=1 seek=64 conv=notrunc status=none
}
endpoint() {
    local place=$1 class=$2 address
    address=$(basename "$place")
    mkdir -p "$place" "$sys/class/$class"
    echo "PCI_SLOT_NAME=$address" > "$place/uevent"
    echo 0x1002 > "$place/vendor"
    echo 0 > "$place/numa_node"
    echo 0-1 > "$place/local_cpulist"
    ln -sr "$place" "$sys/bus/pci/devices/$address"
    ln -sr "$place" "$sys/class/$class/device"
}
port() {
    local dir=$sys/class/infiniband/$1/ports/1
    mkdir -p "$dir"
    echo '4: ACTIVE' > "$dir/state"
    echo "$2" > "$dir/link_layer"
    if [[ $2 == Ethernet ]]; then
        mkdir -p "$dir/gids" "$dir/gid_attrs/types"
        echo 'RoCE v2' > "$dir/gid_attrs/types/0"
        echo 'fe80::1' > "$dir/gids/0"
    fi
}

# Root port (0x40), switch upstream (0x50), downstream (0x60).
bridge "$root/0000:00:01.0" '@'
branch=$root/0000:00:01.0/0000:01:00.0
bridge "$branch" P
bridge "$branch/0000:02:01.0" '`'
endpoint "$branch/0000:02:01.0/0000:03:00.0" drm/renderD128
bridge "$branch/0000:02:02.0" '`'
far=$branch/0000:02:02.0/0000:04:00.0
bridge "$far" P
bridge "$far/0000:05:01.0" '`'
endpoint "$far/0000:05:01.0/0000:06:00.0" infiniband/mlx5_0
port mlx5_0 Ethernet

bridge "$root/0000:00:07.0" '@'
branch=$root/0000:00:07.0/0000:07:00.0
bridge "$branch" P
bridge "$branch/0000:08:01.0" '`'
endpoint "$branch/0000:08:01.0/0000:09:00.0" drm/renderD129
bridge "$branch/0000:08:02.0" '`'
endpoint "$branch/0000:08:02.0/0000:0a:00.0" infiniband/mlx5_7
port mlx5_7 InfiniBand
mkdir -p /dev/dri
ln -s /dev/null /dev/dri/renderD128
ln -s /dev/zero /dev/dri/renderD129
mount --rbind "$sys" /sys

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
GresTypes=gpu
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900 Gres=gpu:2
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=10
EOF
echo 'Name=gpu File=/dev/dri/renderD[128-129]' >/etc/slurm/gres.conf
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
if [[ -x /in/purr-v3 ]]; then
    install -m 755 /in/purr-v3 /usr/local/bin/purr-v3
    purr-v3 daemon >/tmp/fabric-old.log 2>&1 &
    old_pid=$!
    until_true "old daemon started" purr-v3 sinfo -h
    older=$(as alice purr-v3 sbatch --parsable --mem=64M --wrap='touch before; until test -e release; do sleep 0.05; done')
    until_true "v3 job started" test -e /home/alice/before
    kill "$old_pid"
    wait "$old_pid" || true
fi
purr daemon >/tmp/fabric-daemon.log 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
until_true "the synthetic devices are registered" sh -c 'sinfo -h -o %T | grep -Eq "^(idle|mixed|allocated)$"' || {
    cat /tmp/fabric-daemon.log
    exit 1
}

if [[ -n ${older:-} ]]; then
    if as alice srun --jobid="$older" --overlap -n1 --hca-bind=closest touch downgraded; then exit 1; fi
    [[ ! -e /home/alice/downgraded ]]
    as alice srun --jobid="$older" --overlap -n1 touch release
    until_true "v3 job recovered" over "$older"
    [[ $(state "$older") == COMPLETED ]]
    echo 'protocol 3 preserved ordinary steps and refused a silent HCA downgrade'
fi

purr gpus --json >/tmp/cards.json
cat /tmp/cards.json
for n in 1 2; do grep -Eq "\"pcie_switches\":[[:space:]]*$n([,[:space:]]|$)" /tmp/cards.json; done
cat >/home/alice/observe <<'EOF'
#!/bin/sh
echo "$ROCR_VISIBLE_DEVICES|${PURR_HCA-unset}|${NCCL_IB_HCA-unset}|${UCX_NET_DEVICES-unset}|${PURR_HCA_SOURCE-unset}"
EOF
chmod 755 /home/alice/observe

# One card has the shorter path, despite having the higher device index.
default=$(as alice srun --gres=gpu:1 ./observe)
echo "default $default"
[[ $default == '1|unset|unset|unset|unset' ]]
bound=$(as alice srun --gres=gpu:1 --hca-bind=closest ./observe)
echo "bound $bound"
[[ $bound == '1|mlx5_7:1|=mlx5_7:1|mlx5_7:1|gpu' ]]
both=$(as alice srun --gres=gpu:2 -n2 --gpu-bind=map_gpu:1,0 --hca-bind=closest -l ./observe | sort)
echo "$both"
grep -Fq '0: 1|mlx5_7:1|=mlx5_7:1|mlx5_7:1|gpu' <<<"$both"
grep -Fq '1: 0|mlx5_0:1|=mlx5_0:1|mlx5_0:1|gpu' <<<"$both"
# The batch wrapper chooses first, then each step resolves its own task mask.
batch=$(as alice sbatch --parsable -n2 --mem=128M --gres=gpu:2 --hca-bind=closest \
    -o step-masks --wrap='srun -l -n2 --gres=gpu:2 --gpu-bind=map_gpu:1,0 ./observe')
until_true "bound step ended" over "$batch"
[[ $(state "$batch") == COMPLETED && $(sort /home/alice/step-masks) == "$both" ]]
plain=$(as alice purr run -c1 -m64M -t1m --hca-bind=closest -- ./observe)
[[ $plain == *'|cpu' ]]
manual=$(as alice env UCX_NET_DEVICES=custom srun --hca-bind=none ./observe)
[[ $manual == *'|custom|unset' ]]
limited=$(as alice env NCCL_IB_HCA==mlx5_0:1 UCX_NET_DEVICES=mlx5_0:1 srun --gres=gpu:1 --hca-bind=closest ./observe)
[[ $limited == '1|mlx5_0:1|=mlx5_0:1|mlx5_0:1|gpu' ]]
# Drop the simulated link after registration. A restricted request must
# fail before it starts an application or broadens the user mask.
echo '1: DOWN' > "$sys/class/infiniband/mlx5_0/ports/1/state"
if as alice env UCX_NET_DEVICES=mlx5_0:1 srun --gres=gpu:1 --hca-bind=closest touch never; then exit 1; fi
[[ ! -e /home/alice/never ]]
echo 'PCIe switches, RDMA discovery, placement, masks, port loss and CPU/GPU binding passed'
