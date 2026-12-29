#!/usr/bin/env bash
# Fresh jobs and real user boundaries inside the isolated, disposable test guest.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 ]] || { echo "requires the disposable test VM" >&2; exit 2; }
# shellcheck source=lib.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
install -m 755 "$here/purr" /usr/local/bin/purr
purr links /usr/local/bin
chmod 700 /home/alice /home/bob
mkdir -p /etc/slurm
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=pool-test
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectType=select/cons_tres
SelectTypeParameters=CR_Core_Memory
ProctrackType=proctrack/cgroup
TaskPlugin=task/cgroup,task/affinity
KillWait=1
NodeName=n1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=1:00:00 State=UP
EOF
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\nConstrainSwapSpace=yes\nConstrainDevices=yes\n' \
    >/etc/slurm/cgroup.conf
echo 'PrivateTmp=yes' >/etc/slurm/purr.conf
purr daemon >/var/log/pool-test.log 2>&1 &
until_true "the disposable node registers" sh -c 'sinfo -h -o %T | grep -qx idle' || {
    cat /var/log/pool-test.log
    exit 1
}

cat >/usr/local/bin/probe-pool <<'PROBE'
#!/bin/bash
set -eu
IFS= read -r word
for file in .pool-private /tmp/pool-private /dev/shm/pool-private; do
    if [[ -e $file ]]; then echo leaked; exit 12; fi
    printf '%s\n' "$word" >"$file"
done
if [[ $word == crash ]]; then
    (trap '' TERM; exec -a lingering-pool-test sleep 180) &
    kill -KILL "$PPID"
    exit 2
fi
printf '%s/%s/%s' "$(id -un)" "$word" "$SLURM_JOB_ID"
PROBE
chmod 755 /usr/local/bin/probe-pool

test_one() {
    local user=$1
    printf '%s\n' 'first' 'second' | as "$user" purr pool --sandbox --slots=1 -- probe-pool
}
a=$(test_one alice) || { cat /var/log/pool-test.log; exit 1; }
like "the first sandbox runs as Alice" 'alice/first/[0-9]+' "$a"
like "a second job starts clean" 'alice/second/[0-9]+' "$a"
same "different workers" 2 "$(grep -oE '"job":[0-9]+' <<<"$a" | sort -u | wc -l)"
[[ ! -e /home/alice/.pool-private && ! -e /tmp/pool-private && ! -e /dev/shm/pool-private ]] \
    && pass || fail "no host write escapes the mounts"

rc=0
crash=$(printf '%s\n' crash after | as alice purr pool --sandbox --timeout 4 -- probe-pool) || rc=$?
same "the crashed request is reported" 1 "$rc"
like "the bad process is retired" '"event":"failed"' "$crash"
like "the next same-owner request sees no state" 'alice/after/[0-9]+' "$crash"
gone() { ! pgrep -f '^lingering-pool-test ' >/dev/null; }
until_true "the failed worker leaves no descendants" gone
b=$(test_one bob)
like "the other uid gets its own process" 'bob/first/[0-9]+' "$b"
like "a second uid sees no stale data" 'bob/second/[0-9]+' "$b"
[[ ! -e /home/bob/.pool-private ]] && pass || fail "bob's overlay was shared"
until_true "all worker cgroups return their CPUs" sh -c 'sinfo -h -o %T | grep -qx idle'
echo "$passed pool checks passed, $failures failed"
((failures == 0))
