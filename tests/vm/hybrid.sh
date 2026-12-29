#!/usr/bin/env bash
# Use ordinary character devices only inside the disposable guest.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /.vmctl && -f /in/purr ]] || exit 2
[[ ! -e /dev/nvidia0 && ! -e /dev/dri/renderD128 && ! -e /dev/kfd ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
sys=$(mktemp -d /run/mixed.XXXXXXXX)
chmod 755 "$sys"
mkdir -p "$sys"/{devices/system,fs/cgroup,class/drm/renderD128/device} /dev/dri /etc/slurm
mount --bind /sys/devices/system "$sys/devices/system"
mount --bind /sys/fs/cgroup "$sys/fs/cgroup"
echo 0x1002 > "$sys/class/drm/renderD128/device/vendor"
mount --rbind "$sys" /sys
ln -s /dev/full /dev/nvidia0
ln -s /dev/zero /dev/dri/renderD128
install -m 755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=mixed
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
GresTypes=gpu
KillWait=1
NodeName=n NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900 Gres=gpu:cuda:1,gpu:amd:1
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=10
EOF
printf 'Name=gpu Type=cuda File=/dev/nvidia0\nName=gpu Type=amd File=/dev/dri/renderD128\n' >/etc/slurm/gres.conf
printf 'ConstrainDevices=yes\nConstrainCores=yes\nConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
cat >/run/meter <<'METER'
#!/bin/sh
if [ "$1" = --describe ]; then
    printf 'gpu /dev/nvidia0 memory 5000\ngpu /dev/dri/renderD128 memory 5000\n'
    exit 0
fi
while :; do echo end; sleep 1; done
METER
chmod 755 /run/meter
echo GpuMeter=/run/meter >/etc/slurm/purr.conf
purr daemon >/tmp/hybrid-daemon 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
until_true "both synthetic devices available" sh -c 'sinfo -h -o %T | grep -qx idle' || {
    cat /tmp/hybrid-daemon
    exit 1
}
cat >/home/alice/check-masks <<'EOF'
#!/bin/sh
set -eu
if [ "$1" = exact ]; then
    [ "$CUDA_DEVICE_ORDER" = PCI_BUS_ID ] && [ -z "${NVIDIA_VISIBLE_DEVICES-}" ] || exit 14
    set -- cuda
fi
printf '%s|%s\n' "$CUDA_VISIBLE_DEVICES" "$ROCR_VISIBLE_DEVICES"
unset CUDA_VISIBLE_DEVICES ROCR_VISIBLE_DEVICES
test "$1" = both && exit 0
if [ "$1" = cuda ]; then own=/dev/nvidia0; other=/dev/dri/renderD128
else own=/dev/dri/renderD128; other=/dev/nvidia0; fi
head -c 1 "$own" >/dev/null
if head -c 1 "$other" >/dev/null 2>&1; then exit 13; fi
EOF
chmod 755 /home/alice/check-masks
as alice sh -c 'head -c 1 /dev/nvidia0 /dev/dri/renderD128 >/dev/null'
[[ $(as alice srun --gres=gpu:cuda:1 ./check-masks cuda) == '0|' ]]
[[ $(as alice srun --gres=gpu:amd:1 ./check-masks amd) == '|0' ]]
masks=$(as alice srun -n2 --gres=gpu:2 --gpu-bind=map_gpu:1,0 -l ./check-masks both | sort)
echo "$masks"
grep -Fq '0: |0' <<<"$masks"
grep -Fq '1: 0|' <<<"$masks"
# Record the variables from the scheduled task.
# shellcheck disable=SC2016
job=$(as alice env CUDA_DEVICE_ORDER=PCI_BUS_ID sbatch --parsable --mem=128M --gres=gpu:cuda:1 \
    --wrap='echo "$CUDA_VISIBLE_DEVICES|$ROCR_VISIBLE_DEVICES" > live-mask; exec sleep 60')
until_true "one synthetic GPU assigned" has /home/alice/live-mask
mask=$(as alice env CUDA_VISIBLE_DEVICES=999 ROCR_VISIBLE_DEVICES=999 \
    CUDA_DEVICE_ORDER=FASTEST_FIRST NVIDIA_VISIBLE_DEVICES=all \
    sdebug "$job" --exact --step batch -- ./check-masks exact)
[[ $mask == '0|' && $mask == "$(cat /home/alice/live-mask)" ]]
as alice scancel "$job"
until_true "the debugged task ended" over "$job"
[[ $(state "$job") == CANCELLED ]]
echo 'mixed CUDA and ROCm ordinals, binding and job device fences passed'
