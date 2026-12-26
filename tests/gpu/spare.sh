#!/usr/bin/env bash
# Checks on a real NVIDIA GPU that guests compute only while owners do not, that memory is lent and
# given back, and that jobs do not sit on idle GPUs. Takes about a minute and a half and some 8 GB
# of GPU memory. The GPU should have nothing else to do meanwhile.
#
#   tests/gpu/spare.sh path/to/purr [/dev/nvidia0]
#
# It needs nvcc and a systemd user session, starts its own daemons and touches nothing else.
set -u
source "$(dirname "$(realpath "$0")")/lib.sh"

# For a look if something fails: guests stop for others that compute, too.
nvidia-smi pmon -s u -d 1 -o T > "$work/processes.out" 2>&1 &
watcher=$!
trap 'kill "$watcher" 2>/dev/null; clean' EXIT

check() { # description, then a command that has to succeed
    local what=$1; shift
    if "$@" >> "$work/checks.log" 2>&1; then echo "ok      $what"; else echo "FAILED  $what"; failed=1; fi
}

cluster idle "Partition=main IdleGpuWarn=10s IdleGpuEnd=25s"
sitting=$(submit idle main 1 sitting exec sleep 300)

cluster share $'Partition=main Lend=yes\nPartition=spare Spare=yes GraceTime=3\nLendAfter=10s'
# Computes for 12 seconds, rests for 24, and so on.
owner=$(submit share main 90 owner exec "$work/burn" 2048 12000 24000 300 owner)
check "the owner starts" wait_for 10 grep -q ready "$work/owner.out"
t0=$(time_of owner ready)
# As much as nobody holds, and later as much as is lent.
small=$(submit share spare 4 small exec "$work/burn" 1024 1000 0 300 small)
large=$(submit share spare 40 large exec "$work/burn" 4096 1000 0 300 large)
sleep 8
check "no guest starts while the owner computes" test ! -e "$work/small.out"
check "nor is anything lent" is share "$large" JobState PENDING

check "a guest starts on free shares once the owner rests" wait_for 25 grep -q ready "$work/small.out"
check "another one starts on shares that are lent" wait_for 5 grep -q ready "$work/large.out"
in_cluster share "$binary" gpus | tee "$work/gpus.out"

# The owner computes again 36 seconds after it began.
again=$((t0 + 36))
while [ "$(date +%s)" -lt $((again + 13)) ]; do sleep 0.5; done
alone=$(rate owner $((t0 + 2)) $((t0 + 10)))
beside=$(rate owner $((again + 3)) $((again + 10)))
guests=$(rate small $((again + 3)) $((again + 10)))
resting=$(rate small $((again - 5)) $((again - 1)))
echo "kernels per second: owner alone $alone, with frozen guests $beside; guest $resting, then $guests"
check "guests compute while the owner rests" awk "BEGIN { exit !($resting > 0) }"
check "guests stand still while the owner computes" awk "BEGIN { exit !($guests < 0.05 * $resting) }"
check "the owner is as fast as alone" awk "BEGIN { exit !($beside > 0.93 * $alone) }"

# Somebody who does not lend needs the rest of the card.
before=$(date +%s%N)
newcomer=$(submit share plain 6 newcomer exec "$work/burn" 512 1000 0 5 newcomer)
check "a job that does not lend starts" wait_for 10 grep -q ready "$work/newcomer.out"
echo "after $((($(date +%s%N) - before) / 1000000)) ms"
for guest in small large; do
    check "guest $guest was told to stop" grep -q "told to stop" "$work/$guest.out"
    check "guest $guest is queued again" is share "${!guest}" Restarts 1
done
in_cluster share sacct -D -X -n -P -o JobName,State,ExitCode -j "$small,$large" > "$work/sacct.out"
check "their first runs are recorded as preempted" test "$(grep -c PREEMPTED "$work/sacct.out")" = 2

check "a job that leaves its GPU idle is ended" wait_for 30 is idle "$sitting" JobState TIMEOUT
check "with a reason" is idle "$sitting" Reason InactiveLimit
check "after it was warned" grep -qi "gpu" "$work/sitting.out"

[ "$failed" = 0 ] && echo "all fine"
exit "$failed"
