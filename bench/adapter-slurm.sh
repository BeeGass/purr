#!/usr/bin/env bash
# Adapter between the benchmark scenarios and a private, rootless Slurm.
# Everything that depends on Slurm internals lives in this file. An adapter for
# another system must implement the same subcommands:
#   up | down | client-env | guard | daemon-pids | helper-pids |
#   controller-pid | start-controller | describe
set -euo pipefail
export LC_ALL=C

BENCH_DIR=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
BENCH_ROOT=${BENCH_ROOT:-$(dirname "$BENCH_DIR")/slurm-private}
# slurmstepd binds unix sockets under SlurmdSpoolDir and sun_path is limited to
# 108 bytes, so the spool directory is reached through a short symlink.
BENCH_SHORT=${BENCH_SHORT:-/run/user/$(id -u)/purr-bench-slurm}
PARTITION=benchq
CLUSTER=purrbench
CTLD_PORT=${BENCH_CTLD_PORT:-27817}
SLURMD_PORT_BASE=${BENCH_SLURMD_PORT_BASE:-27900}
# Knobs start with BENCH_ because lib.sh scrubs every SLURM* variable.
SLURMCTLD=${BENCH_SLURMCTLD:-/usr/sbin/slurmctld}
SLURMD=${BENCH_SLURMD:-/usr/sbin/slurmd}
SLURM_BIN=${BENCH_SLURM_BIN:-/usr/bin}
NODES=${BENCH_NODES:-1}
NODE_CPUS=${BENCH_NODE_CPUS:-32}
NODE_MEM=${BENCH_NODE_MEM:-49152}
PROFILE=${BENCH_PROFILE:-default}
CONF=$BENCH_ROOT/etc/slurm.conf

die() { echo "adapter-slurm: $*" >&2; exit 1; }

case $BENCH_ROOT in
*/slurm-private*) ;;
*) die "BENCH_ROOT must be a slurm-private directory, got $BENCH_ROOT" ;;
esac

# Profiles:
#   default  stock scheduler parameters
#   tuned    removes the timers that dominate latency and throughput: batch
#            jobs wait for a periodic main scheduling pass (batch_sched_delay,
#            default 3 s), backfill runs every bf_interval (default 30 s), and
#            without any epilog a finished job only *queues* a scheduling pass,
#            while with one the controller schedules immediately
#   contain  default parameters plus PrologFlags=Contain (common in production,
#            gives every job an extern step)
case $PROFILE in
default | tuned | contain) ;;
*) die "unknown BENCH_PROFILE: $PROFILE" ;;
esac

sched_params() {
  if [[ -n ${BENCH_SCHED_PARAMS+set} ]]; then
    printf '%s' "$BENCH_SCHED_PARAMS"
    return
  fi
  if [[ $PROFILE == tuned ]]; then printf '%s' "bf_interval=1,batch_sched_delay=0"; fi
}

profile_conf() {
  case $PROFILE in
  tuned) echo "Epilog=/usr/bin/true" ;;
  contain) echo "PrologFlags=Contain" ;;
  esac
}

# True when the process has the private configuration in its environment.
has_conf_env() {
  [[ -r /proc/$1/environ ]] &&
    tr '\0' '\n' 2>/dev/null <"/proc/$1/environ" | grep -qxF "SLURM_CONF=$CONF"
}

# Daemons and step daemons run with a working directory inside BENCH_ROOT.
# slurmstepd rewrites its argv and environment area, so the environment alone
# does not identify it.
is_ours() {
  local cwd
  cwd=$(readlink "/proc/$1/cwd" 2>/dev/null) || true
  [[ $cwd == "$BENCH_ROOT"/* ]] || has_conf_env "$1"
}

comm_of() { cat "/proc/$1/comm" 2>/dev/null || true; }

pid_from_file() {
  local p
  [[ -f $1 ]] || return 1
  p=$(<"$1")
  [[ $p =~ ^[0-9]+$ ]] && [[ -d /proc/$p ]] && is_ours "$p" && printf '%s' "$p"
}

node_names() {
  local i
  for ((i = 1; i <= NODES; i++)); do echo "bench$i"; done
}

client() {
  local cmd=$1
  shift
  env SLURM_CONF="$CONF" "$SLURM_BIN/$cmd" "$@"
}

write_conf() {
  local host sp i topo
  host=$(hostname -s)
  sp=$(sched_params)
  if ((NODE_CPUS == 32)); then
    topo="CPUs=32 Sockets=1 CoresPerSocket=16 ThreadsPerCore=2"
  else
    topo="CPUs=$NODE_CPUS"
  fi
  {
    local jobacct=jobacct_gather/none
    # BENCH_DBD_PORT enables accounting through a private slurmdbd (coverage only).
    if [[ -n ${BENCH_DBD_PORT:-} ]]; then
      [[ $BENCH_DBD_PORT != 6819 ]] || die "refusing to use the live slurmdbd port"
      jobacct=jobacct_gather/linux
      echo "AccountingStorageType=accounting_storage/slurmdbd"
      echo "AccountingStorageHost=127.0.0.1"
      echo "AccountingStoragePort=$BENCH_DBD_PORT"
    fi
    cat <<EOF
ClusterName=$CLUSTER
SlurmctldHost=$host(127.0.0.1)
SlurmctldPort=$CTLD_PORT
SlurmdPort=$((SLURMD_PORT_BASE + 1))
SlurmUser=$(id -un)
SlurmdUser=$(id -un)
AuthType=auth/munge
CredType=cred/munge
StateSaveLocation=$BENCH_ROOT/state
SlurmdSpoolDir=$BENCH_SHORT/spool/%n
SlurmctldPidFile=$BENCH_ROOT/run/slurmctld.pid
SlurmdPidFile=$BENCH_ROOT/run/slurmd.%n.pid
SlurmctldLogFile=$BENCH_ROOT/log/slurmctld.log
SlurmdLogFile=$BENCH_ROOT/log/slurmd.%n.log
SlurmctldDebug=info
SlurmdDebug=info
ProctrackType=proctrack/linuxproc
TaskPlugin=task/none
JobAcctGatherType=$jobacct
SchedulerType=sched/backfill
SelectType=select/cons_tres
SelectTypeParameters=CR_Core_Memory
SlurmdParameters=config_overrides
MpiDefault=none
ReturnToService=2
MaxJobCount=50000
EOF
    [[ -n $sp ]] && echo "SchedulerParameters=$sp"
    profile_conf
    for ((i = 1; i <= NODES; i++)); do
      echo "NodeName=bench$i NodeHostname=$host NodeAddr=127.0.0.1 Port=$((SLURMD_PORT_BASE + i)) $topo RealMemory=$NODE_MEM State=UNKNOWN"
    done
    echo "PartitionName=$PARTITION Nodes=ALL Default=YES DefMemPerCPU=1536 DefaultTime=01:00:00 MaxTime=3-00:00:00 State=UP"
    [[ -n ${BENCH_EXTRA_CONF:-} ]] && printf '%s\n' "$BENCH_EXTRA_CONF"
    true
  } >"$CONF"
  echo "CgroupPlugin=disabled" >"$BENCH_ROOT/etc/cgroup.conf"
}

# Daemons get a minimal environment so nothing leaks in from an outer job.
daemon_env() {
  # GCOV_ERROR_FILE only matters for the instrumented coverage build.
  env -i HOME="$HOME" USER="$(id -un)" LOGNAME="$(id -un)" PATH=/usr/bin:/bin \
    LC_ALL=C SLURM_CONF="$CONF" ${GCOV_ERROR_FILE:+GCOV_ERROR_FILE="$GCOV_ERROR_FILE"} "$@"
}

start_controller() {
  local i
  daemon_env "$SLURMCTLD" -f "$CONF" </dev/null >>"$BENCH_ROOT/log/slurmctld.out" 2>&1 ||
    die "slurmctld failed to start, see $BENCH_ROOT/log"
  for ((i = 0; i < 300; i++)); do
    if client scontrol ping 2>/dev/null | grep -q "is UP"; then return 0; fi
    sleep 0.1
  done
  die "slurmctld did not answer, see $BENCH_ROOT/log/slurmctld.log"
}

wait_nodes_idle() {
  local i idle
  for ((i = 0; i < 300; i++)); do
    idle=$(client sinfo -h -N -o %T 2>/dev/null | grep -cx idle || true)
    ((idle == NODES)) && return 0
    sleep 0.1
  done
  die "nodes not idle: $(client sinfo -h -N -o '%N %T %E' 2>&1)"
}

do_up() {
  local n p old
  if [[ -d $BENCH_ROOT/run ]]; then
    old=$(do_daemon_pids || true)
    [[ -z $old ]] || die "a private instance is already running: $old"
  fi
  for p in "$CTLD_PORT" $(seq $((SLURMD_PORT_BASE + 1)) $((SLURMD_PORT_BASE + NODES))); do
    if ss -ltnH "sport = :$p" | grep -q .; then die "port $p is in use"; fi
  done
  rm -rf "${BENCH_ROOT:?}/state" "${BENCH_ROOT:?}/spool" "${BENCH_ROOT:?}/log" "${BENCH_ROOT:?}/run"
  mkdir -p "$BENCH_ROOT"/{etc,state,spool,log,run}
  chmod 700 "$BENCH_ROOT/state"
  [[ -e $BENCH_SHORT && ! -L $BENCH_SHORT ]] && die "$BENCH_SHORT exists and is not a symlink"
  ln -sfn "$BENCH_ROOT" "$BENCH_SHORT"
  write_conf
  start_controller
  for n in $(node_names); do
    daemon_env "$SLURMD" -f "$CONF" -N "$n" </dev/null >>"$BENCH_ROOT/log/slurmd.$n.out" 2>&1 ||
      die "slurmd $n failed to start, see $BENCH_ROOT/log"
  done
  wait_nodes_idle
}

# Print "role pid" for every daemon of the private instance that is alive.
do_daemon_pids() {
  local p n c
  if p=$(pid_from_file "$BENCH_ROOT/run/slurmctld.pid"); then
    echo "slurmctld $p"
    for c in $(pgrep -P "$p" 2>/dev/null || true); do
      case $(comm_of "$c") in
      slurmscriptd* | slurmctld*) echo "slurmscriptd $c" ;;
      esac
    done
  fi
  for n in "$BENCH_ROOT"/run/slurmd.*.pid; do
    [[ -f $n ]] || continue
    if p=$(pid_from_file "$n"); then echo "slurmd $p"; fi
  done
}

# Per-job helper processes (one slurmstepd per running step).
do_helper_pids() {
  local d p
  for d in /proc/[0-9]*; do
    p=${d#/proc/}
    [[ -O $d ]] || continue
    [[ $(comm_of "$p") == slurmstepd ]] || continue
    if is_ours "$p"; then echo "slurmstepd $p"; fi
  done
}

# Every process that belongs to the private instance: daemons, step daemons and
# job processes. Client commands run by the benchmark scripts are not included.
owned_processes() {
  local d p
  for d in /proc/[0-9]*; do
    p=${d#/proc/}
    [[ -O $d ]] || continue
    ((p != $$ && p != BASHPID)) || continue
    case $(comm_of "$p") in
    slurmctld | slurmd | slurmstepd | slurmscriptd)
      if is_ours "$p"; then echo "$p"; fi
      ;;
    *)
      if has_conf_env "$p" &&
        tr '\0' '\n' 2>/dev/null <"$d/environ" | grep -q '^SLURM_JOB_ID='; then
        echo "$p"
      fi
      ;;
    esac
  done
  return 0
}

do_down() {
  local i pids left p
  [[ -f $CONF ]] || return 0
  # Cancel running jobs so step daemons exit cleanly. The partition name exists
  # only in the private instance, so this can never reach another cluster.
  if pid_from_file "$BENCH_ROOT/run/slurmctld.pid" >/dev/null; then
    client scancel -p "$PARTITION" --state=RUNNING >/dev/null 2>&1 || true
    for ((i = 0; i < 100; i++)); do
      [[ -z $(do_helper_pids) ]] && break
      sleep 0.1
    done
  fi
  pids=$(do_daemon_pids | awk '{print $2}')
  for p in $pids; do kill -TERM "$p" 2>/dev/null || true; done
  for ((i = 0; i < 150; i++)); do
    left=0
    for p in $pids; do [[ -d /proc/$p ]] && is_ours "$p" && left=1; done
    ((left)) || break
    sleep 0.1
  done
  for p in $(owned_processes); do
    kill -KILL "$p" 2>/dev/null || true
  done
  [[ -L $BENCH_SHORT ]] && rm -f "$BENCH_SHORT"
  return 0
}

do_guard() {
  local shown
  [[ ${SLURM_CONF:-} == "$CONF" ]] || die "guard: SLURM_CONF is '${SLURM_CONF:-unset}', want $CONF"
  [[ -f $SLURM_CONF ]] || return 0
  grep -qx "ClusterName=$CLUSTER" "$SLURM_CONF" || die "guard: wrong cluster name in $SLURM_CONF"
  grep -qx "SlurmctldPort=$CTLD_PORT" "$SLURM_CONF" || die "guard: wrong port in $SLURM_CONF"
  # With accounting on, the database daemon must be the private one too.
  if grep -q "^AccountingStorageType=accounting_storage/slurmdbd" "$SLURM_CONF"; then
    grep -qx "AccountingStoragePort=${BENCH_DBD_PORT:-unset}" "$SLURM_CONF" &&
      grep -qx "AccountingStorageHost=127.0.0.1" "$SLURM_CONF" ||
      die "guard: accounting does not point at the private slurmdbd"
  fi
  shown=$("${BIN:-$SLURM_BIN}/scontrol" show config 2>/dev/null) || return 0
  grep -Eq "^ClusterName[[:space:]]*=[[:space:]]*$CLUSTER$" <<<"$shown" ||
    die "guard: scontrol does not report cluster $CLUSTER"
}

case ${1:-} in
conf)
  mkdir -p "$BENCH_ROOT/etc"
  write_conf
  ;;
up) do_up ;;
down) do_down ;;
client-env)
  printf 'export SLURM_CONF=%q\n' "$CONF"
  printf 'export BENCH_PARTITION=%q\n' "$PARTITION"
  printf 'export BENCH_ROOT=%q\n' "$BENCH_ROOT"
  printf 'export BENCH_NODES=%q\n' "$NODES"
  printf 'export BENCH_NODE_CPUS=%q\n' "$NODE_CPUS"
  ;;
guard) do_guard ;;
daemon-pids) do_daemon_pids ;;
helper-pids) do_helper_pids ;;
controller-pid) pid_from_file "$BENCH_ROOT/run/slurmctld.pid" || die "no controller running" ;;
start-controller) start_controller ;;
describe)
  version=$("$SLURM_BIN/sbatch" --version | awk '{print $2}')
  extra=$(profile_conf; printf '%s' "${BENCH_EXTRA_CONF:-}")
  jq -nc --arg version "$version" --arg profile "$PROFILE" --arg extra "$extra" \
    --arg params "$(sched_params)" --argjson nodes "$NODES" --argjson cpus "$NODE_CPUS" --argjson mem "$NODE_MEM" \
    '{adapter:"slurm", version:$version, profile:$profile, scheduler_parameters:$params, extra_conf:$extra,
      nodes:$nodes, node_cpus:$cpus, node_mem_mb:$mem}'
  ;;
*)
  echo "usage: $0 up|down|client-env|guard|daemon-pids|helper-pids|controller-pid|start-controller|describe" >&2
  exit 2
  ;;
esac
