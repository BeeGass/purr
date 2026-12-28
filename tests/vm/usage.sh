#!/usr/bin/env bash
# The group receiving a temporary quota below exists only in this disposable VM.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -f /in/purr && -d /out ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
install -m 755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
mkdir -p /etc/slurm
cat > /etc/slurm/slurm.conf <<EOF
ClusterName=usage
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=10
EOF
printf 'ConstrainRAMSpace=yes\nConstrainSwapSpace=yes\nAllowedSwapSpace=0\n' >/etc/slurm/cgroup.conf
printf 'SampleInterval=1\n' >/etc/slurm/purr.conf
cd /root
purr daemon >/tmp/usage-daemon.log 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
until_true "the test node is idle" sh -c 'sinfo -h -o %T | grep -qx idle' || {
    cat /tmp/usage-daemon.log
    exit 1
}
cat > /root/throttle <<'EOF'
#!/bin/bash
set -eu
group=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)
[[ $group == /sys/fs/cgroup/*/job_*/step_batch ]] || { echo "$group"; exit 7; }
# Keep anonymous memory and a page-cache file live across timer samples.
payload=$(head -c 4194304 /dev/zero | tr '\0' a)
dd if=/dev/zero of=/tmp/page-cache bs=1M count=8 status=none
echo '10000 100000' > "$group/cpu.max"
end=$((SECONDS + 4))
while (( SECONDS < end )); do :; done
[[ ${#payload} == 4194304 ]]
EOF
job=$(sbatch --parsable --mem=128M -o /root/throttle.log /root/throttle)
until_true "the throttled job finished" over "$job"
[[ $(state "$job") == COMPLETED ]] || { cat /root/throttle.log; exit 1; }
cols=JobID,CPUPeriods,CPUThrottledPeriods,CPUThrottledUS,MaxAnonKB,MaxFileKB,PeakAnonKB,PeakFileKB,MemPeakKB,MemorySamples,OOMKills,ConsumedEnergyRaw
rows=$(sacct -nP -j "$job" -o "$cols")
echo "$rows"
IFS='|' read -r _ periods throttled us anon file a f charged samples oom energy <<<"$(grep -F "$job.batch|" <<<"$rows")"
[[ $oom == 0 && -z $energy ]]
(( periods >= throttled && throttled > 0 && us > 0 ))
[[ $(sacct -nPX -j "$job" -o StepCPUThrottledUS) == "$us" ]]
(( anon > 2048 && file > 4096 && a + f > 8192 && charged > 8192 && samples > 1 ))

# The parent's hierarchical events already include this step. Its killed
# process must count exactly once in the job row, including after a restart.
job=$(as alice sbatch --parsable --mem=32M --wrap='head -c 128m /dev/zero | tail')
until_true "the memory-limited task finished" over "$job"
cols=JobID,State,OOMEvents,OOMKills,OOMMeasuredNodes,MemPeakKB
before=$(sacct -nP -j "$job" -o "$cols")
echo "$before"
[[ $(state "$job") == OUT_OF_MEMORY ]]
parent=$(awk -F'|' -v j="$job" '$1 == j {print $4}' <<<"$before")
child=$(awk -F'|' -v j="$job.batch" '$1 == j {print $4}' <<<"$before")
(( parent > 0 && parent == child ))
kill "$daemon"
wait "$daemon" || true
purr daemon >>/tmp/usage-daemon.log 2>&1 &
daemon=$!
until_true "the controller recovered" over "$job"
[[ $(sacct -nP -j "$job" -o "$cols") == "$before" ]]
echo 'real cgroup throttling, memory components, OOM and recovery passed'
