#!/usr/bin/env bash
# All identity changes and accounts belong to this private VM.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /.vmctl && -f /in/purr ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
install -m 755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
mkdir -p /etc/slurm
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=delegated
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=700
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=5
PartitionName=admin Nodes=ALL RootOnly=YES DefMemPerCPU=100 MaxTime=5
EOF
printf 'ConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
purr daemon >/tmp/delegate-log 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
until_true "ready" sh -c 'sinfo -h -o %T | grep -qx idle' || { cat /tmp/delegate-log; exit 1; }

cat >/root/job <<'EOF'
#!/bin/bash
set -eu
echo "$(/usr/bin/id -u) $(/usr/bin/id -g) $SLURM_JOB_UID $SLURM_JOB_GID $SLURM_JOB_USER $USER $LOGNAME $HOME ${PRIVATE_ROOT-unset}"
/usr/bin/id -G
EOF
export PRIVATE_ROOT=must-not-cross
cd /home/alice
if as alice scontrol write config /home/alice/no-config; then exit 1; fi
if compgen -G '/home/alice/no-config.*' >/dev/null; then exit 1; fi
saved=$(scontrol write config | sed 's/.*saved to //')
[[ $saved == /etc/slurm/slurm.conf.* && -f $saved && $(stat -c %a "$saved") == 600 ]]
purr check --config "$saved"
for account in --user=alice --uid=1001; do
    job=$(sbatch --parsable --hold --partition=admin "$account" --gid=bob --output="who-%j" /root/job)
    if as bob scontrol release "$job"; then exit 1; fi
    scontrol release "$job"
    until_true "delegated job finished" over "$job"
    [[ $(state "$job") == COMPLETED ]]
    cat "who-$job"
    [[ $(head -n1 "who-$job") == "1001 1002 1001 1002 alice alice alice /home/alice unset" ]]
    [[ $(stat -c '%u %g' "who-$job") == '1001 1002' ]]
    if tail -n1 "who-$job" | grep -Eq '(^| )0( |$)'; then exit 1; fi
done
testjob=$(sbatch --parsable --uid alice --gid 1002 -o explicit --export=PRIVATE_ROOT /root/job)
until_true "explicit environment" over "$testjob"
grep -q 'must-not-cross' explicit
for arg in --uid=root --uid=1002 --gid=root; do
    if as alice sbatch "$arg" --wrap 'touch BAD'; then exit 1; fi
done
for arg in --uid=4294967295 --gid=4294967295 --uid=unknown-tenant --gid=unknown-tenant; do
    if sbatch "$arg" --wrap 'touch BAD'; then exit 1; fi
done
if printf '#!/bin/sh\n#SBATCH --uid=alice\ntouch BAD\n' | sbatch; then exit 1; fi
if as alice sbatch --partition=admin --wrap 'touch BAD'; then exit 1; fi
[[ ! -e BAD ]]
echo 'delegated names, UID, primary and supplementary groups, ownership, isolation and denials passed'
