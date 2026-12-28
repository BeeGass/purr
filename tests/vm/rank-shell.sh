#!/usr/bin/env bash
# Test only the private guest and its own controlled job.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -f /in/purr && -d /out ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
install -m 755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
mkdir -p /etc/slurm
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=rank
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=10
EOF
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
printf 'PrivateTmp=yes\n' >/etc/slurm/purr.conf
purr daemon >/tmp/rank-daemon.log 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
trap 'echo "failed on line $LINENO"; cat /tmp/rank-daemon.log >&2' ERR
until_true "the test node is idle" sh -c 'sinfo -h -o %T | grep -qx idle' || {
    cat /tmp/rank-daemon.log
    exit 1
}
work=/home/alice
cat > "$work/probe" <<'EOF'
#!/bin/bash
set -eu
rank=$SLURM_PROCID
echo "private-$rank" >/tmp/rank-"$rank"
echo "$$|$(id -u)|$(readlink /proc/self/ns/mnt)|$(grep Cpus_allowed_list /proc/self/status)|$(cat /proc/self/cgroup)" > "$HOME/rank-$rank"
while [[ ! -e $HOME/exit-$rank ]]; do sleep 0.05; done
EOF
chmod 755 "$work/probe"
job=$(as alice sbatch --parsable -n2 --mem=128M -o rank.out --wrap='srun -n2 --cpu-bind=threads ./probe')
until_true "both supervised tasks started" has "$work/rank-1" || { cat "$work/rank.out" /tmp/rank-daemon.log; exit 1; }
[[ ! -e /tmp/rank-1 ]]
original=$(cat "$work/rank-1")
cat > "$work/look" <<'EOF'
#!/bin/bash
set -eu
[[ $PURR_TARGET_RANK == 1 && $PURR_TARGET_STEP == 0 && $PURR_TARGET_ATTEMPT == 0 ]]
[[ $(cat /tmp/rank-1) == private-1 ]]
echo "$PURR_TARGET_PID|$(id -u)|$(readlink /proc/self/ns/mnt)|$(grep Cpus_allowed_list /proc/self/status)|$(cat /proc/self/cgroup)"
EOF
chmod 755 "$work/look"
received=$(as alice purr shell --rank 1 --step 0 "$job" -- ./look)
echo "target $original"
echo "shell  $received"
[[ $received == "$original"/shell_* ]]
[[ ! -e /sys/fs/cgroup${received##*::} ]]
debugged=$(as alice sdebug "$job" --rank 1 --step 0 -- ./look)
[[ $debugged == "$original"/shell_* ]]
[[ ! -e /sys/fs/cgroup${debugged##*::} ]]
exact=$(as alice sdebug "$job" --exact --rank 1 --step 0 -- ./look)
echo "exact  $exact"
[[ $exact == "$original" ]]
as alice script -qec "sdebug $job --exact --rank 1 -- /bin/sh -c 'test -t 0 && test -t 1 && echo debug-tty'" \
    /dev/null | grep -q debug-tty
if as bob sdebug "$job" --exact --rank 1 -- true; then exit 1; fi
if sdebug "$job" --exact --rank 1 -- true; then exit 1; fi
rc=0
# Wait for setsid to take effect before the shell exits.
cat > "$work/escape-session" <<'EOF'
#!/bin/sh
trap '' TERM
echo $$ > detached
exec sleep 60
EOF
chmod 755 "$work/escape-session"
as alice sdebug "$job" --exact --rank 1 -- sh -c \
    'setsid ./escape-session </dev/null >/dev/null 2>&1 & until test -s detached; do sleep .02; done; exit 7' || rc=$?
[[ $rc == 7 ]]
until_true "debug orphan reaped" test ! -e "/proc/$(cat "$work/detached")"
as alice sdebug "$job" --exact --rank 1 -- sh -c 'echo $$ > exact-child; exec sleep 60' &
exact_client=$!
until_true "exact shell started" has "$work/exact-child"
[[ $(as alice purr sdebug "$job" --step 0 -- printenv PURR_TARGET_RANK) == 0 ]]
if as bob sdebug "$job" --rank 1 -- true; then exit 1; fi
[[ -d /sys/fs/cgroup${original##*::} ]]
if as bob purr shell --rank 1 "$job" -- true; then exit 1; fi
if purr shell --rank 1 "$job" -- true; then exit 1; fi
# One existing stacks request covers both supervised ranks in the private VM.
as alice purr stacks --json "$job" > /tmp/stacks.json
for rank in 0 1; do grep -Eq "\"rank\":[[:space:]]*$rank([,[:space:]]|$)" /tmp/stacks.json; done
# A new shell is stopped when its target finishes. The sibling remains live.
as alice purr shell --rank 1 "$job" -- sh -c 'echo $$ > child; exec sleep 60' &
client=$!
until_true "the shell opened" has "$work/child"
child=$(cat "$work/child")
as alice touch exit-1
until_true "the shell process was collected" test ! -e "/proc/$child"
until_true "exact shell was collected" test ! -e "/proc/$(cat "$work/exact-child")"
if wait "$exact_client"; then exit 1; fi
if wait "$client"; then exit 1; fi
[[ $(state "$job") == RUNNING ]]
as alice purr shell --step 0 --rank 0 "$job" true
as alice sdebug --exact --step 0 --rank 0 "$job" true
as alice touch exit-0
until_true "the parent job finished" over "$job"
[[ $(state "$job") == COMPLETED ]]
[[ ! -e /sys/fs/cgroup${original##*::} ]]
# A throwaway overlay is the live job view. A change there must be visible
# to the shell and never appear in the user's underlying working directory.
overlay=$(as alice sbatch --parsable --throwaway --mem=128M -o /dev/null \
    --wrap='echo overlay > only-here; until [ -e from-shell ]; do sleep 0.05; done')
until_true "the overlay appeared in a rank shell" as alice purr shell --rank=0 --step=batch "$overlay" test -f only-here
[[ $(as alice purr shell --rank=0 --step=batch "$overlay" cat only-here) == overlay ]]
[[ ! -e $work/only-here ]]
[[ $(as alice sdebug --exact --step=batch "$overlay" cat only-here) == overlay ]]
as alice purr shell --rank=0 --step=batch "$overlay" touch from-shell
until_true "the original job saw the shell write" over "$overlay"
[[ $(state "$overlay") == COMPLETED && ! -e $work/from-shell ]]

# A real unprivileged container. The supervised leader execs unshare
# without a fork and keeps its host IDs. There is no procfs inside it.
root=$work/root
install -d "$root"/{bin,work,elsewhere}
chown alice:alice "$root"/{work,elsewhere}
for program in /bin/bash /bin/sleep; do
    cp -L "$program" "$root/bin/"
    while read -r library; do
        [[ -n $library ]] && cp -L --parents "$library" "$root"
    done < <(ldd "$program" | awk '{ for (i=1;i<=NF;i++) if ($i ~ /^\//) print $i }')
done
echo 'container file' > "$root/in-container"
cat > "$root/leader" <<'EOF'
cd /work || exit 2
umask 027
ulimit -Sn 48
ulimit -Hn 64
echo "$$" > leader
until [[ -e /work/done ]]; do
    if [[ -e /work/change ]]; then cd /elsewhere || exit 3; fi
    /bin/sleep 0.05
done
EOF
# HOME must come from the batch user.
# shellcheck disable=SC2016
container=$(as alice sbatch --parsable --mem=128M -o container.out \
    --wrap='exec unshare --map-current-user --mount --net --ipc --uts --cgroup --root "$HOME/root" -- /bin/bash /leader')
until_true "the rootless rank started" has "$root/work/leader" || { cat "$work/container.out"; exit 1; }
leader=$(cat "$root/work/leader")
snapshot() {
    local proc=/proc/$1 ns
    for ns in mnt user ipc net uts pid cgroup time; do readlink "$proc/ns/$ns"; done
    stat -Lc 'root or cwd %d:%i' "$proc"/{root,cwd}
    grep -E '^(Umask|Uid|Gid|Groups|Cap(Inh|Prm|Eff|Amb)|Cpus_allowed_list|Mems_allowed_list):' "$proc/status"
    grep '^Max open files' "$proc/limits"
    cat "$proc/cgroup"
}
[[ $(readlink "/proc/$leader/ns/user") != "$(readlink /proc/self/ns/user)" ]]
[[ $(readlink "/proc/$leader/ns/net") != "$(readlink /proc/self/ns/net)" ]]
[[ $(readlink "/proc/$leader/ns/cgroup") != "$(readlink /proc/self/ns/cgroup)" ]]
# Evaluate these assertions inside the container.
# shellcheck disable=SC2016
as alice sdebug --exact "$container" --step batch -- /bin/bash -c '
    [[ $UID == 1001 && $EUID == 1001 && $PWD == /work && ! -e /etc/passwd ]] || exit 42
    [[ $(< /in-container) == "container file" && $(< leader) == "$PURR_TARGET_PID" ]] || exit 43
    echo "$$" > debugger
    exec /bin/sleep 60' &
live=$!
until_true "an exact debugger joined the container" has "$root/work/debugger"
debugger=$(cat "$root/work/debugger")
echo "container leader $leader and debugger $debugger"
snapshot "$leader"
diff -u <(snapshot "$leader") <(snapshot "$debugger")
grep -Eq '^NoNewPrivs:[[:space:]]+1$' "/proc/$debugger/status"
touch "$root/work/change"
until_true "changing runtime invalidated the session" test ! -e "/proc/$debugger"
if wait "$live"; then exit 1; fi
[[ -e /proc/$leader ]]
# shellcheck disable=SC2016
as alice sdebug --exact "$container" -- /bin/bash -c '[[ $PWD == /elsewhere ]] && echo ok >/work/done'
until_true "the container completed" over "$container"
[[ $(state "$container") == COMPLETED ]]
# A remapped root is not an eligible debugger identity, even where its
# outside UID still equals Alice's. Never fall back to the host shell.
denied=$(as alice sbatch --parsable --mem=128M -o mapped.out \
    --wrap='exec unshare --map-root-user --mount sh -c "touch mapped; exec sleep 60"')
until_true "a remapped root task is active" test -e "$work/mapped"
if as alice sdebug "$denied" --exact -- touch escaped > /tmp/refusal 2>&1; then exit 1; fi
grep -E 'privileged task|owner-created user namespace|rank credentials' /tmp/refusal
[[ ! -e $work/escaped ]]
as alice scancel "$denied"
until_true "remapped task cancelled" over "$denied"
echo 'rank owner, child leaf, exact cgroup, live container, limits, private namespace, overlay, CPU, stacks and teardown passed'
