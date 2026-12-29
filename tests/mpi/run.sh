#!/usr/bin/env bash
# Real MPI libraries under srun: a controller and three nodes, each a container with a host
# name, a /tmp and a /dev/shm of its own, on a network of their own, once for every
# distribution. Needs docker, and a purr binary that runs in the images: the one that
# packaging/linux/build.sh makes runs in all of them.
#
#   tests/mpi/run.sh PURR [BASE-IMAGE]...
#   PURR_MPI_LOCAL=1 uses previously built local images without building or pulling.
#
# Nothing runs privileged; the cluster runs as one user, as a trial cluster does.
set -uo pipefail

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
purr=$(realpath -- "$1")
shift
bases=("$@")
((${#bases[@]})) || bases=(debian:12 ubuntu:26.04 rockylinux/rockylinux:9)

passed=0 failures=0
hosts=(ctl n1 n2 n3)
work=$(mktemp -d)
net=purr-mpi-${work##*.}-$$
cleanup() {
    for host in "${hosts[@]}"; do docker rm -f "$net-$host" >/dev/null 2>&1; done
    docker network rm "$net" >/dev/null 2>&1
    rm -rf "$work"
}
trap cleanup EXIT

same() { # same WHAT EXPECTED ACTUAL
    if [[ $2 == "$3" ]]; then
        passed=$((passed + 1))
        echo "  ok    $1"
    else
        failures=$((failures + 1))
        echo "  FAIL  $1"
        printf '        expected: %q\n        got:      %q\n' "$2" "$3"
    fi
}

on() { # on HOST COMMAND...: as the user of the cluster
    local host=$1
    shift
    docker exec -i -u mpi -w /home/mpi -e PURR_RUN_DIR=/tmp/purr/run "$net-$host" "$@"
}

configure() { # a cluster of three nodes with four CPUs each
    cat >"$work/slurm.conf" <<'CONF'
ClusterName=mpi
SlurmctldHost=ctl
SlurmUser=mpi
StateSaveLocation=/tmp/purr/state
SlurmdSpoolDir=/tmp/purr/spool
SelectType=select/cons_tres
SelectTypeParameters=CR_CPU_Memory
ReturnToService=2
KillWait=2
NodeName=n[1-3] CPUs=4 RealMemory=2000
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100
CONF
    echo 'KeyFile=/etc/slurm/cluster.key' >"$work/purr.conf"
    docker run --pull=never --rm -u "$(id -u)" -v "$purr:/purr:ro" -v "$work:/k" "$1" /purr keygen /k/cluster.key \
        >/dev/null
}

start() { # start IMAGE
    docker network create "$net" >/dev/null
    for host in "${hosts[@]}"; do
        docker run --pull=never -d --name "$net-$host" --network "$net" --network-alias "$host" \
            --hostname "$host" --shm-size=256m -v "$purr:/usr/local/bin/purr:ro" "$1" \
            sleep infinity >/dev/null
        docker exec "$net-$host" sh -c 'mkdir -p /etc/slurm /tmp/purr && chown mpi /tmp/purr'
        docker cp "$work/." "$net-$host:/etc/slurm/" >/dev/null
        docker exec "$net-$host" sh -c \
            'chown -R mpi /etc/slurm && chmod 600 /etc/slurm/cluster.key &&
             /usr/local/bin/purr links /usr/local/bin >/dev/null'
    done
    on ctl sh -c 'purr ctld >/tmp/purr/log 2>&1 &'
    for host in n1 n2 n3; do
        on "$host" sh -c "purr noded --name=$host >/tmp/purr/log 2>&1 &"
    done
    for _ in $(seq 100); do
        [[ $(on n1 sinfo -h -N -o %T 2>/dev/null | grep -c idle) == 3 ]] && return
        sleep 0.2
    done
    echo "the cluster does not come up"
    for host in "${hosts[@]}"; do
        echo "--- $host"
        on "$host" cat /tmp/purr/log
    done
    return 1
}

# What libfabric's PSM3 keeps in shared memory after a crash, nothing removes, in Slurm
# neither.
left() { # left HOST: what an MPI step must not leave behind
    on "$1" sh -c 'pgrep -l -x purr-pmi
        find /tmp/purr/spool -name "pmix*"
        find /dev/shm -mindepth 1 ! -name "psm3_shm.*"
        find /tmp -maxdepth 1 \( -name "*pmix*" -o -name "*ompi*" -o -name "*mpich*" \)'
}

expect() { # expect NODES...: the lines of a hello with a rank on each
    local nodes=("$@")
    for r in "${!nodes[@]}"; do echo "rank $r of ${#nodes[@]} on ${nodes[$r]}"; done | sort
}

library() { # library NAME KIND
    local name=$1 kind=$2 program=/opt/check/$1 status
    local libs="LD_LIBRARY_PATH=/usr/lib64/$1/lib"
    run() { on n1 env "$libs" timeout 60 srun --mpi="$kind" "$@" </dev/null; }
    echo "  -- $name with --mpi=$kind"
    same "$name: hello on three nodes" "$(expect n1 n1 n2 n2 n3 n3)" \
        "$(run -N3 -n6 "$program" 2>&1 | sort)"
    same "$name: uneven tasks" "$(expect n1 n1 n2 n3)" "$(run -N3 -n4 "$program" 2>&1 | sort)"
    same "$name: twelve ranks" 12 "$(run -N3 -n12 "$program" 2>&1 | grep -c ' of 12 on ')"
    status=$([[ $kind == pmix ]] && echo 7 || echo 137)
    run -N3 -n3 "$program" abort 1 7 >"$work/out" 2>&1
    same "$name: abort ends every rank" "$status" "$?"
    grep -q 'past the barrier' "$work/out"
    same "$name: none went on" 1 "$?"
    run -K -N3 -n3 "$program" segv 1 >"$work/out" 2>&1
    same "$name: a crash with -K ends the step" false \
        "$([[ $? == 0 ]] && echo true || echo false)"
    run -K -N3 -n3 "$program" exit 2 5 >"$work/out" 2>&1
    same "$name: so does a rank that leaves early" false \
        "$([[ $? == 0 ]] && echo true || echo false)"
    if [[ $name == openmpi ]]; then
        # Ranks ask each other's servers for what they need, when they need it.
        same "$name: direct modex" "$(expect n1 n1 n2 n2 n3 n3)" \
            "$(on n1 env OMPI_MCA_pmix_base_async_modex=1 OMPI_MCA_pmix_base_collect_data=0 \
                timeout 60 srun --mpi=pmix -N3 -n6 "$program" 2>&1 </dev/null | sort)"
    fi
    launcher "$name" "$kind"
    for host in n1 n2 n3; do
        same "$name: nothing is left on $host" "" "$(left "$host")"
    done
}

launcher() { # the library's own mpiexec in an allocation, also where srun offers PMI
    local name=$1 program=/opt/check/$1 offered find
    local libs="LD_LIBRARY_PATH=/usr/lib64/$1/lib"
    if [[ $name == openmpi ]]; then
        # PRRTE starts its daemons with srun --nodelist, which purr does not take for a step.
        echo "  note  $name: its mpirun is not tried"
        return
    fi
    find="m=/usr/bin/mpiexec.$name; [ -x \$m ] || m=/usr/lib64/$name/bin/mpiexec"
    for offered in "" "export SLURM_MPI_TYPE=$2;"; do
        on n1 rm -f launch.out
        # MPICH 4.0 now and then hangs in MPI_Finalize under its own launcher.
        on n1 env "$libs" sbatch --wait -N2 -n4 -o launch.out \
            --wrap "$find; $offered timeout 30 \$m -n 4 $program" >/dev/null
        same "$name: its own launcher${offered:+ where srun offers PMI}" 4 \
            "$(on n1 grep -c ' of 4 on ' launch.out)"
    done
}

without_infiniband() { # MVAPICH2 cannot start without InfiniBand, and says so through PMI
    local name=$1
    echo "  -- $name needs InfiniBand, which is not here: only that it reaches its PMI"
    on n1 env "LD_LIBRARY_PATH=/usr/lib64/$name/lib" timeout 60 \
        srun --mpi=pmi2 -N3 -n3 "/opt/check/$name" >"$work/out" 2>&1 </dev/null
    same "$name: its abort ends the step" 137 "$?"
    grep -q 'CANCELLED AT' "$work/out"
    same "$name: and srun says so" 0 "$?"
    for host in n1 n2 n3; do
        same "$name: nothing is left on $host" "" "$(left "$host")"
    done
}

steps() { # several steps of one job at once, and a job that is cancelled
    local name=$1 kind=$2 program=/opt/check/$1
    local libs="LD_LIBRARY_PATH=/usr/lib64/$1/lib"
    local script="#!/bin/sh
srun --mpi=$kind --overlap -N2 -n4 $program >a &
srun --mpi=$kind --overlap -N3 -n3 $program >b &
wait
srun --mpi=$kind -n5 $program >c"
    local job
    job=$(on n1 env "$libs" sbatch --parsable --wait -N3 -n6 -o job.out <<<"$script")
    same "$name: several steps of one job" "4 3 5" \
        "$(on n1 sh -c 'grep -c " on n" a b c' | cut -d: -f2 | paste -sd' ')"
    job=$(on n1 env "$libs" sbatch --parsable -N3 -n3 -o sleep.out \
        --wrap "srun --mpi=$kind $program sleep")
    for _ in $(seq 100); do
        [[ $(on n1 cat sleep.out 2>/dev/null | grep -c ' on n') == 3 ]] && break
        sleep 0.2
    done
    on n1 scancel "$job"
    for _ in $(seq 100); do
        [[ -z $(on n1 squeue -h) ]] && break
        sleep 0.2
    done
    sleep 1
    for host in n1 n2 n3; do
        same "$name: a cancelled job leaves nothing on $host" "" "$(left "$host")"
    done
}

for base in "${bases[@]}"; do
    echo "== $base"
    image=purr-mpi-test:${base//[\/:]/-}
    if [[ ${PURR_MPI_LOCAL:-0} == 1 ]]; then
        if ! docker image inspect "$image" >/dev/null; then
            echo "missing local MPI test image $image"
            failures=$((failures + 1))
            continue
        fi
    elif ! docker build -q -t "$image" --build-arg BASE="$base" "$here" >/dev/null; then
        failures=$((failures + 1))
        continue
    fi
    cleanup
    work=$(mktemp -d)
    configure "$image"
    if ! start "$image"; then
        failures=$((failures + 1))
        continue
    fi
    libraries=$(on n1 ls /opt/check)
    for name in $libraries; do
        kind=pmi2
        [[ $name == openmpi ]] && kind=pmix
        if [[ $name == mvapich2 ]] && ! on n1 sh -c 'ls /sys/class/infiniband/* >/dev/null 2>&1'; then
            without_infiniband "$name"
        else
            library "$name" "$kind"
        fi
    done
    if grep -q mpich <<<"$libraries"; then
        echo "  -- mpich told to speak PMI-2, which 4.3 does"
        same "mpich: PMI-2" "$(expect n1 n2 n3)" \
            "$(on n1 env LD_LIBRARY_PATH=/usr/lib64/mpich/lib MPIR_CVAR_PMI_VERSION=2 \
                timeout 60 srun --mpi=pmi2 -N3 -n3 /opt/check/mpich 2>&1 </dev/null | sort)"
    fi
    first=${libraries%%[[:space:]]*}
    steps "$first" "$([[ $first == openmpi ]] && echo pmix || echo pmi2)"
    if grep -q openmpi <<<"$libraries"; then steps openmpi pmix; fi
done

echo "$passed passed, $failures failed"
((failures == 0))
