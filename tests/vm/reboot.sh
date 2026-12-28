#!/usr/bin/env bash
# No host or guest restart. The site program writes a receipt. Bind a
# synthetic boot ID inside the disposable guest after stopping the daemon.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /.vmctl && -f /in/purr ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
install -m755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
mkdir -p /etc/slurm
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=maintenance
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
RebootProgram=/root/record-request
HealthCheckProgram=/root/approved
ResumeTimeout=8
ReturnToService=2
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=800
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=5
EOF
cat >/root/record-request <<'EOF'
#!/bin/sh
set -eu
echo "$SLURMD_NODENAME $PURR_REBOOT_TICKET" >>/root/tickets
[ ! -f /root/refuse ]
EOF
cat >/root/approved <<'EOF'
#!/bin/sh
set -eu
if [ -n "${PURR_REBOOT_TICKET:-}" ]; then
    echo "$SLURMD_NODENAME $PURR_REBOOT_TICKET" >>/root/checks
fi
EOF
chmod 700 /root/{record-request,approved}
start() {
    purr daemon >>/root/daemon.log 2>&1 &
    daemon=$!
    until_true "daemon available" scontrol ping || { cat /root/daemon.log; exit 1; }
}
stop() { kill "$daemon"; wait "$daemon" || true; }
trap 'kill "$daemon" 2>/dev/null || true; tail -n20 /root/daemon.log' EXIT
idle() { sinfo -h -o %T | grep -qx idle; }
down() { sinfo -h -o %t | grep -q down; }
start
until_true "available node" idle
if as alice scontrol reboot ALL; then exit 1; fi
if scontrol reboot vm1,bogus; then exit 1; fi
job=$(as alice sbatch --parsable -o /dev/null --wrap 'sleep 90')
until_true "busy" running "$job"
scontrol reboot ASAP 'reason=planned test' nextstate=resume vm1
scontrol show node vm1 | grep 'Reboot=REQUESTED NextState=RESUME'
scontrol cancel_reboot vm1
[[ ! -e /root/tickets ]]
scontrol reboot ASAP ALL
as alice scancel "$job"
until_true "site command after release" test -s /root/tickets
if scontrol cancel_reboot vm1; then exit 1; fi
stop
start
until_true "daemon-only restart preserves issuance" sh -c 'scontrol show node vm1 | grep -q Reboot=ISSUED'
[[ $(wc -l </root/tickets) == 1 && ! -e /root/checks ]]
stop
cat /proc/sys/kernel/random/uuid >/root/new-generation
mount --bind /root/new-generation /proc/sys/kernel/random/boot_id
start
until_true "startup health on new generation" test -s /root/checks
until_true "verified return" idle
cmp /root/checks /root/tickets
scontrol reboot vm1
until_true "a request without new registration expires" down
[[ $(wc -l </root/tickets) == 2 ]]
stop
start
until_true "timeout stays down" down
scontrol update NodeName=vm1 State=RESUME
until_true "operator released the timeout" idle
touch /root/refuse
scontrol reboot vm1
until_true "refusal leads to a blocked node" down
[[ $(wc -l </root/tickets) == 3 ]]
echo 'operator-only reboot, cancellation, durable ticket, changed boot, health, timeout and failure passed'
