# shellcheck shell=bash
# What the GPU tests share: small clusters of their own beside whatever the machine runs, and a
# program that computes on the card. Source it with the arguments BINARY [CARD].
binary=$(realpath "$1"); card=${2:-/dev/nvidia0}; here=$(dirname "$(realpath "${BASH_SOURCE[0]}")")
[ -c "$card" ] || { echo "there is no $card"; exit 1; }
nvcc=$(command -v nvcc || echo /usr/local/cuda/bin/nvcc)
work=$(mktemp -d); failed=0; units=()
# For the card that is here, or for any if this nvcc does not know it.
"$nvcc" -std=c++17 -O2 -arch=native -o "$work/burn" "$here/burn.cu" 2> /dev/null ||
    "$nvcc" -std=c++17 -O2 -o "$work/burn" "$here/burn.cu" || exit 1

clean() {
    for unit in "${units[@]}"; do
        systemctl --user kill --signal=KILL --kill-whom=all "$unit" 2>/dev/null
        systemctl --user stop "$unit" 2>/dev/null
        systemctl --user reset-failed "$unit" 2>/dev/null
    done
    # Jobs outlive their daemon, in a control group that it has noted.
    for note in "$work"/*/spool/scope; do
        [ -f "$note" ] && echo 1 > "$(head -n1 "$note")/cgroup.kill" 2>/dev/null
    done
    if [ "$failed" = 0 ]; then rm -rf "$work"; else echo "left for a look: $work"; fi
}
trap clean EXIT

cluster() { # name, lines for purr.conf
    local dir=$work/$1
    mkdir -p "$dir/bin" "$dir/run" "$dir/jobs"
    "$binary" links "$dir/bin"
    cat > "$dir/slurm.conf" <<CONF
ClusterName=$1
SlurmctldHost=localhost
SlurmctldPort=$((20000 + RANDOM % 10000))
SlurmdPort=$((30000 + RANDOM % 10000))
GresTypes=gpu,shard
KillWait=2
NodeName=box CPUs=8 RealMemory=8000 Gres=gpu:1,shard:96
PartitionName=main Nodes=box Default=YES
PartitionName=plain Nodes=box
PartitionName=spare Nodes=box
CONF
    printf 'Name=gpu File=%s\nName=shard Count=96 File=%s\n' "$card" "$card" > "$dir/gres.conf"
    printf '%s\n' "$2" > "$dir/purr.conf"
    local unit=purr-gpu-$1-$$
    units+=("$unit")
    systemd-run --user --quiet --unit="$unit" -p Delegate=yes -p DelegateSubgroup=daemon \
        -p KillMode=process -p RuntimeMaxSec=1200 -- "$binary" daemon --config "$dir/slurm.conf" \
        --run-dir "$dir/run" --state-dir "$dir/state" --spool-dir "$dir/spool" --name box
    for _ in $(seq 100); do
        in_cluster "$1" sinfo -h -o %T 2>/dev/null | grep -q idle && return
        sleep 0.1
    done
    echo "the daemon does not come up:"; journalctl --user -u "$unit" --no-pager | tail; exit 1
}

in_cluster() { local dir=$work/$1; shift; PURR_RUN_DIR=$dir/run PATH=$dir/bin:$PATH "$@"; }

submit() { # cluster, partition, shards, name, command...
    local cluster=$1 partition=$2 shards=$3 name=$4; shift 4
    in_cluster "$cluster" sbatch --parsable -p "$partition" -c1 --mem=1G --gres=shard:"$shards" \
        -J "$name" -o "$work/$name.out" --open-mode=append --wrap "$*"
}

state() { in_cluster "$1" scontrol show job "$2" | grep -o "$3=[^ ]*" | cut -d= -f2; }

wait_for() { # seconds, then a command that has to succeed at some time
    local until=$((SECONDS + $1)); shift
    until "$@"; do [ $SECONDS -lt $until ] || return 1; sleep 0.2; done
}

is() { [ "$(state "$1" "$2" "$3")" = "$4" ]; }

# Kernels a job ran per second, from one time to another.
rate() {
    awk -v from="$2" -v to="$3" '$3 == "kernels" && $1 >= from && $1 <= to { sum += $4 }
        END { print (to >= from) ? sum / (to - from + 1) : 0 }' "$work/$1.out"
}
time_of() { awk -v what="$2" 'index($0, what) { print $1; exit }' "$work/$1.out"; }
