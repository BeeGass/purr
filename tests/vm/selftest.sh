#!/usr/bin/env bash
# Self-test of the test VM.
#
#   tests/vm/selftest.sh    from the host: runs every check through run.sh
#
# run.sh starts this same file inside the guest (where PURR_VM=1) to check
# the environment from within.
set -euo pipefail

failures=0
log=$(mktemp)
pass() { printf 'ok    %s\n' "$*"; }
fail() {
    printf 'FAIL  %s\n' "$*"
    failures=$((failures + 1))
}
# check DESCRIPTION COMMAND...: passes if the command succeeds.
check() {
    local what=$1
    shift
    if "$@" >"$log" 2>&1; then
        pass "$what"
    else
        fail "$what"
        sed 's/^/        /' "$log"
    fi
}
refused() { ! "$@"; }

# ---------------------------------------------------------------- in the guest

cg=/sys/fs/cgroup

# in_cgroup DIR COMMAND...: run the command as a member of that cgroup.
in_cgroup() {
    # shellcheck disable=SC2016 # expanded by the inner shell
    bash -c 'echo $$ >"$0/cgroup.procs" && exec "$@"' "$@"
}
field() { awk -v key="$2" '$1 == key { print $2 }' "$1"; }
fstype_is() { [[ $(findmnt -no FSTYPE "$1" | tail -n 1) == "$2" ]]; }

check_system() {
    local spec
    printf '      guest: %s, kernel %s, %s CPUs, up %ss\n' \
        "$(getconf GNU_LIBC_VERSION)" "$(uname -r)" "$(nproc)" "$(cut -d' ' -f1 /proc/uptime)"
    check "running as root" test "$(id -u)" = 0
    for spec in /proc:proc /sys:sysfs /dev:devtmpfs /dev/pts:devpts /tmp:tmpfs /run:tmpfs \
        /sys/fs/cgroup:cgroup2; do
        check "${spec%:*} is ${spec#*:}" fstype_is "${spec%:*}" "${spec#*:}"
    done
    check "pseudo-terminals work" script -qec true /dev/null
    check "loopback is up" ping -c 1 -W 2 127.0.0.1
    if [[ -x /in/host-bash ]]; then
        check "bash binary copied from the host runs" /in/host-bash -c true
    fi
    if [[ -x /in/host-rust ]]; then
        check "binary built by rustc on the host runs" /in/host-rust
    fi
    check "/in is read-only" refused touch /in/should-not-exist
    check "/out is writable" sh -c 'echo "written by the guest self-test" >/out/selftest.txt'
}

check_controllers() {
    local controller
    for controller in cpuset cpu memory pids io; do
        check "cgroup controller $controller is available" grep -qw "$controller" "$cg/cgroup.controllers"
    done
    check "all five can be enabled for children" \
        sh -c "echo '+cpuset +cpu +memory +pids +io' >$cg/cgroup.subtree_control"
}

check_memory() {
    local dir=$cg/t-memory before after rc=0
    mkdir "$dir"
    echo 64M >"$dir/memory.max"
    echo 0 >"$dir/memory.swap.max"
    check "16 MiB fits under memory.max=64M" in_cgroup "$dir" purr-probe hog 16
    before=$(field "$dir/memory.events" oom_kill)
    in_cgroup "$dir" purr-probe hog 256 2>/dev/null || rc=$?
    after=$(field "$dir/memory.events" oom_kill)
    check "256 MiB under memory.max=64M is killed (status $rc)" test "$rc" = 137
    check "memory.events oom_kill increased ($before -> $after)" test "$after" -gt "$before"
}

check_cpuset() {
    local dir=$cg/t-cpuset want=0 effective allowed
    (($(nproc) >= 3)) && want=1-2
    mkdir "$dir"
    echo "$want" >"$dir/cpuset.cpus"
    effective=$(<"$dir/cpuset.cpus.effective")
    check "cpuset.cpus=$want gives cpuset.cpus.effective=$effective" test "$effective" = "$want"
    allowed=$(in_cgroup "$dir" grep Cpus_allowed_list /proc/self/status | awk '{ print $2 }')
    check "a member process is confined to CPUs $allowed" test "$allowed" = "$want"
    check "cpuset.mems.effective is set" grep -q . "$dir/cpuset.mems.effective"
}

check_cpu_pids_io() {
    local dir started hits disk throttled
    dir=$cg/t-cpu
    mkdir "$dir"
    echo "20000 100000" >"$dir/cpu.max"
    in_cgroup "$dir" timeout 1 sh -c 'while :; do :; done' || true
    throttled=$(field "$dir/cpu.stat" nr_throttled)
    check "cpu.max throttles a busy loop (nr_throttled=$throttled)" test "$throttled" -gt 0

    dir=$cg/t-pids
    mkdir "$dir"
    echo 5 >"$dir/pids.max"
    started=$(in_cgroup "$dir" purr-probe fork 20)
    hits=$(field "$dir/pids.events" max)
    check "pids.max=5 allows 4 children of 20 (got $started)" test "$started" = 4
    check "pids.events max increased ($hits)" test "$hits" -gt 0

    dir=$cg/t-io
    mkdir "$dir"
    disk=$(</sys/block/vda/dev)
    echo "$disk wbps=1048576" >"$dir/io.max"
    check "io.max is accepted for the root disk ($disk)" grep -q "^$disk .*wbps=1048576" "$dir/io.max"
}

check_device_filter() {
    local dir=$cg/t-device
    mkdir "$dir"
    check "attach a BPF_PROG_TYPE_CGROUP_DEVICE program" purr-probe deny-chardev "$dir" 1 5
    check "denied device cannot be opened inside (/dev/zero)" refused in_cgroup "$dir" head -c 1 /dev/zero
    check "denied device cannot be mknod'ed inside" refused in_cgroup "$dir" mknod /tmp/zero c 1 5
    check "other devices still open inside (/dev/urandom)" in_cgroup "$dir" head -c 1 /dev/urandom
    check "denied device still opens outside" head -c 1 /dev/zero
}

check_users() {
    local spec user uid
    for spec in alice:1001 bob:1002 carol:1003; do
        user=${spec%:*} uid=${spec#*:}
        check "user $user has uid $uid and a home" \
            sh -c "test \$(id -u $user) = $uid && test -d /home/$user"
    done
    # shellcheck disable=SC2016 # expanded by the inner shell
    check "a process started as alice has uid 1001" \
        sh -c 'test "$(runuser -u alice -- id -u)" = 1001'
    # shellcheck disable=SC2016 # expanded by the inner shell
    check "a process started via setpriv has uid 1002" \
        sh -c 'test "$(setpriv --reuid=1002 --regid=1002 --init-groups id -u)" = 1002'
    check "alice can write her home" runuser -u alice -- touch /home/alice/selftest
    check "alice cannot write /root" refused runuser -u alice -- touch /root/selftest
}

make_nodes() {
    ip netns add n1 && ip netns add n2 &&
        ip link add v1 netns n1 type veth peer name v2 netns n2 &&
        ip -n n1 addr add 10.99.0.1/24 dev v1 && ip -n n2 addr add 10.99.0.2/24 dev v2 &&
        ip -n n1 link set lo up && ip -n n2 link set lo up &&
        ip -n n1 link set v1 up && ip -n n2 link set v2 up
}
ping_peer() { ip netns exec n1 ping -c 2 -i 0.2 -W 1 10.99.0.2; }

check_network() {
    local rtt
    check "two network namespaces joined by a veth pair" make_nodes
    check "ping from one to the other" ping_peer
    check "netem can add latency" ip netns exec n1 tc qdisc add dev v1 root netem delay 40ms
    rtt=$(ping_peer | awk -F/ '/^rtt/ { print int($5) }')
    check "round trip is now ${rtt} ms" test "${rtt:-0}" -ge 40
    check "nftables can partition the pair" ip netns exec n2 nft \
        'add table inet cut; add chain inet cut in { type filter hook input priority 0; }; add rule inet cut in ip saddr 10.99.0.1 drop'
    check "ping fails while partitioned" refused ping_peer
    check "the partition heals" ip netns exec n2 nft delete table inet cut
    check "ping works again" ping_peer
    check "the other bundled modules load" modprobe -a dummy bridge br_netfilter macvlan vxlan \
        sch_tbf sch_htb nft_compat nft_chain_nat nft_ct nft_limit nft_log nft_masq nft_nat \
        nft_reject_inet overlay
}

guest_checks() {
    check_system
    check_controllers
    check_memory
    check_cpuset
    check_cpu_pids_io
    check_device_filter
    check_users
    check_network
    echo "guest checks: $failures failure(s)"
}

# ----------------------------------------------------------------- on the host

# run ARGS...: run.sh with output captured; sets rc and elapsed.
run() {
    local start=$EPOCHREALTIME
    rc=0
    "$here/run.sh" --out "$tmp/out" "$@" >"$tmp/stdout" 2>"$tmp/stderr" || rc=$?
    elapsed=$(awk -v a="$start" -v b="$EPOCHREALTIME" 'BEGIN { printf "%.1f", b - a }')
}
# expect STATUS DESCRIPTION: judge the last run.
expect() {
    if ((rc == $1)); then
        pass "$2 (status $rc, ${elapsed}s)"
    else
        fail "$2: expected status $1, got $rc (${elapsed}s)"
        sed 's/^/        /' "$tmp/stderr" | tail -n 40
    fi
}

host_checks() {
    here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/vm-selftest.XXXXXX")
    trap 'rm -rf -- "$tmp" "$log"' EXIT
    chmod 755 "$tmp"
    mkdir "$tmp/in" "$tmp/out"

    cp -- "$here/selftest.sh" "$tmp/in/"
    cp -- "$(command -v bash)" "$tmp/in/host-bash"
    # A binary linked against this host's glibc, as the code under test will be.
    if command -v rustc >/dev/null &&
        ! echo 'fn main() { println!("built on the host"); }' |
            (cd "$tmp" && rustc -o in/host-rust -); then
        fail "rustc could not build the probe binary on the host"
    fi

    echo 'true' >"$tmp/in/true.sh"
    cat >"$tmp/in/exit7.sh" <<'EOF'
echo "to stdout"
echo "to stderr" >/dev/stderr
exit 7
EOF
    cat >"$tmp/in/hang.sh" <<'EOF'
echo "written before the hang" >/out/partial.txt
echo hanging
sleep 1000
EOF
    echo 'echo c >/proc/sysrq-trigger; sleep 5' >"$tmp/in/panic.sh"
    echo 'echo o >/proc/sysrq-trigger; sleep 5' >"$tmp/in/poweroff.sh"
    echo 'sleep 1000 & echo left a child behind' >"$tmp/in/leftover.sh"
    echo 'seq 1 500000' >"$tmp/in/flood.sh"
    echo 'echo first; sleep 3; echo second' >"$tmp/in/stream.sh"
    cat >"$tmp/in/unprivileged.sh" <<'EOF'
runuser -u alice -- bash -c 'echo from-alice >/dev/stdout; echo from-alice >/dev/stderr'
EOF

    echo "== checks inside the guest"
    local start=$EPOCHREALTIME
    rc=0
    "$here/run.sh" --out "$tmp/out" "$tmp/in" selftest.sh || rc=$?
    elapsed=$(awk -v a="$start" -v b="$EPOCHREALTIME" 'BEGIN { printf "%.1f", b - a }')
    : >"$tmp/stderr"
    echo "== checks of run.sh"
    expect 0 "guest checks pass"
    check "a file written to /out reaches the host" grep -q 'guest self-test' "$tmp/out/selftest.txt"
    check "output files belong to the calling user" test -O "$tmp/out/selftest.txt"

    run "$tmp/in" true.sh
    expect 0 "empty script: whole run including container and boot"
    run "$tmp/in" exit7.sh
    expect 7 "script exit status 7 is run.sh's status"
    check "stdout is relayed" grep -qx 'to stdout' "$tmp/stdout"
    check "stderr is relayed separately" grep -qx 'to stderr' "$tmp/stderr"
    run "$tmp/in" unprivileged.sh
    expect 0 "an unprivileged user can reopen /dev/stdout and /dev/stderr"
    check "its stdout arrived" grep -qx from-alice "$tmp/stdout"
    check "its stderr arrived" grep -qx from-alice "$tmp/stderr"
    "$here/run.sh" --out "$tmp/out" "$tmp/in" stream.sh |
        while IFS= read -r line; do echo "$EPOCHREALTIME $line"; done >"$tmp/stamped" || true
    gap=$(awk 'NR == 1 { a = $1 } NR == 2 { printf "%d", ($1 - a) * 1000 }' "$tmp/stamped")
    check "output streams while the script runs (lines ${gap:-0} ms apart)" test "${gap:-0}" -ge 2000
    run --timeout 15 "$tmp/in" hang.sh
    expect 124 "hanging guest is a failure"
    check "output printed before the hang was relayed" grep -qx hanging "$tmp/stdout"
    check "file written before the hang was kept" grep -q 'before the hang' "$tmp/out/partial.txt"
    run --timeout 60 "$tmp/in" panic.sh
    expect 125 "guest kernel panic is a failure"
    run --timeout 60 "$tmp/in" poweroff.sh
    expect 125 "guest powering off mid-script is a failure"
    run --timeout 60 "$tmp/in" leftover.sh
    expect 0 "a process left running does not stall the run"
    run "$tmp/in" flood.sh
    expect 0 "large output"
    check "all 500000 lines arrived" test "$(wc -l <"$tmp/stdout")" = 500000

    echo "selftest: $failures failure(s)"
}

if [[ ${PURR_VM:-} == 1 ]]; then
    guest_checks
else
    host_checks
fi
((failures == 0))
