#!/usr/bin/env bash
# Several machines, installed as the operations guide says: a cluster with a controller, two
# compute nodes and a login host, and a second cluster of one machine. Each is a systemd container
# with a name, an address, a firewall and a boot of its own; they share only /home. Runs as root
# inside the test VM, started with --systemd, with the binary and packaging/ beside it.
set -uo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

# --- machines -------------------------------------------------------------------------

declare -A address=([ctl]=10.9.0.10 [n1]=10.9.0.11 [n2]=10.9.0.12 [login]=10.9.0.13 [west]=10.9.0.20)
# The two ports that the guide names, each only where it says it is needed, and ssh on the
# nodes for who logs in to them.
declare -A open=([ctl]=6817 [n1]="6818,22" [n2]="6818,22" [login]="" [west]="6817,6818")
net=/m
root() { echo "$net/$1/root"; }

prepare() { # prepare HOST: a disk of its own over the common system
    local host=$1 root ports=${open[$1]}
    root=$(root "$host")
    mkdir -p "$net/$host"/{up,work,root}
    mount -t overlay "$host" "$root" \
        -o "lowerdir=/,upperdir=$net/$host/up,workdir=$net/$host/work"
    echo "$host" >"$root/etc/hostname"
    {
        echo '127.0.0.1 localhost'
        for name in "${!address[@]}"; do echo "${address[$name]} $name"; done
    } >"$root/etc/hosts"
    rm -f "$root/etc/machine-id"
    systemd-machine-id-setup --root="$root" 2>/dev/null
    printf '[Match]\nName=host0\n[Network]\nAddress=%s/24\n' "${address[$host]}" \
        >"$root/etc/systemd/network/10-host0.network"
    cat >"$root/etc/nftables.conf" <<RULES
table inet site {
    chain input {
        type filter hook input priority 0; policy drop;
        iif lo accept
        ct state established,related accept
        ${ports:+tcp dport { $ports \} ct state new accept}
    }
}
RULES
    systemctl --quiet --root="$root" enable \
        systemd-networkd systemd-networkd-wait-online nftables 2>/dev/null
}
boot() { # boot HOST: returns once it is up
    # A container that restarts ends with this status, to be begun anew.
    systemd-run --quiet --collect --unit="host-$1" --service-type=notify -p Delegate=yes \
        -p KillMode=mixed -p RestartForceExitStatus=133 -p SuccessExitStatus=133 \
        -E SYSTEMD_SECCOMP=0 \
        systemd-nspawn --quiet --keep-unit --boot --notify-ready=yes --directory="$(root "$1")" \
        --machine="$1" --network-bridge=site --capability=all --bind="$net/home:/home" \
        --resolv-conf=off --timezone=off --link-journal=no
}
on() { # on HOST USER COMMAND...
    local host=$1 user=$2 home=/home/$2 leader
    [[ $user != root ]] || home=/root
    shift 2
    leader=$(machinectl show --value -p Leader "$host") || return
    nsenter --target "$leader" --mount --uts --ipc --net --pid --cgroup -- \
        setpriv --reuid="$user" --regid="$user" --init-groups env -i --chdir="$home" \
        HOME="$home" USER="$user" LOGNAME="$user" SHELL=/bin/bash PATH="$PATH" "$@"
}
journals() { # what the daemons said on every machine
    local host
    for host in "${!address[@]}"; do
        machinectl show "$host" >/dev/null 2>&1 || continue
        echo "--- $host"
        on "$host" root journalctl --no-pager -o cat -u 'purr*' | tail -60
        on "$host" root journalctl --no-pager -o cat -t purr-adopt | tail -20
    done
}
state() { on ctl root sacct -X -n -P -j "$1" -o State | cut -d' ' -f1; }
nodes() { on "${1:-ctl}" root sinfo -h -N -o '%N %t' | sort | tr '\n' ' ' | sed 's/ $//'; }
nodes_are() { [[ $(nodes) == "$1" ]]; }
spot() { on ctl root squeue -h -j "$1" -o %N; }

mkdir -p $net
mount -t tmpfs -o size=1500M tmpfs $net
ip link add site type bridge
ip address add 10.9.0.1/24 dev site
ip link set site up

install -m 755 "$here/purr" /usr/local/bin/purr
install -m 644 "$here"/packaging/systemd/*.service /etc/systemd/system/
/usr/local/bin/purr links /usr/local/bin >/dev/null
cp -a /home $net/home
for host in "${!address[@]}"; do prepare "$host"; done

# --- a cluster ------------------------------------------------------------------------

on_disk() { chroot "$(root "$1")" "${@:2}"; }
on_disk ctl purr keygen /etc/purr/cluster.key >/dev/null
same "the key is for root alone" "root 600" \
    "$(stat -c '%U %a' "$(root ctl)/etc/purr/cluster.key")"
for host in ctl n1 n2 login; do
    root=$(root "$host")
    [[ $host == ctl ]] || install -D -m 600 "$(root ctl)/etc/purr/cluster.key" \
        "$root/etc/purr/cluster.key"
    mkdir -p "$root/etc/slurm"
    cat >"$root/etc/slurm/slurm.conf" <<CONF
ClusterName=east
SlurmctldHost=ctl
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SlurmdTimeout=8
ReturnToService=2
SelectType=select/cons_tres
SelectTypeParameters=CR_Core_Memory
ProctrackType=proctrack/cgroup
TaskPlugin=task/cgroup,task/affinity
KillWait=2
NodeName=n[1-2] CPUs=2 RealMemory=400 State=UNKNOWN
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=1:00:00 State=UP
CONF
    printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\n' >"$root/etc/slurm/cgroup.conf"
    echo 'KeyFile=/etc/purr/cluster.key' >"$root/etc/slurm/purr.conf"
done
# A controller that runs no jobs.
mkdir -p "$(root ctl)/etc/systemd/system/purr.service.d"
printf '[Service]\nExecStart=\nExecStart=/usr/local/bin/purr ctld\n' \
    >"$(root ctl)/etc/systemd/system/purr.service.d/ctld.conf"
systemctl --quiet --root="$(root ctl)" enable purr
systemctl --quiet --root="$(root n1)" enable purr-node
systemctl --quiet --root="$(root n2)" enable purr-node
systemctl --quiet --root="$(root login)" enable purr-login

# As after a power failure: all at once, and the controller last.
for host in n1 n2 login ctl; do boot "$host" || fail "$host boots"; done
until_true "both nodes have joined" nodes_are "n1 idle n2 idle" || {
    journals
    exit 1
}
same "the login host sees them" "n1 idle n2 idle" "$(nodes login)"
same "every service is well" "active active active active" "$(
    for host in ctl:purr n1:purr-node n2:purr-node login:purr-login; do
        on "${host%:*}" root systemctl is-active "${host#*:}"
    done | tr '\n' ' ' | sed 's/ $//')"
same "nothing is left unenforced" "" \
    "$(on ctl root scontrol show node | sed -n 's/.*NotEnforced=//p')"
same "the configuration is accepted everywhere" "" "$(
    for host in ctl n1 n2 login; do on "$host" root purr check >/dev/null 2>&1 || echo "$host"; done)"

same "srun reaches both nodes" "n1 n2" \
    "$(on login alice srun -N2 hostname 2>&1 | sort | tr '\n' ' ' | sed 's/ $//')"
same "streams go both ways" "$(seq 200000 | md5sum)" \
    "$(seq 200000 | on login alice srun -w n2 cat | md5sum)"
on login alice srun -w n1 sh -c 'exit 9' 2>/dev/null
same "and the status comes back" 9 $?
batch=$(on login alice sbatch --parsable -N2 -o batch.out --wrap 'srun -l hostname | sort')
until_true "a job on two nodes ends" over "$batch"
same "having used both" "COMPLETED 0: n1 1: n2" \
    "$(state "$batch") $(tr '\n' ' ' <$net/home/alice/batch.out | sed 's/ $//')"
same "an allocation is for commands on its nodes" n2 "$(on login alice salloc -Q -w n2 srun hostname 2>&1)"
refused "a user of the login host cannot read the key" "ermission" \
    on login alice cat /etc/purr/cluster.key
hog=$(on login alice sbatch --parsable -w n1 --mem=50M -o hog.out \
    --wrap 'head -c 300M /dev/zero | tail -c 200M | wc -c')
until_true "a greedy job ends" over "$hog"
same "for its memory" OUT_OF_MEMORY "$(state "$hog")"

# --- logging in with ssh --------------------------------------------------------------

# Nodes are set up as the guide says; alice has a key for herself, and every host knows the
# keys of the nodes.
for host in n1 n2; do
    root=$(root "$host")
    sed -i '/^@include common-session$/a session required pam_exec.so quiet /usr/local/bin/purr adopt action_adopt_failure=deny action_generic_failure=deny' \
        "$root/etc/pam.d/sshd"
    sed -i '/pam_systemd/d' "$root/etc/pam.d/common-session"
    echo 'account required pam_exec.so quiet /usr/local/bin/purr adopt action_adopt_failure=deny action_generic_failure=deny' \
        >>"$root/etc/pam.d/sshd"
    # As a service of the machine: a program started from outside it is in a cgroup that nothing
    # in the machine can take it from.
    on "$host" root mkdir -p /run/sshd
    on "$host" root systemd-run --quiet --unit=test-sshd /usr/sbin/sshd -D \
        -o PasswordAuthentication=no -o PerSourcePenalties=no
    until_true "sshd listens on $host" on login root bash -c "exec 3<>/dev/tcp/$host/22"
done
for host in n1 n2 login; do
    sed "s/^/n1,n2 /" /etc/ssh/ssh_host_*_key.pub >"$(root "$host")/etc/ssh/ssh_known_hosts"
done
install -d -m 700 -o alice -g alice $net/home/alice/.ssh
as alice ssh-keygen -q -t ed25519 -N '' -f $net/home/alice/.ssh/id_ed25519
install -m 600 -o alice -g alice $net/home/alice/.ssh/id_ed25519.pub \
    $net/home/alice/.ssh/authorized_keys

rc=0
on login alice ssh -o BatchMode=yes n2 true >/dev/null 2>&1 || rc=$?
same "who has no job on a node is kept out" 255 "$rc"
both=$(on login alice sbatch --parsable -N2 -c1 -o both.out --wrap \
    'sleep 4; ssh -o BatchMode=yes n2 cat /proc/self/cgroup; sleep 40')
until_true "a job on two nodes runs" running "$both"
newer=$(on login alice sbatch --parsable -w n2 -c1 -o /dev/null --wrap 'sleep 60')
until_true "and a newer one on the second" running "$newer"
PATIENCE=30 until_true "the first has logged in to the second" has $net/home/alice/both.out
like "a login from a node of a job joins that job" "job_$both/extern" "$(cat $net/home/alice/both.out)"
like "one from elsewhere joins the newest" "job_$newer/extern" \
    "$(on login alice ssh -o BatchMode=yes n2 cat /proc/self/cgroup 2>&1)"
on login alice scancel "$both" "$newer"
until_true "both are over" nodes_are "n1 idle n2 idle"

# --- daemons come and go --------------------------------------------------------------

on login alice srun -w n1 -c1 sh -c 'echo first; sleep 6; echo last; exit 7' \
    >/tmp/session.out 2>/tmp/session.err &
session=$!
until_true "a session runs" grep -q first /tmp/session.out
on n1 root systemctl restart purr-node
on login root systemctl restart purr-login
on ctl root systemctl restart purr
until_true "commands work again" on login alice squeue
rc=0
wait "$session" || rc=$?
same "a session outlives them all" "first last 7" "$(tr '\n' ' ' </tmp/session.out)$rc"
until_true "nothing is lost" nodes_are "n1 idle n2 idle"

# --- a cable is pulled ----------------------------------------------------------------

short=$(on login alice sbatch --parsable -w n1 -o short.out --wrap 'echo begun; sleep 5; echo ended')
until_true "a job runs" has $net/home/alice/short.out
ip link set vb-n1 down
sleep 3
ip link set vb-n1 up
until_true "it ends" over "$short"
same "a short loss of the network does not matter to a job" "COMPLETED begun ended" \
    "$(state "$short") $(tr '\n' ' ' <$net/home/alice/short.out | sed 's/ $//')"

count='echo "$(hostname) $SLURM_RESTART_COUNT" >> $HOME/runs; sleep 25'
stale=$(on login alice sbatch --parsable --requeue -w n1 -o /dev/null \
    --wrap 'echo "${SLURM_RESTART_COUNT:-0}" >> "$HOME/attempts"; exec sleep 300')
moved=$(on login alice sbatch --parsable --requeue -w n2 -o /dev/null --wrap "$count")
until_true "jobs run on both nodes" sh -c "[ -s $net/home/alice/runs ]"
until_true "on n1 too" running "$stale"
# The controller can show RUNNING before the task reaches exec. Remember the original
# process in the VM's PID namespace, which also sees the replacement.
until_true "the original task started" pgrep -x -f 'sleep 300'
original=$(pgrep -x -f 'sleep 300')
like "one original task" '^[0-9]+$' "$original"
ip link set vb-n1 down
PATIENCE=30 until_true "a node that is silent for long is down" nodes_are "n1 down* n2 mix"
like "its job waits again, for that node" "^PD .*n1" \
    "$(on ctl root squeue -h -j "$stale" -o '%t %r')"
same "and still runs there, where nobody can stop it" 1 "$(on n1 root pgrep -c -x -f 'sleep 300')"
ip link set vb-n1 up
until_true "it ends once the node is back" test ! -e "/proc/$original"
until_true "and is started anew" running "$stale"
until_true "the replacement reached exec" pgrep -x -f 'sleep 300'
same "only the second attempt ran after reconnection" "0 1" "$(paste -sd ' ' "$net/home/alice/attempts")"
same "once" "1 1" "$(on ctl root squeue -h -j "$stale" -o %t | grep -c R) $(pgrep -c -x -f 'sleep 300')"
on login alice scancel "$stale"

# --- machines go down -----------------------------------------------------------------

lost=$(on login alice sbatch --parsable --no-requeue -w n2 -c1 -o lost.out --wrap 'sleep 299')
until_true "another job runs on n2" running "$lost"
# RUNNING is the allocation decision. Interrupt a live task, not setup of
# its script or output files. The command also identifies this job uniquely.
until_true "the non-requeueable task reached exec" on n2 root pgrep -x -f 'sleep 299'
on n2 root systemctl reboot
until_true "the job of a machine that restarts is started again" \
    sh -c "[ \$(wc -l <$net/home/alice/runs) -eq 2 ]"
same "and knows that" "n2 n2 1" "$(tr '\n' ' ' <$net/home/alice/runs | sed 's/ *$//; s/  / /g')"
lost_state=$(state "$lost")
if [[ $lost_state != NODE_FAIL ]]; then
    on ctl root sacct -n -P -j "$lost" -o JobID,State,ExitCode,Reason,Restarts
    cat "$net/home/alice/lost.out"
fi
same "one that must not be is lost" NODE_FAIL "$lost_state"

on ctl root systemctl reboot
PATIENCE=30 until_true "the controller is back after its restart" on login alice squeue
until_true "with its nodes" nodes_are "n1 idle n2 mix"
same "and with the job, which went on" "R n2" "$(on login alice squeue -h -j "$moved" -o '%t %N')"
PATIENCE=40 until_true "until its end" over "$moved"
same "without another start" "COMPLETED 2" "$(state "$moved") $(wc -l <$net/home/alice/runs)"

machinectl terminate n1
PATIENCE=30 until_true "a machine without power is noticed" nodes_are "n1 down* n2 idle"
boot n1
until_true "and works again when it is back" nodes_are "n1 idle n2 idle"
same "all by itself" n1 "$(on login alice srun -w n1 hostname 2>&1)"

# --- a second cluster -----------------------------------------------------------------

peer=/etc/purr/peers/west.key
on ctl root purr keygen $peer >/dev/null
for host in login n1 n2 west; do
    install -D -m 600 "$(root ctl)$peer" "$(root "$host")$peer"
done
for host in ctl login n1 n2; do
    echo "PeerCluster=west Controller=west:6817 KeyFile=$peer" >>"$(root "$host")/etc/slurm/purr.conf"
done
root=$(root west)
mkdir -p "$root/etc/slurm"
sed -e 's/^ClusterName=.*/ClusterName=west/; s/^SlurmctldHost=.*/SlurmctldHost=west/' \
    -e 's/^NodeName=[^ ]*/NodeName=west/' "$(root ctl)/etc/slurm/slurm.conf" >"$root/etc/slurm/slurm.conf"
cp "$(root ctl)/etc/slurm/cgroup.conf" "$root/etc/slurm/"
echo "PeerCluster=east Controller=ctl:6817 KeyFile=$peer" >"$root/etc/slurm/purr.conf"
systemctl --quiet --root="$root" enable purr
boot west || fail "west boots"
# Keys are read when a daemon starts.
on ctl root systemctl restart purr
for host in n1 n2; do on $host root systemctl restart purr-node; done
on login root systemctl restart purr-login

same "a cluster can be asked from another" "west idle" \
    "$(on login alice sinfo -M west -h -N -o '%N %t' 2>&1 | grep -v '^CLUSTER')"
far=$(on login alice sbatch -M west --parsable -o far.out --wrap 'hostname; id -un; echo "$SLURM_CLUSTER_NAME"' 2>&1)
like "and given jobs" '^[0-9]+;west$' "$far"
until_true "which run there" has $net/home/alice/far.out
until_true "to their end" sh -c "[ \$(wc -l <$net/home/alice/far.out) -eq 3 ]"
same "as the same user" "west alice west" "$(tr '\n' ' ' <$net/home/alice/far.out | sed 's/ $//')"
same "sessions work across clusters" "west 5" \
    "$({ on login alice srun -M west sh -c 'hostname; exit 5' 2>/dev/null; echo $?; } | paste -sd ' ')"
same "in both directions" "n1 n2" \
    "$(on west alice srun -M east -N2 hostname 2>&1 | sort | tr '\n' ' ' | sed 's/ $//')"
refused "root is nobody there" "no such user" on login root sbatch -M west --wrap true
held=$(on west bob sbatch --parsable -H --wrap true)
refused "and alice is not bob" "ermission|ccess|denied" on login alice scancel -M west "$held"

echo "$passed passed, $failures failed"
if ((failures > 0)) || [[ -n ${SHOW_JOURNAL:-} ]]; then
    journals
fi
((failures == 0))
