#!/usr/bin/env bash
# The whole system as a site would run it: the daemon as root, and users who try things on each
# other. Runs as root inside the test VM, with the binary beside it; see run-tests.sh.
#
# Also works as root in a plain container, except for what needs cgroups.
set -uo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"
log=/tmp/system.log

# --- a site ---------------------------------------------------------------------------

install -m 755 "$here/purr" /usr/local/bin/purr
purr links /usr/local/bin || exit 2
groupadd -g 2000 project && usermod -aG project alice
chmod 700 /home/alice /home/bob /home/carol
mkdir -p /etc/slurm
cpus=$(nproc)
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=vm
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectType=select/cons_tres
SelectTypeParameters=CR_Core_Memory
ProctrackType=proctrack/cgroup
TaskPlugin=task/cgroup,task/affinity
KillWait=2
NodeName=vm1 NodeHostname=$(hostname) CPUs=$cpus RealMemory=900
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=1:00:00 State=UP
EOF
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\nConstrainSwapSpace=yes\nConstrainDevices=yes\n' \
    >/etc/slurm/cgroup.conf

daemon() { purr daemon >>"$log" 2>&1 & }
daemon
until_true "the node is ready" sh -c 'sinfo -h -o %T | grep -qx idle' || {
    cat "$log"
    exit 1
}
lacking=$(scontrol show node vm1 | sed -n 's/.*NotEnforced=//p')
[[ -z $lacking ]] || echo "note: not enforced here: $lacking"
enforced() { [[ ,$lacking, != *,$1,* ]]; }

# --- jobs belong to their users -------------------------------------------------------

cat >/home/alice/who.sh <<'EOF'
#!/bin/bash
#SBATCH -J who -o who.out
id -u; id -g; id -G; umask; echo "$HOME $USER $PWD"; echo secret-of-alice
[ -w /sys/fs/cgroup/cgroup.procs ] && echo may-leave
exit 0
EOF
chown alice: /home/alice/who.sh
who=$(as alice sh -c 'umask 027; sbatch --parsable who.sh')
until_true "the job is over" over "$who"
same "a job runs as its user, with all groups" \
    "1001 1001 1001 2000 0027 /home/alice alice /home/alice secret-of-alice" \
    "$(tr '\n' ' ' </home/alice/who.out | sed 's/ $//')"
same "its output belongs to the user" "alice alice 640" "$(stat -c '%U %G %a' /home/alice/who.out)"

same "srun passes streams and status" "word 3" \
    "$(echo word | as alice srun sh -c 'cat; exit 3' | tr '\n' ' ')$(
        echo word | as alice srun sh -c 'cat; exit 3' >/dev/null; echo $?)"
same "root's jobs run as root" 0 "$(srun id -u)"

# --- and to nobody else ---------------------------------------------------------------

long=$(as alice sbatch --parsable -c1 -o long.out --wrap 'echo $$; trap "" TERM; sleep 600')
until_true "alice's job runs" running "$long"
until_true "it has said something" has /home/alice/long.out
denied='[Aa]ccess|[Pp]ermission|[Ii]nvalid user|not permitted'
like "everybody sees the queue" "^$long alice R" "$(as bob squeue -h -j "$long" -o '%i %u %t')"
refused "bob cannot cancel it" "$denied" as bob scancel "$long"
refused "nor signal it" "$denied" as bob scancel -s USR1 "$long"
for verb in hold uhold release requeue requeuehold suspend resume; do
    refused "nor $verb it" "$denied" as bob scontrol "$verb" "$long"
done
refused "nor change it" "$denied" as bob scontrol update JobId="$long" TimeLimit=1
refused "nor step into it" "$denied|[Ii]nvalid" as bob srun --jobid="$long" --overlap id
refused "nor open a shell in it" "$denied|[Ii]nvalid" as bob purr shell "$long" id
refused "nor read its script" "$denied" as bob scontrol write batch_script "$who" -
same "alice can read it" "#!/bin/bash" "$(as alice scontrol write batch_script "$who" - | head -1)"
as bob scancel -u alice >/dev/null 2>&1
as bob scancel -n who >/dev/null 2>&1
same "it still runs" RUNNING "$(state "$long")"
same "alice looks into it" "$long" "$(as alice purr shell "$long" sh -c 'echo $SLURM_JOB_ID')"

refused "bob takes no node down" "$denied" \
    as bob scontrol update NodeName=vm1 State=DOWN Reason=no
refused "nor changes partitions" "$denied" as bob scontrol update PartitionName=main State=DOWN
refused "nor reconfigures" "$denied" as bob scontrol reconfigure
refused "nor shuts down" "$denied" as bob scontrol shutdown
queued() { as bob sbatch --parsable --begin now+1hour "$@" --wrap true; }
first=$(queued) later=$(queued --nice=-1000000)
same "nor gets a better place by asking for it" \
    "$(squeue -h -j "$first" -o %Q)" "$(squeue -h -j "$later" -o %Q)"
as bob scancel "$first" "$later"
# Whoever could register a node would be sent other people's scripts.
as bob timeout 3 purr noded --name vm1 --run-dir /tmp/bob-run --spool-dir /tmp/bob-spool \
    >/tmp/bob-noded.log 2>&1
same "the node is still the real one" idle,mixed,allocated \
    "$(sinfo -h -o %T | sed 's/^\(idle\|mixed\|allocated\)$/idle,mixed,allocated/')"

# --- what lies on disk ----------------------------------------------------------------

peek() { as bob sh -c "find /var/spool/slurmctld /var/spool/slurmd /run/purr -type f \
    -readable 2>/dev/null | xargs -r grep -l secret-of-alice 2>/dev/null"; }
same "no script or environment is readable by others" "" "$(peek)"
same "nor any log or record of the controller" "" "$(as bob sh -c \
    'find /var/spool/slurmctld -type f 2>/dev/null; ls /var/spool/slurmctld/purr 2>/dev/null')"
socket=$(find /var/spool/slurmd -type s 2>/dev/null | head -1)
[[ -n $socket ]] || fail "the job has a socket"
refused "nor can they talk to a job's shepherd" "" as bob test -w "$socket"
same "nobody can write where the daemons listen" "" \
    "$(as bob sh -c 'find /run/purr -maxdepth 1 -type d -writable')"

# --- limits ---------------------------------------------------------------------------

if enforced memory; then
    hog=$(as alice sbatch --parsable --mem=50M -o hog.out \
        --wrap 'head -c 300M /dev/zero | tail -c 200M | wc -c')
    until_true "the greedy job is over" over "$hog"
    same "a job that needs more memory than it asked for ends" OUT_OF_MEMORY "$(state "$hog")"
    refused "a job cannot raise its limit" "" as alice srun --mem=50M sh -c \
        'echo max > /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max'
    refused "nor leave its cgroup" "" as alice srun sh -c \
        'echo 0 > /sys/fs/cgroup/cgroup.procs || echo 0 > /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/../../cgroup.procs'
    same "the other job was not hurt" RUNNING "$(state "$long")"
fi
if enforced cores; then
    a=$(as alice srun -c1 grep Cpus_allowed_list /proc/self/status | awk '{print $2}')
    b=$(as bob srun -c2 sh -c 'taskset -pc 0-255 $$ >/dev/null 2>&1; nproc')
    like "a job of one CPU sees one CPU" '^[0-9]+$' "$a"
    same "a job of two cannot take more" 2 "$b"
fi

# --- nothing stays behind -------------------------------------------------------------

as alice srun sh -c 'setsid nohup sleep 777 >/dev/null 2>&1 & (setsid sleep 778 &) ; exit 0'
until_true "daemons of a job end with it" sh -c '! pgrep -u alice -f "sleep 77[78]"'
as alice scancel "$long"
until_true "a job that ignores TERM ends all the same" over "$long"
same "as cancelled" CANCELLED "$(state "$long")"
until_true "none of its processes is left" sh -c '! pgrep -u alice sleep'
same "its user cancelled it" "CANCELLED by 1001" "$(sacct -X -n -P -j "$long" -o State)"
if enforced memory; then
    until_true "no cgroup of a job is left" sh -c \
        '[ -z "$(find /sys/fs/cgroup -type d -name "job*" 2>/dev/null)" ]'
fi

# --- MPI: a server beside the tasks, as their user ------------------------------------

cat >/home/alice/pmi.sh <<'EOF'
#!/bin/bash
pmi() { echo "$1" >&$PMI_FD; read -r -u $PMI_FD answer; }
pmi 'cmd=init pmi_version=1 pmi_subversion=1'
pmi "cmd=put kvsname=x key=card-$PMI_RANK value=rank$PMI_RANK"
pmi 'cmd=barrier_in'
pmi "cmd=get kvsname=x key=card-$(((PMI_RANK + 1) % PMI_SIZE))"
server=$(pgrep -P $PPID -f '^purr pmi')
echo "$PMI_RANK ${answer##*value=} $(ps -o user= -p $server)"
pmi 'cmd=finalize'
EOF
chmod 755 /home/alice/pmi.sh
chown alice: /home/alice/pmi.sh
same "MPI ranks find each other, beside a server of their own user" \
    "0 rank1 alice 1 rank0 alice" \
    "$(as alice srun -n2 --mpi=pmi2 ./pmi.sh | sort | tr '\n' ' ' | sed 's/ $//')"
if [[ $(srun --mpi=list) == *pmix* ]]; then
    same "a PMIx server's files are reached by the job's user" "served" \
        "$(as alice srun --mpi=pmix sh -c 'ls "$PMIX_SERVER_TMPDIR" >/dev/null && echo served')"
else
    echo "note: no libpmix here, so PMIx is not tried"
fi
until_true "no server is left" sh -c '! pgrep -f "^purr pmi"'

# --- the daemon dies and comes back ---------------------------------------------------

survivor=$(as alice sbatch --parsable -o survivor.out --wrap 'echo begun; sleep 3; echo ended; exit 5')
until_true "the job has begun" has /home/alice/survivor.out
as bob sbatch -H --wrap true >/dev/null
pkill -KILL -x -f 'purr daemon'
sleep 0.2
daemon
until_true "the controller is back" sinfo -h
until_true "the job is over" over "$survivor"
same "a job goes on without the daemon" "FAILED|5:0 begun ended" \
    "$(sacct -X -n -P -j "$survivor" -o State,ExitCode) $(tr '\n' ' ' </home/alice/survivor.out | sed 's/ $//')"
same "nothing that was accepted is lost" 1 "$(squeue -h -u bob -t PD | wc -l)"
same "root may do anything" 0 "$(scancel -u bob && squeue -h -u bob | wc -l)"

# --- the disk of the controller is full -----------------------------------------------

if mkdir -p /mnt/small && mount -t tmpfs -o size=2M tmpfs /mnt/small 2>/dev/null; then
    sed 's|^StateSaveLocation=.*|StateSaveLocation=/mnt/small/state|; s/^ClusterName=.*/ClusterName=small/' \
        /etc/slurm/slurm.conf >/tmp/small.conf
    small() { PURR_RUN_DIR=/run/small "$@"; }
    purr ctld --config /tmp/small.conf --run-dir /run/small >/tmp/small.log 2>&1 &
    ctld=$!
    until_true "the small controller is there" env PURR_RUN_DIR=/run/small scontrol ping
    small sbatch -H --wrap true >/dev/null || fail "it accepts a job"
    # The rest of the disk goes to somebody else.
    head -c 4M /dev/zero >/mnt/small/filler 2>/dev/null
    for ((i = 0; i < 40; i++)); do
        small timeout 1 sbatch -H --wrap "true # $(head -c 30000 /dev/urandom | base64 -w0)" \
            >/dev/null 2>&1 || break
    done
    ((i < 40)) || fail "the disk never filled up"
    before=$(small timeout 5 squeue -h | wc -l)
    small sbatch -H -J waited --wrap true >/tmp/waited 2>&1 &
    waiter=$!
    sleep 1.5
    kill -0 "$waiter" 2>/dev/null || fail "sbatch waits for space" "$(cat /tmp/waited)"
    like "the log says so" "full|space" "$(tail -5 /tmp/small.log)"
    rm /mnt/small/filler
    if wait "$waiter"; then pass; else fail "sbatch succeeds once there is space" "$(cat /tmp/waited)"; fi
    kill -KILL "$ctld"
    wait "$ctld" 2>/dev/null
    purr ctld --config /tmp/small.conf --run-dir /run/small >>/tmp/small.log 2>&1 &
    until_true "it starts again" env PURR_RUN_DIR=/run/small scontrol ping
    after=$(small squeue -h | wc -l)
    ((after > before)) || fail "nothing accepted is lost" "$before jobs before, $after after"
    same "the one that waited is there" 1 "$(small squeue -h -n waited | wc -l)"
    kill %% 2>/dev/null
else
    echo "note: no tmpfs can be mounted here, so a full disk was not tested"
fi

# --- the health check takes an unwell node out of service -----------------------------

cat >/etc/slurm/health.sh <<'EOF'
#!/bin/sh
echo "$HOSTNAME $SLURMD_NODENAME" >/tmp/health.ran
if [ -e /tmp/unwell ]; then
    scontrol update NodeName="$HOSTNAME" State=DRAIN Reason=unwell
fi
EOF
chmod 755 /etc/slurm/health.sh
printf 'HealthCheckProgram=/etc/slurm/health.sh\nHealthCheckInterval=1\n' >>/etc/slurm/slurm.conf
pkill -KILL -x -f 'purr daemon'
sleep 0.2
daemon
until_true "the health check runs once the node has joined" has /tmp/health.ran
same "it knows its node" "vm1 vm1" "$(cat /tmp/health.ran)"
touch /tmp/unwell
until_true "it drains an unwell node" sh -c 'sinfo -h -o %E | grep -qx unwell'
rm /tmp/unwell
scontrol update NodeName=vm1 State=RESUME

echo "$passed passed, $failures failed"
if ((failures > 0)); then
    echo "--- the daemon's log"
    tail -40 "$log"
fi
((failures == 0))
