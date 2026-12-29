#!/usr/bin/env bash
# All commands and files below exist exclusively inside the test guest.
set -euo pipefail
[[ $PURR_VM == 1 && $EUID == 0 && -d /out && -f /in/purr && ! -e /dev/nvidia0 ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
install -m755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
mkdir -p /etc/slurm
threads=$(cat /in/threads)
[[ $threads == 1 || $threads == 2 ]]
cores=$((2 / threads))
configuration() {
    cat >/etc/slurm/slurm.conf <<EOF
ClusterName=cpu
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
AllowSpecResourcesUsage=$1
SelectTypeParameters=CR_Core_Memory
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) Sockets=2 CoresPerSocket=$cores ThreadsPerCore=$threads CPUs=4 RealMemory=900 $2
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=64 MaxTime=10
EOF
}
configuration no CoreSpecCount=1
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
purr daemon >/tmp/spec.log 2>&1 &
daemon=$!
cleanup() {
    local rc=$?
    kill "$daemon" 2>/dev/null || true
    if ((rc)); then
        cat /tmp/spec.log
        if [[ -f /home/alice/steps ]]; then cat /home/alice/steps; fi
    fi
}
trap cleanup EXIT
until_true "idle node" sh -c 'sinfo -h -o %T | grep -q "^idle$"'
cat >/home/alice/check <<'EOF'
#!/bin/sh
set -eu
before=$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)
taskset -pc 0-3 $$ >/dev/null
after=$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)
cg=$(cut -d: -f3 /proc/self/cgroup)
mask=$(cat "/sys/fs/cgroup$cg/cpuset.cpus.effective")
test "$before" = "$after" && test "$mask" = "$after" || exit 24
echo "$SLURM_CPUS_ON_NODE $SLURM_JOB_CPUS_PER_NODE $after"
EOF
chmod 755 /home/alice/check
partial=$((4 - threads))
last=$((partial - 1))
observe() {
    local expected=$1 actual
    shift
    actual=$(as alice srun -n1 --cpu-bind=none "$@" ./check)
    echo "$* got $actual"
    [[ $actual == "$expected" ]]
}
observe "$partial $partial 0-$last" --exclusive
if as alice srun --core-spec=0 touch bypass; then exit 1; fi
[[ ! -e /home/alice/bypass ]]
scontrol show node vm1 | grep -q "CPUEfctv=$partial CPUTot=4"
configuration yes CoreSpecCount=1
scontrol reconfigure
observe "4 4 0-3" -S0
configuration yes CpuSpecList=0
scontrol reconfigure
observe "$partial $partial $threads-3" --exclusive
observe "4 4 0-3" -S0
configuration yes ""
scontrol reconfigure
observe "$partial $partial 0-$last" -S1
observe '3 3 0-2' --thread-spec=1
as alice salloc --thread-spec=1 -n1 srun --cpu-bind=none ./check >/tmp/salloc
grep -Fxq '3 3 0-2' /tmp/salloc
if as alice srun --thread-spec=1 -n4 touch over; then exit 1; fi
if as alice srun --core-spec=1 --cpu-bind=map_cpu:3 touch widened; then exit 1; fi
[[ ! -e /home/alice/over && ! -e /home/alice/widened ]]
cat >/home/alice/nested <<'EOF'
#!/bin/sh
set -eu
./check
unset SLURM_THREAD_SPEC
srun -n1 --cpu-bind=none ./check
srun -n1 -c1 --cpu-bind=threads ./check
if srun -n4 touch over; then exit 25; fi
if srun -n1 --core-spec=0 touch override; then exit 26; fi
EOF
job=$(as alice sbatch --parsable --hold -n1 --output=steps --wrap='sh nested')
as alice scontrol update JobId="$job" CoreSpec=1
[[ $(as alice squeue -h -j "$job" -o '%X') == 1 ]]
as alice scontrol update JobId="$job" ThreadSpec=1
if as alice scontrol update JobId="$job" CoreSpec=4; then exit 1; fi
as alice scontrol show job "$job" | grep -q 'ThreadSpec=1'
as alice scontrol release "$job"
until_true "batch and step complete" over "$job"
[[ $(state "$job") == COMPLETED ]]
[[ $(grep -c '^3 3 0-2$' /home/alice/steps) == 2 ]]
grep -Fxq '1 3 0' /home/alice/steps
[[ ! -e /home/alice/over && ! -e /home/alice/override ]]
report=$(as alice sacct -j "$job" -n -P -o JobIDRaw,AllocCPUS)
echo "$report"
grep -Fxq "$job|4" <<<"$report"
grep -Fxq "$job.0|3" <<<"$report"
grep -Fxq "$job.1|1" <<<"$report"
kill "$daemon"
wait "$daemon" || true
purr daemon >>/tmp/spec.log 2>&1 &
daemon=$!
until_true "specialized history recovered" over "$job"
[[ $(as alice sacct -j "$job" -n -P -o JobIDRaw,AllocCPUS) == "$report" ]]
echo "Specialized cpuset, admission, pending updates, charging and inherited steps passed with $threads thread(s) per core"
