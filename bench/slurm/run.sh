#!/usr/bin/env bash
# Run the complete qualification or one GitHub matrix entry on the caller's CPU set.
set -euo pipefail
die() { echo "slurm comparison: $*" >&2; exit 2; }
if [[ $(hostname -s) == [Mm]anifold && -z ${SLURM_JOB_ID:-} && -z ${PURR_JOB_ID:-} ]]; then
  die "run in a Purr allocation with at least two CPUs and 8 GiB for the container"
fi
if [[ ${1:-} == --build ]]; then
  [[ $# -le 2 ]] || die "expected at most one scenario after --build"
  cargo build --release --locked -p purr --bin purr
  mkdir -p bench/out
  parent=$(mktemp -d "$PWD/bench/out/slurm.XXXXXXXX")
  set -- "$(realpath "${CARGO_TARGET_DIR:-target}/release/purr")" "$parent/results" "${2:-full}"
fi
[[ $# -ge 2 && $# -le 3 && $1 == /* && $2 == /* ]] ||
  die "usage: bash bench/slurm/run.sh /absolute/purr /absolute/new-output [full|scenario]"
[[ -f $1 && -x $1 ]] || die "candidate must be an executable file"
uid=$(id -u)
gid=$(id -g)
((uid != 0 && gid != 0)) || die "run as an ordinary user"
cpus=$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)
[[ -n $cpus && $(nproc) -ge 2 ]] || die "at least two allocated CPUs are required"
bench=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
revision=$(git -C "$bench" rev-parse --verify HEAD)
if [[ -n $(git -C "$bench" status --porcelain --untracked-files=normal) ]]; then
  revision+=-dirty
fi
binary=$(realpath "$1")
scenario=${3:-full}

# Fresh mount points owned by the invoking user. Leave /out empty until qualification starts.
mkdir -m 700 -- "$2"
out=$(realpath "$2")
echo "Slurm comparison results in $out"
state=$(mktemp -d "${BENCH_BASE:-/var/tmp}/purr-state.XXXXXXXX")
log=$(mktemp "$out.runner.XXXXXXXX")
cleanup() {
  mv -- "$log" "$out/runner.log"
  rmdir -- "$state" || echo "Remaining temporary state: $state" >&2
}
trap cleanup EXIT
image=${BENCH_IMAGE:-}
if [[ -z $image ]]; then
  image=$(docker build --quiet "$bench/slurm")
fi
image=$(docker image inspect --format '{{.Id}}' "$image")
{
  printf 'revision=%s\nimage=%s\ncpus=%s\nscenario=%s\n' "$revision" "$image" "$cpus" "$scenario"
  sha256sum <"$binary" | sed 's/  -$/  candidate\/purr/'
  (cd "$bench" && sha256sum ./*.sh ./*.py slurm/{Dockerfile,run.sh})
} >"$log"

# The init process reaps the killed controller in the crash trials. Use a private
# network namespace with a resolvable host name for Slurm's callbacks.
docker run --rm --init -i --network bridge --hostname bench --cpuset-cpus "$cpus" \
  --memory 8g --memory-swap 8g --pids-limit 4096 \
  --tmpfs "/run/user/$uid:exec,uid=$uid,gid=$gid,mode=0700,size=256m" \
  --mount "type=bind,src=$bench,dst=/src/bench,readonly" \
  --mount "type=bind,src=$binary,dst=/candidate/purr,readonly" \
  --mount "type=bind,src=$state,dst=/state" --mount "type=bind,src=$out,dst=/out" \
  -e BENCH_REVISION="$revision" -e BENCH_NODE_MEM=4096 -e BENCH_BASE=/state -e PURR=/candidate/purr \
  --entrypoint /bin/bash "$image" -s -- "$uid" "$gid" "$scenario" 2>&1 <<'CONTAINER' | tee -a "$log"
set -euo pipefail
uid=$1
gid=$2
# GitHub runners and local users need not have the same numeric IDs.
if ! getent group "$gid" >/dev/null; then groupadd -g "$gid" benchmark; fi
if ! getent passwd "$uid" >/dev/null; then useradd -m -u "$uid" -g "$gid" benchmark; fi
user=$(id -nu "$uid")
home=$(getent passwd "$uid" | cut -d: -f6)
python3 --version
dpkg-query -W slurm-client slurmctld slurmd munge
# The Ubuntu clients attempt DNS discovery even for --version without a config.
printf 'ClusterName=inventory\nSlurmctldHost=bench(127.0.0.1)\n' >/run/inventory.conf
for tool in /usr/bin/sbatch /usr/sbin/slurmctld /usr/sbin/slurmd; do
  version=$(SLURM_CONF=/run/inventory.conf "$tool" --version)
  [[ $version == "slurm-wlm 25.11.2" ]] || { echo "Unexpected $tool version: $version" >&2; exit 2; }
done
install -d -o munge -g munge /run/munge /var/log/munge /var/lib/munge
install -d -m 0700 -o munge -g munge /etc/munge
install -m 0400 -o munge -g munge /dev/null /etc/munge/munge.key
head -c 128 /dev/urandom >/etc/munge/munge.key
runuser -u munge -- /usr/sbin/munged
cd /src
exec setpriv --reuid "$uid" --regid "$gid" --clear-groups --no-new-privs \
  env HOME="$home" USER="$user" LOGNAME="$user" XDG_RUNTIME_DIR="/run/user/$uid" \
  bash /src/bench/qualify.sh /out "$3"
CONTAINER
