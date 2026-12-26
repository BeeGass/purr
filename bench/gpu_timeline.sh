#!/usr/bin/env bash
# What a GPU does second by second while a job holds it and computes only now and then, with a job of
# a spare partition beside it. Prints kernels per second of both, separated by tabs.
#
#   bench/gpu_timeline.sh path/to/purr [/dev/nvidia0] > bench/results/gpu.tsv
#
# It takes six and a half minutes, 12 GB of GPU memory, nvcc and a systemd user session. Nothing
# else should use the GPU meanwhile. It starts a cluster of its own and touches no other.
set -u
source "$(dirname "$(realpath "$0")")/../tests/gpu/lib.sh"
length=390

cluster share $'Partition=main Lend=yes\nPartition=spare Spare=yes GraceTime=5\nLendAfter=10s'

# The owner holds nearly the whole card for all of the time and computes for a third of it.
phase() { echo "'$work/burn' 8192 600000 1 $1 owner; sleep $2;"; }
submit share main 90 owner "$(phase 40 80) $(phase 60 100) $(phase 30 80)" > /dev/null
wait_for 20 grep -q ready "$work/owner.out" || { cat "$work/owner.out" >&2; failed=1; exit 1; }
start=$(time_of owner ready)
# The guest asks for much more than nobody holds: it lives on what the owner lends.
submit share spare 40 guest exec "$work/burn" 4096 600000 1 3600 guest > /dev/null
while [ "$(date +%s)" -le $((start + length)) ]; do sleep 1; done

awk -v start="$start" -v length_="$length" '
    $3 == "kernels" && $1 >= start && $1 < start + length_ { did[$2, $1 - start] = $4; sum[$2] += $4; if ($4 > 0) on[$2]++ }
    END {
        print "second\towner\tguest"
        for (s = 0; s < length_; s++) printf "%d\t%d\t%d\n", s, did["owner", s], did["guest", s]
        printf "the owner computed in %d of %d seconds, the guest in %d\n", on["owner"], length_, on["guest"] > "/dev/stderr"
    }' "$work/owner.out" "$work/guest.out"
