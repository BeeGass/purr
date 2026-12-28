#!/usr/bin/env bash
# Logging in to a node with ssh: whoever has a job there is let in and the session is part of
# that job, whoever has none is not. A real sshd with its PAM stack and pam_systemd, set up as
# the operations guide says. Runs as root inside the test VM, started with --systemd, with the
# binary and packaging/ beside it.
set -uo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/lib.sh"

install -m 755 "$here/purr" /usr/local/bin/purr
install -m 644 "$here/packaging/systemd/purr.service" /etc/systemd/system/
/usr/local/bin/purr links /usr/local/bin >/dev/null
mkdir -p /etc/slurm
cat >/etc/slurm/slurm.conf <<CONF
ClusterName=ssh
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectType=select/cons_tres
SelectTypeParameters=CR_Core_Memory
ProctrackType=proctrack/cgroup
TaskPlugin=task/cgroup,task/affinity
KillWait=2
NodeName=$(hostname) CPUs=$(nproc) RealMemory=900 State=UNKNOWN
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=1:00:00 State=UP
CONF
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\nConstrainSwapSpace=yes\n' >/etc/slurm/cgroup.conf
systemctl enable --now purr 2>/dev/null || fail "the service starts" "$(systemctl status purr)"
idle() { [[ $(sinfo -h -o %T) == idle ]]; }
until_true "the node is ready" idle

# --- sshd, as the guide sets it up ----------------------------------------------------

session='session required pam_exec.so quiet /usr/local/bin/purr adopt action_adopt_failure=deny action_generic_failure=deny'
sed -i "/^@include common-session\$/a $session" /etc/pam.d/sshd
echo 'account required pam_exec.so quiet /usr/local/bin/purr adopt action_adopt_failure=deny action_generic_failure=deny' \
    >>/etc/pam.d/sshd
like "pam_systemd is in the stack" pam_systemd "$(cat /etc/pam.d/common-session)"
cp /etc/pam.d/common-session /tmp/common-session
sed -i '/pam_systemd/d' /etc/pam.d/common-session
mkdir -p /run/sshd
ssh-keygen -A >/dev/null
# The clients know the key of the server beforehand.
sed "s/^/localhost,$(hostname) /" /etc/ssh/ssh_host_*_key.pub >/etc/ssh/ssh_known_hosts
# Refused logins are part of the test: without this sshd would soon turn us away for them.
/usr/sbin/sshd -o UsePAM=yes -o PasswordAuthentication=no -o PerSourcePenalties=no \
    -E /tmp/sshd.log || fail "sshd starts"

for user in root alice bob; do
    home=$(getent passwd "$user" | cut -d: -f6)
    install -d -m 700 -o "$user" -g "$user" "$home/.ssh"
    as "$user" ssh-keygen -q -t ed25519 -N '' -f "$home/.ssh/id_ed25519"
    install -m 600 -o "$user" -g "$user" "$home/.ssh/id_ed25519.pub" "$home/.ssh/authorized_keys"
done
options='-o LogLevel=ERROR -o BatchMode=yes'
# shellcheck disable=SC2086 # several options
login() { local user=$1; shift; as "$user" ssh $options "$user@localhost" "$@"; }
group_of_login() { login "$1" cat /proc/self/cgroup 2>&1; }
said() { journalctl --no-pager -o cat -t purr-adopt; }
# A refused login says nothing to the client; why is in the log.
kept_out() { # kept_out DESCRIPTION USER
    local rc=0
    login "$2" true >/tmp/refused.out 2>&1 || rc=$?
    if ((rc != 0)); then pass; else fail "$1" "$(cat /tmp/refused.out)"; fi
}

# --- without a job --------------------------------------------------------------------

kept_out "who has no job is kept out" alice
like "and the log says why" "alice: you have no active jobs on this node" "$(said)"
same "root is always let in" 0 "$(login root id -u 2>&1)"

# --- with a job -----------------------------------------------------------------------

job=$(as alice sbatch --parsable -c1 --mem=100M --wrap 'sleep 60')
until_true "a job runs" running "$job"
like "the session is part of the job" "/job_$job/extern\$" "$(group_of_login alice)"
kept_out "others are still kept out" bob
limit='cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/../memory.max'
same "it has the memory of the job" 104857600 "$(login alice "$limit" 2>&1)"
same "and its core" 1 "$(login alice nproc 2>&1)"
# Her own systemd manager, once it is up, would run what it is asked outside of the job.
ask='for i in $(seq 50); do systemctl --user show-environment >/dev/null 2>&1 && break; sleep 0.1; done
    systemd-run --user --quiet --wait --pipe cat /proc/self/cgroup'
rc=0
login alice "$ask" >/tmp/escape.out 2>&1 || rc=$?
if ((rc != 0)); then pass; else fail "her own systemd offers no way out of the job" "$(cat /tmp/escape.out)"; fi
login alice 'sleep 300; echo survived' >/tmp/long.out 2>&1 &
long=$!
until_true "a session stays" pgrep -u alice -x -f 'sleep 300'
as alice scancel "$job"
rc=0
wait "$long" || rc=$?
((rc != 0)) || fail "the session ends with the job" "$(cat /tmp/long.out)"
until_true "with all that it started" sh -c "! pgrep -u alice -x -f 'sleep 300'"
kept_out "and afterwards she is kept out again" alice

# --- which of two jobs ----------------------------------------------------------------

# shellcheck disable=SC2016 # expanded by the job
first=$(as alice sbatch --parsable -c1 --mem=50M -o first.out --wrap \
    "sleep 3; ssh $options alice@localhost cat /proc/self/cgroup; sleep 60")
second=$(as alice sbatch --parsable -c1 --mem=50M --wrap 'sleep 60')
until_true "both run" running "$second"
until_true "the first has logged in" has /home/alice/first.out
like "from inside a job the session joins that job, though a newer one runs" \
    "/job_$first/extern\$" "$(cat /home/alice/first.out)"
like "from outside of any, the newest" "/job_$second/extern\$" "$(group_of_login alice)"
as alice scancel "$first"
until_true "the first is gone" over "$first"

# --- a suspended job, and a daemon that restarts --------------------------------------

scontrol suspend "$second"
kept_out "a suspended job takes nobody in" alice
like "and the log says why" "suspended" "$(said)"
scontrol resume "$second"
systemctl restart purr
until_true "commands work again" as alice squeue
like "a daemon that restarts still knows whose jobs run" "/job_$second/extern\$" \
    "$(group_of_login alice)"
systemctl stop purr
kept_out "without a daemon nobody gets in who is not root" alice
same "but root does" 0 "$(login root id -u 2>&1)"
systemctl start purr
until_true "commands work again" as alice squeue

# --- where pam_systemd stays in sshd's stack -------------------------------------------

cp /tmp/common-session /etc/pam.d/common-session
like "the session line takes the login back into the job" "/job_$second/extern\$" \
    "$(group_of_login alice)"
as alice scancel "$second"
until_true "it is gone" over "$second"

# The job ends between the account check and the session: the login does not stay.
cat >/usr/local/bin/between <<'SH'
#!/bin/sh
[ "$PAM_TYPE" = open_session ] && [ -s /tmp/end-it ] || exit 0
job=$(cat /tmp/end-it)
: >/tmp/end-it
/usr/local/bin/scancel "$job"
while [ -n "$(/usr/local/bin/squeue -h -j "$job" 2>/dev/null)" ]; do sleep 0.1; done
SH
chmod 755 /usr/local/bin/between
sed -i "\\|^$session\$|i session optional pam_exec.so quiet /usr/local/bin/between" /etc/pam.d/sshd
late=$(as alice sbatch --parsable -c1 --mem=50M --wrap 'sleep 60')
until_true "one more job runs" running "$late"
echo "$late" >/tmp/end-it
rc=0
login alice 'sleep 2; echo in' >/tmp/late.out 2>&1 || rc=$?
if ((rc != 0)) && ! grep -q '^in$' /tmp/late.out; then pass; else
    fail "a login whose job ends before its session does not stay" "$rc: $(cat /tmp/late.out)"
fi
sed -i '\|/usr/local/bin/between|d' /etc/pam.d/sshd

# --- why the session line is there ----------------------------------------------------

last=$(as alice sbatch --parsable -c1 --mem=50M --wrap 'sleep 60')
until_true "and another" running "$last"

sed -i "\\|^$session\$|d" /etc/pam.d/sshd
like "without it pam_systemd takes the session out of the job" "session-.*\\.scope" \
    "$(group_of_login alice)"

echo "$passed passed, $failures failed"
if ((failures > 0)) || [[ -n ${SHOW_JOURNAL:-} ]]; then
    said
    journalctl --no-pager -o cat -u purr | tail -40
    cat /tmp/sshd.log
fi
((failures == 0))
