#!/usr/bin/env bash
# One machine, installed as the operations guide says, with systemd in charge of it. Runs as root
# inside the test VM, started with --systemd, with the binary and packaging/ beside it.
set -uo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

unit() { systemctl show --value -p "$1" purr; }
idle() { [[ $(sinfo -h -o %T) == idle ]]; }
limits_of() { # the limits of the job's cgroup and what its processes may use
    local group
    group=$(find /sys/fs/cgroup -type d -name "job_$1" | head -1)
    echo "$(cat "$group/memory.max") $(cat "$group/cpuset.cpus.effective")"
}

# --- installed ------------------------------------------------------------------------

install -m 755 "$here/purr" /usr/local/bin/purr
install -m 644 "$here/packaging/systemd/purr.service" /etc/systemd/system/
/usr/local/bin/purr links /usr/local/bin >/dev/null
systemctl enable --now purr 2>/dev/null || fail "the service starts" "$(systemctl status purr)"
same "the first command after the start finds the node ready, without any configuration" \
    "$(hostname)" "$(srun hostname 2>&1)"
same "the service runs" active "$(systemctl is-active purr)"
same "the system is well" running "$(systemctl is-system-running)"
same "nothing is left unenforced" "" "$(scontrol show node | sed -n 's/.*NotEnforced=//p')"

mkdir -p /etc/slurm
cat >/etc/slurm/slurm.conf <<CONF
ClusterName=one
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectType=select/cons_tres
SelectTypeParameters=CR_Core_Memory
ProctrackType=proctrack/cgroup
TaskPlugin=task/cgroup,task/affinity
KillWait=2
FirstJobId=5000
NodeName=$(hostname) CPUs=$(nproc) RealMemory=900 State=UNKNOWN
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=1:00:00 State=UP
CONF
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\nConstrainSwapSpace=yes\nConstrainDevices=yes\n' \
    >/etc/slurm/cgroup.conf
purr check >/tmp/check.out 2>&1 || fail "the configuration is accepted" "$(cat /tmp/check.out)"
systemctl restart purr
same "a restart takes the new configuration, and the id to start from" 5000 \
    "$(as alice sbatch --parsable --wrap true 2>&1)"

# --- jobs under systemd ---------------------------------------------------------------

long=$(as alice sbatch --parsable -c1 --mem=60M -o long.out --wrap 'echo begun; sleep 12; echo ended')
until_true "a job runs" has /home/alice/long.out
scope=$(systemctl list-units --plain --no-legend 'purr-*.scope' | awk '{print $1}')
like "jobs live in a scope of their own" '^purr-.*-jobs-.*\.scope$' "$scope"
limits=$(limits_of "$long")
like "with limits" '^62914560 [0-9]$' "$limits"

as alice srun -c1 --mem=60M sh -c 'echo first; sleep 5; echo last; exit 7' >/tmp/session.out 2>/dev/null &
session=$!
until_true "a session runs" grep -q first /tmp/session.out

pid=$(unit MainPID)
systemctl reload purr
same "a reload keeps the daemon" "$pid" "$(unit MainPID)"
systemctl restart purr
until_true "the node is back after a restart" sh -c "sinfo -h -o %T | grep -qx mixed"
[[ $(unit MainPID) != "$pid" ]] || fail "it was restarted"
same "limits outlast a restart" "$limits" "$(limits_of "$long")"
systemctl daemon-reload
systemctl set-property --runtime purr.service CPUWeight=200
systemctl daemon-reexec
same "and whatever systemd does to its tree" "$limits" "$(limits_of "$long")"

pid=$(unit MainPID)
systemctl kill --signal=KILL --kill-whom=main purr
until_true "systemd starts a daemon that was killed again" \
    sh -c "[ \$(systemctl show --value -p MainPID purr) -gt 0 ] && scontrol ping"
[[ $(unit MainPID) != "$pid" ]] || fail "it is a new one"
rc=0
wait "$session" || rc=$?
same "a session goes on through all that" "first last 7" "$(tr '\n' ' ' </tmp/session.out)$rc"
until_true "a new job starts" as alice srun true

systemctl stop purr
refused "after a stop nobody answers" 'contact|connect' squeue
[[ -d $(find /sys/fs/cgroup -type d -name "job_$long" | head -1) ]] || fail "jobs outlive a stop"
systemctl start purr
same "it is known after a start" RUNNING "$(state "$long")"
until_true "the job ends" over "$long"
same "well" "COMPLETED begun ended" \
    "$(state "$long") $(tr '\n' ' ' </home/alice/long.out | sed 's/ $//')"

hog=$(as alice sbatch --parsable --mem=50M -o hog.out --wrap 'head -c 300M /dev/zero | tail -c 200M | wc -c')
until_true "a greedy job ends" over "$hog"
same "for its memory" OUT_OF_MEMORY "$(state "$hog")"
same "and hurts no unit" "active active running" \
    "$(systemctl is-active purr "$scope" | tr '\n' ' ')$(systemctl is-system-running)"

# --- and removed ----------------------------------------------------------------------

last=$(as alice sbatch --parsable -o last.out --wrap 'echo begun; sleep 60')
until_true "one more job runs" has /home/alice/last.out
as alice scancel "$last"
until_true "and is cancelled" over "$last"
journal=$(journalctl -u purr -o cat --no-pager)
systemctl disable --now purr 2>/dev/null
same "the service is gone" "inactive disabled" \
    "$(systemctl is-active purr) $(systemctl is-enabled purr)"
until_true "with its scope" sh -c \
    '[ -z "$(systemctl list-units --plain --no-legend "purr-*.scope")" ]'
same "its sockets" "" "$(ls -A /run/purr 2>/dev/null)"
same "and its processes" "" "$(pgrep -a purr; pgrep -a purr-)"

echo "$passed passed, $failures failed"
if ((failures > 0)) || [[ -n ${SHOW_JOURNAL:-} ]]; then
    echo "--- the journal of the service"
    tail -60 <<<"$journal"
fi
((failures == 0))
