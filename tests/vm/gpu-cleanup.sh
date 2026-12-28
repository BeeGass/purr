#!/usr/bin/env bash
# Two real Unix owners and one synthetic whole card in a disposable VM.
set -Eeuo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /.vmctl && -f /in/purr && ! -e /dev/nvidia0 ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
install -m 755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
hostname scrub-host
mkdir -p /etc/slurm /run/card
ln -s /dev/full /dev/nvidia0
head -c 4096 /dev/zero > /run/card/zero
cp /run/card/zero /run/card/memory
chmod 600 /run/card/memory
printf 'old-owner-secret' | dd conv=notrunc of=/run/card/memory status=none
cat > /etc/slurm/slurm.conf <<EOF
ClusterName=scrub
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
GresTypes=gpu
KillWait=1
NodeName=n1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900 Gres=gpu:1
PartitionName=main Nodes=ALL Default=YES OverSubscribe=EXCLUSIVE DefMemPerCPU=100 MaxTime=15
EOF
echo "Name=gpu File=/dev/nvidia0" >/etc/slurm/gres.conf
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\nConstrainDevices=yes\n' >/etc/slurm/cgroup.conf
cat >/etc/slurm/purr.conf <<'EOF'
GpuMeter=/root/meter
PrivateTmp=yes
GpuScrub=main Program=/root/erase Verify=/root/readback TimeoutSeconds=5
EOF
cat > /root/meter <<'EOF'
#!/bin/sh
if [ "$1" = --describe ]; then echo 'gpu /dev/nvidia0 memory 5000'; exit 0; fi
while :; do echo end; sleep 1; done
EOF
cat > /root/erase <<'EOF'
#!/bin/bash
set -eu
[[ $EUID == 0 && $# == 13 && $1 == erase && $3 == n1 && ${10} == /dev/nvidia0 ]]
[[ ${11} == 1:7 && ${12} == GPU-TEST && ${13} == 4096 ]]
echo "$*" >> /root/trace
chown root:root /run/card/memory
chmod 600 /run/card/memory
if [[ -e /root/pause-$2 ]]; then
    echo "$$" > /root/paused
    while [[ -e /root/pause-$2 ]]; do sleep .04; done
fi
if [[ ! -e /root/dirty-$2 ]]; then cp /run/card/zero /run/card/memory; fi
echo "$*"
EOF
cat > /root/readback <<'EOF'
#!/bin/bash
set -eu
[[ $EUID == 0 && $# == 13 && $3 == n1 && ${10} == /dev/nvidia0 && ${11} == 1:7 ]]
[[ $4 == "$(cat /etc/machine-id)" && $8 =~ ^[0-9a-f]{32}$ && $9 =~ ^[0-9a-f]{32}$ ]]
echo "$*" >> /root/trace
if [[ $1 == identify ]]; then
    serial=GPU-TEST
    [[ ! -e /root/replaced ]] || serial=GPU-OTHER
    echo "$* $serial 4096 whole 0 0"
    exit 0
fi
[[ $1 == verify && ${12} == GPU-TEST && ${13} == 4096 ]]
if [[ -e /root/stale-$2 ]]; then cat /root/previous; exit 0; fi
if ! cmp -s /run/card/memory /run/card/zero; then echo "$* 4096 1 0 0"; exit 0; fi
if [[ $2 == enter ]]; then chown "$7" /run/card/memory; fi
echo "$* 4096 0 0 0" | tee /root/previous
EOF
chmod 700 /root/{meter,erase,readback}
cat > /usr/local/bin/sandbox-gpu <<'EOF'
#!/bin/bash
set -eu
IFS= read -r value
[[ $CUDA_VISIBLE_DEVICES == 0 && $(stat -c %u /run/card/memory) == "$UID" ]]
group=$(cut -d: -f3 /proc/self/cgroup)
[[ $group == */job_"$SLURM_JOB_ID"/step_0 ]]
[[ $(cat "/sys/fs/cgroup${group%/*}/memory.max") == $((128 * 1024 * 1024)) ]]
head -c 1 /dev/nvidia0 > /dev/null
cmp /run/card/zero /run/card/memory
for file in .old /tmp/.old /dev/shm/.old; do
    [[ ! -e $file ]]
    echo "$value" > "$file"
done
printf '%s' "$value" | dd conv=notrunc of=/run/card/memory status=none
printf 'ok-%s-%s\n' "$UID" "$value"
EOF
chmod 755 /usr/local/bin/sandbox-gpu
spool=/var/spool/slurmd/purr
intent=$spool/gpu-scrub-intent-v1
daemon=
stop() {
    if [[ -n $daemon ]]; then
        kill "$daemon" 2>/dev/null || true
        wait "$daemon" || true
        daemon=
    fi
}
trap stop EXIT
trap 'echo "failed at $LINENO ($BASH_COMMAND)"; tail -n 60 /root/trace /root/daemon.log; ls -la /var/spool/slurmd /run/card; find /var/spool/slurmd -name "gpu-scrub*"' ERR
idle() { sinfo -h -o %T | grep -qx idle; }
resume() {
    if sinfo -h -o %t | grep -Eq 'down|drain'; then scontrol update NodeName=n1 State=RESUME; fi
    until_true "idle after cleanup" idle
}
start() {
    purr daemon >>/root/daemon.log 2>&1 &
    daemon=$!
    until_true "controller reachable" sinfo -h
    until_true "node registered" sh -c 'sinfo -h -o %T | grep -Evq "unknown|down\\*"'
    resume
}
request() {
    printf '%s\n' "$2" | as "$1" purr pool --sandbox --slots=1 --partition main \
        --mem=128M --gpus=1 --startup=30s --timeout=12s -- sandbox-gpu
}
clean() {
    [[ ! -e $intent && -s $spool/gpu-scrub-receipt-v1 && $(stat -c %u /run/card/memory) == 0 ]] || return 1
    cmp /run/card/memory /run/card/zero
}
start
scontrol show config | grep 'GpuScrub.*main.*Node=n1'
for user in alice bob; do
    answer=$(request "$user" sample)
    echo "$answer"
    grep -q "ok-$(id -u "$user")-sample" <<<"$answer"
    clean
done
[[ $(awk '$1=="verify" && $2=="leave" {print $7}' /root/trace | sort -u | wc -l) == 2 ]]
[[ $(awk '$1=="verify" && $2=="leave" {print $8}' /root/trace | sort -u | wc -l) == 2 ]]
# Loss of the enrollment while the daemon is still up must not bless a
# replacement card, even if the last receipt also becomes unavailable.
before=$(wc -l < /root/trace)
mv "$spool/gpu-scrub-binding-v1" /root/live-binding
mv "$spool/gpu-scrub-receipt-v1" /root/live-receipt
touch /root/replaced
if as bob srun --immediate=5 --gpus=1 touch escaped; then exit 1; fi
[[ ! -e /home/bob/escaped && ! -e $spool/gpu-scrub-binding-v1 ]]
[[ $(wc -l < /root/trace) == "$before" ]]
mv /root/live-binding "$spool/gpu-scrub-binding-v1"
mv /root/live-receipt "$spool/gpu-scrub-receipt-v1"
rm /root/replaced
resume
# A command that already produced a side effect must never be classified
# as a failed launch. Require its terminal state before and after recovery.
touch /root/dirty-leave
batch=$(as alice sbatch --parsable --gpus=1 --mem=128M --no-requeue \
    --wrap='echo once >> runs; echo dirty > /run/card/memory')
until_true "cleanup failure ends the original attempt" over "$batch"
[[ $(state "$batch") == NODE_FAIL && $(cat /home/alice/runs) == once && -s $intent ]]
stop
rm /root/dirty-leave
start
clean
[[ $(state "$batch") == NODE_FAIL && $(cat /home/alice/runs) == once ]]
# A supervisor lost during live access leaves a real, populated cgroup.
job=$(as alice sbatch --parsable --gpus=1 --mem=128M --no-requeue \
    --wrap='echo dirty > /run/card/memory; touch held; exec sleep 60')
until_true "owner is live" test -e /home/alice/held
[[ -s $intent ]]
kill -KILL "$(awk '$1=="pid"{print $2}' "$spool/job$job.0/shepherd")"
until_true "recovery completed" over "$job"
until_true "lost owner scrubbed" clean
grep -Eq "^verify recover n1 [^ ]+ $job 0 1001 " /root/trace
resume
# False acknowledgments and nonzero readback both quarantine the device.
for fault in dirty stale; do
    touch "/root/$fault-leave"
    if request alice failed >/root/failed 2>&1; then exit 1; fi
    cat /root/failed
    grep -q '"event":"failed"' /root/failed
    if grep -q 'ok-1001-failed' /root/failed; then exit 1; fi
    [[ -s $intent ]]
    if as bob srun --immediate=1 --gpus=1 touch escaped; then exit 1; fi
    [[ ! -e /home/bob/escaped ]]
    # An administrative RESUME cannot bypass the local interlock.
    before=$(wc -l < /root/trace)
    resume
    if as bob srun --immediate=5 --gpus=1 touch escaped; then exit 1; fi
    [[ -s $intent && ! -e /home/bob/escaped && $(wc -l < /root/trace) == "$before" ]]
    stop
    rm "/root/$fault-leave"
    start
    clean
    [[ $(request bob clean) == *ok-1002-clean* ]]
done
# Interrupt erasure while the controller and node are both offline.
touch /root/pause-leave
job=$(as alice sbatch --parsable --gpus=1 --mem=128M --no-requeue --wrap='echo interrupted > /run/card/memory')
until_true "driver reached the erase phase" has /root/paused
[[ -s $intent ]]
pid=$(awk '$1=="pid"{print $2}' "$spool/job$job.0/shepherd")
stop
kill -KILL "$pid"
# A restarted daemon may find a driver from the old transaction. The
# second owner must stay blocked while that driver still holds stdin.
before=$(wc -l < /root/trace)
purr daemon >>/root/daemon.log 2>&1 &
daemon=$!
until_true "stale helper fenced" grep -q "earlier owner or driver still active" /root/daemon.log
[[ -s $intent && $(wc -l < /root/trace) == "$before" ]]
stop
rm /root/pause-leave
until_true "old helper no longer holds the operation lock" flock -n "$spool/gpu-scrub-action-lock" true
start
until_true "lost supervisor recovered" over "$job"
until_true "interrupted transaction scrubbed" clean
grep -Eq "^verify recover n1 [^ ]+ $job 0 1001 " /root/trace
resume
[[ $(request bob fresh) == *ok-1002-fresh* ]]
clean
stop
# A copied spool on another machine cannot authorize an erase or job.
cp /etc/machine-id /root/machine-id
printf '%032d\n' 42 >/etc/machine-id
before=$(wc -l < /root/trace)
if timeout 3 purr daemon >/root/foreign.log 2>&1; then exit 1; fi
grep -q 'host identity changed' /root/foreign.log
[[ $(wc -l < /root/trace) == "$before" ]]
cp /root/machine-id /etc/machine-id
mv "$spool/gpu-scrub-binding-v1" /root/binding
if timeout 3 purr daemon >/root/missing.log 2>&1; then exit 1; fi
grep -q 'missing GPU enrollment record' /root/missing.log
[[ $(wc -l < /root/trace) == "$before" ]]
mv /root/binding "$spool/gpu-scrub-binding-v1"
cp "$spool/gpu-scrub-binding-v1" /root/binding
printf x >> "$spool/gpu-scrub-binding-v1"
if timeout 3 purr daemon >/root/corrupt.log 2>&1; then exit 1; fi
grep -q 'damaged cleanup record' /root/corrupt.log
[[ $(wc -l < /root/trace) == "$before" ]]
cp /root/binding "$spool/gpu-scrub-binding-v1"
start
# Reject a stale entry readback before running any untrusted command.
touch /root/stale-enter
if as bob srun --gpus=1 --immediate=5 touch escaped; then exit 1; fi
[[ -s $intent && ! -e /home/bob/escaped ]]
stop
rm /root/stale-enter
start
clean
# The configured path and major/minor are unchanged. A different physical
# UUID at that same path cannot receive an erase command.
before=$(grep -c '^erase ' /root/trace)
touch /root/replaced
if as bob srun --gpus=1 --immediate=5 touch escaped; then exit 1; fi
[[ ! -e /home/bob/escaped && $(grep -c '^erase ' /root/trace) == "$before" ]]
echo 'GPU clearance, rootless owners, dirty and stale readbacks, lost supervisor, interrupted erasure and replacement identity passed'
