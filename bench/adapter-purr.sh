#!/usr/bin/env bash
# Adapter between the benchmark scenarios and a private, rootless purr. Same subcommands as
# adapter-slurm.sh. BENCH_LINKS is the directory with the links that `purr links` makes; the
# scenarios find the commands there through BIN.
set -euo pipefail
export LC_ALL=C

BENCH_DIR=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
BENCH_ROOT=${BENCH_ROOT:-$(dirname "$BENCH_DIR")/purr-private}
PARTITION=benchq
CLUSTER=purrbench
CTLD_PORT=${BENCH_CTLD_PORT:-27817}
SLURMD_PORT_BASE=${BENCH_SLURMD_PORT_BASE:-27900}
LINKS=${BENCH_LINKS:?directory with the purr commands}
DAEMON_BIN=${PURR_DAEMON_BIN:-$LINKS/purr}
NODES=${BENCH_NODES:-1}
NODE_CPUS=${BENCH_NODE_CPUS:-8}
NODE_MEM=${BENCH_NODE_MEM:-49152}
PROFILE=${BENCH_PROFILE:-default}
CONF=$BENCH_ROOT/etc/slurm.conf
RUN=${PURR_BENCH_RUN_DIR:-/run/user/$(id -u)/purr-bench}

die() { echo "adapter-purr: $*" >&2; exit 1; }

case $BENCH_ROOT in
*/purr-private*) ;;
*) die "BENCH_ROOT must be a purr-private directory, got $BENCH_ROOT" ;;
esac
((NODES == 1)) || die "one node only"

client() {
  local cmd=$1
  shift
  env PURR_RUN_DIR="$RUN" SLURM_CONF="$CONF" "$LINKS/$cmd" "$@"
}

write_conf() {
  cat >"$CONF" <<EOF2
ClusterName=$CLUSTER
SlurmctldHost=localhost
SlurmctldPort=$CTLD_PORT
SlurmdPort=$((SLURMD_PORT_BASE + 1))
SlurmUser=$(id -un)
StateSaveLocation=$BENCH_ROOT/state
SlurmdSpoolDir=$BENCH_ROOT/spool/%n
SelectType=select/cons_tres
SelectTypeParameters=CR_Core_Memory
ReturnToService=2
MaxJobCount=50000
NodeName=bench1 NodeAddr=127.0.0.1 CPUs=$NODE_CPUS RealMemory=$NODE_MEM State=UNKNOWN
PartitionName=$PARTITION Nodes=ALL Default=YES DefMemPerCPU=1536 DefaultTime=01:00:00 MaxTime=3-00:00:00 State=UP
${BENCH_EXTRA_CONF:-}
EOF2
  # Older releases use the default disk contract and reject the newer key.
  : >"${CONF%/*}/purr.conf"
  if [[ ${BENCH_COMMIT_MODE:-disk} != disk ]]; then
    echo "CommitMode=$BENCH_COMMIT_MODE" >"${CONF%/*}/purr.conf"
  fi
}

# The daemon is known by its command line, which names the private configuration.
daemon_pid() {
  local d
  for d in /proc/[0-9]*; do
    [[ -O $d ]] || continue
    if tr '\0' ' ' <"$d/cmdline" 2>/dev/null | grep -qF -- "daemon --config=$CONF "; then
      echo "${d#/proc/}"
      return 0
    fi
  done
  return 1
}

start_controller() {
  local i state
  env -i HOME="$HOME" USER="$(id -un)" LOGNAME="$(id -un)" PATH=/usr/bin:/bin LC_ALL=C \
    XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-}" \
    setsid "$DAEMON_BIN" daemon --config="$CONF" --run-dir="$RUN" --name=bench1 \
    </dev/null >>"$BENCH_ROOT/log/daemon.log" 2>&1 &
  for ((i = 0; i < 300; i++)); do
    state=$(client sinfo -h -N -o %T 2>/dev/null || true)
    case $state in
    idle) return 0 ;;
    drain*) die "the node is not used: $(client sinfo -h -N -o %E)" ;;
    esac
    sleep 0.02
  done
  die "the daemon did not answer, see $BENCH_ROOT/log/daemon.log"
}

do_up() {
  local old
  if old=$(daemon_pid); then die "a private instance is already running: $old"; fi
  rm -rf "${BENCH_ROOT:?}/state" "${BENCH_ROOT:?}/spool" "${BENCH_ROOT:?}/log"
  mkdir -p "$BENCH_ROOT"/{etc,state,spool,log} "$RUN"
  chmod 700 "$BENCH_ROOT/state"
  write_conf
  start_controller
}

do_helper_pids() {
  local d
  for d in /proc/[0-9]*; do
    [[ -O $d ]] || continue
    if tr '\0' ' ' <"$d/cmdline" 2>/dev/null | grep -qF -- "shepherd $BENCH_ROOT/spool/"; then
      echo "shepherd ${d#/proc/}"
    fi
  done
}

do_down() {
  local pid i
  [[ -f $CONF ]] || return 0
  if pid=$(daemon_pid); then
    client scancel -p "$PARTITION" --state=RUNNING >/dev/null 2>&1 || true
    for ((i = 0; i < 100; i++)); do
      [[ -z $(do_helper_pids) ]] && break
      sleep 0.05
    done
    kill -TERM "$pid" 2>/dev/null || true
    for ((i = 0; i < 100; i++)); do
      [[ -d /proc/$pid ]] || break
      sleep 0.05
    done
    if [[ -d /proc/$pid ]]; then kill -KILL "$pid" 2>/dev/null || true; fi
  fi
  for pid in $(do_helper_pids | awk '{print $2}'); do kill -TERM "$pid" 2>/dev/null || true; done
  rm -rf "${RUN:?}"
}

do_guard() {
  [[ ${SLURM_CONF:-} == "$CONF" ]] || die "guard: SLURM_CONF is '${SLURM_CONF:-unset}', want $CONF"
  [[ ${PURR_RUN_DIR:-} == "$RUN" ]] || die "guard: PURR_RUN_DIR is '${PURR_RUN_DIR:-unset}'"
  [[ ${BIN:-} == "$LINKS" ]] || die "guard: BIN is '${BIN:-unset}', want $LINKS"
}

case ${1:-} in
up) do_up ;;
down) do_down ;;
client-env)
  printf 'export SLURM_CONF=%q\n' "$CONF"
  printf 'export PURR_RUN_DIR=%q\n' "$RUN"
  printf 'export BENCH_PARTITION=%q\n' "$PARTITION"
  printf 'export BENCH_ROOT=%q\n' "$BENCH_ROOT"
  printf 'export BENCH_NODES=%q\n' "$NODES"
  printf 'export BENCH_NODE_CPUS=%q\n' "$NODE_CPUS"
  ;;
guard) do_guard ;;
daemon-pids) if pid=$(daemon_pid); then echo "purr $pid"; fi ;;
helper-pids) do_helper_pids ;;
controller-pid) daemon_pid || die "no controller running" ;;
start-controller) start_controller ;;
describe)
  version=$("$LINKS/sbatch" --version | awk '{print $2}')
  jq -nc --arg version "$version" --arg profile "$PROFILE" --arg extra "${BENCH_EXTRA_CONF:-}" \
    --argjson nodes "$NODES" --argjson cpus "$NODE_CPUS" --argjson mem "$NODE_MEM" \
    '{adapter:"purr", version:$version, profile:$profile, scheduler_parameters:"", extra_conf:$extra,
      nodes:$nodes, node_cpus:$cpus, node_mem_mb:$mem}'
  ;;
*)
  echo "usage: $0 up|down|client-env|guard|daemon-pids|helper-pids|controller-pid|start-controller|describe" >&2
  exit 2
  ;;
esac
