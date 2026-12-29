#!/usr/bin/env bash
# Boot a throwaway VM inside an unprivileged container and run a script in it as
# root. See README.md.
set -euo pipefail

# Installed first: with no trap, bash forgets an INT that arrives while a
# command which handles it (such as docker) is in the foreground.
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

usage() {
    cat <<'EOF'
usage: run.sh [options] INPUT_DIR SCRIPT

Runs INPUT_DIR/SCRIPT as root inside a fresh VM, with INPUT_DIR mounted
read-only at /in. Files the script writes to /out land in the output directory.

  --cpus N           guest CPUs (default 4)
  --sockets N        split guest CPUs into N equal physical packages
  --threads N        guest threads per core, with --sockets (default 1)
  --mem MB           guest memory in MiB (default 2048)
  --timeout SECONDS  limit for boot plus script (default 300)
  --out DIR          output directory (default: a new one, reported if used)
  --systemd          boot with systemd, and run the script as one of its services
  --console          also show the guest kernel console on stderr

Exit status: the script's; 124 on timeout; 125 if the guest or harness failed;
2 for a usage error.
EOF
}

die() {
    echo "run.sh: $*" >&2
    exit 2
}

image=${PURR_VM_IMAGE:-purr-vmtest}
# Container memory on top of guest memory: QEMU itself and page cache.
overhead_mb=512
cpus=4 sockets='' threads=1 mem=2048 limit=300 out='' console=0 systemd=0

while (($#)); do
    case $1 in
        --cpus) cpus=${2:?--cpus needs a value} && shift 2 ;;
        --sockets) sockets=${2:?--sockets needs a value} && shift 2 ;;
        --threads) threads=${2:?--threads needs a value} && shift 2 ;;
        --mem) mem=${2:?--mem needs a value} && shift 2 ;;
        --timeout) limit=${2:?--timeout needs a value} && shift 2 ;;
        --out) out=${2:?--out needs a value} && shift 2 ;;
        --systemd) systemd=1 && shift ;;
        --console) console=1 && shift ;;
        -h | --help) usage && exit 0 ;;
        --) shift && break ;;
        -*) die "unknown option $1" ;;
        *) break ;;
    esac
done
(($# == 2)) || {
    usage >&2
    exit 2
}
input=$1 script=$2

for number in "$cpus" "$mem" "$limit"; do
    [[ $number =~ ^[1-9][0-9]*$ ]] || die "not a positive integer: $number"
done
smp=$cpus
if [[ -n $sockets ]]; then
    if [[ ! $sockets =~ ^[1-9][0-9]{0,3}$ || ! $threads =~ ^[1-9][0-9]{0,3}$ ]] || ((cpus % (sockets * threads) != 0)); then
        die "the product of --sockets and --threads must divide --cpus"
    fi
    smp="$cpus,sockets=$sockets,cores=$((cpus / sockets / threads)),threads=$threads"
elif [[ $threads != 1 ]]; then
    die "--threads requires --sockets"
fi
[[ -d $input ]] || die "not a directory: $input"
input=$(realpath -- "$input")
script=${script#./}
[[ $script != /* && /$script/ != */../* ]] || die "SCRIPT must be a path inside INPUT_DIR"
[[ -f $input/$script ]] || die "no such script: $input/$script"
[[ -r /dev/kvm && -w /dev/kvm ]] || die "/dev/kvm is not readable and writable"
docker image inspect "$image" >/dev/null 2>&1 ||
    die "image $image is missing; build it with: docker build -t $image $(dirname -- "$0")"

own_out=0
if [[ -z $out ]]; then
    out=$(mktemp -d "${TMPDIR:-/tmp}/purr-vm-out.XXXXXX")
    own_out=1
else
    mkdir -p -- "$out"
fi
out=$(realpath -- "$out")
[[ $input != *,* && $out != *,* ]] || die "directory names must not contain commas"

name=purr-vm-$$-$RANDOM
# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
    trap '' HUP INT TERM
    local client
    client=$(jobs -p)
    if [[ -n $client ]]; then
        # Interrupted. The daemon may still be creating the container, so give it
        # time to appear before stopping the client, or it would be left behind.
        for _ in {1..20}; do
            docker container inspect "$name" >/dev/null 2>&1 && break
            sleep 0.1
        done
        # Removing the container first lets the client exit by itself.
        docker rm --force "$name" >/dev/null 2>&1 || true
        kill "$client" 2>/dev/null || true
        wait "$client" 2>/dev/null || true
    fi
    docker rm --force "$name" >/dev/null 2>&1 || true
    if ((own_out)) && ! rmdir -- "$out" 2>/dev/null; then
        echo "vm: outputs in $out" >&2
    fi
}
trap cleanup EXIT

# No capabilities, no network, our own uid (so output files are ours), and the
# one device KVM needs. No file (the output streams are files on the Docker
# disk) may exceed 4 GiB. The outer timeout only matters if Docker itself hangs.
# Run in the background so that signals are handled while we wait.
timeout --kill-after=10 "$((limit + 60))" \
    docker run --rm --init --name "$name" \
    --network none --cap-drop ALL --security-opt no-new-privileges \
    --user "$(id -u):$(id -g)" --group-add "$(stat -c %g /dev/kvm)" \
    --device /dev/kvm \
    --cpus "$cpus" \
    --memory "$((mem + overhead_mb))m" --memory-swap "$((mem + overhead_mb))m" \
    --pids-limit 1024 --ulimit fsize=$((4 << 30)) \
    --mount "type=bind,source=$input,target=/input,readonly" \
    --mount "type=bind,source=$out,target=/output" \
    "$image" "$smp" "$mem" "$limit" "$script" "$console" "$systemd" &

rc=0
wait $! || rc=$?
exit "$rc"
