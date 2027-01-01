#!/bin/sh
# install-coexist.sh — Install purr side-by-side with Slurm so both schedulers coexist cleanly.
#
# Available from GitHub:
#   curl -fsSL https://raw.githubusercontent.com/BeeGass/purr/main/install-coexist.sh -o install-coexist.sh
#   sh install-coexist.sh
#
# How Slurm and purr coexist without colliding:
#   1. Slurm daemons (slurmctld, slurmd, slurmdbd, munge) and Slurm commands in /usr/bin
#      (sbatch, srun, squeue, scontrol, sacct, sinfo, ...) are NEVER stopped, replaced, or shadowed.
#   2. `purr` (`purr run`, `purr batch`, `purr queue`, `purr top`, `purr why`, `purr agent`, ...)
#      is installed onto PATH (~/.local/bin in --user mode, /usr/local/bin or /usr/bin in --system mode).
#   3. purr's Slurm-compatible drop-in links (`sbatch`, `srun`, `squeue`, ...) are placed in an
#      isolated opt-in directory (`.../lib/purr/slurm-bin`), accessible on demand via:
#        - `with-purr sbatch job.sh`   (run any Slurm command/script against purr)
#        - `. ~/.local/share/purr/activate` (or `. /etc/purr/activate`) with `purr_deactivate`
#   4. Systemd unit isolation:
#        - `--user` mode (default when non-root; zero sudo required) runs `purr-coexist.service`
#          under `systemctl --user`, sockets in `$XDG_RUNTIME_DIR/purr` (or `--run-dir`), and
#          state in `~/.local/state/purr-coexist`.
#        - `--system` mode (default as root) runs `/etc/systemd/system/purr-coexist.service`
#          WITHOUT `Conflicts=slurmctld.service slurmd.service`, using dedicated `/etc/purr/coexist.toml`
#          and `/var/lib/purr-coexist` so Slurm and purr never share ports, sockets, or spool dirs.
#   5. Resource options limit the capacity purr advertises. Slurm has its own
#      resource accounting. Reserve disjoint resources or the queues can overlap.
set -eu

REPOSITORY="${PURR_REPOSITORY:-https://github.com/BeeGass/purr}"
API_LATEST="${PURR_API_LATEST:-https://api.github.com/repos/BeeGass/purr/releases/latest}"
VERSION="${PURR_VERSION:-${VERSION:-}}"
PACKAGE=""
MODE="auto"
PREFIX=""
LINKS_DIR=""
CONFIG_FILE=""
STATE_DIR=""
RUN_DIR=""
CLUSTER_NAME="purr-coexist"
SLICE_CPUS=""
SLICE_MEM=""
SLICE_GPUS=""
SLICE_SHARDS=""
START_DAEMON=1
USE_SYSTEMD=1
SELF_TEST=1
DRY_RUN=0

usage() {
    cat <<'EOF'
usage: sh install-coexist.sh [OPTIONS]

Installs purr alongside an existing Slurm installation (or on any host) so Slurm and purr
run simultaneously without colliding on commands, systemd services, sockets, ports, or state.

Options:
  --user               Rootless per-user install & user service (default when run as non-root)
  --system             System-wide root install using purr-coexist.service (default when run as root)
  --cpus N             Cap purr's node CPU allocation to N threads (default: auto-detect host CPUs)
  --mem SIZE           Cap purr's node memory, e.g. 16G or 16384M (default: auto-detect host RAM)
  --gpus N             Advertise N NVIDIA GPUs to purr (default: auto-detect, 0 offers none)
  --shards N           Configure N shares across purr's GPUs (e.g. 96)
  --cluster NAME       ClusterName in coexist.toml (default: purr-coexist)
  --version VERSION    Install a specific release version (e.g. 0.2.2; defaults to latest release)
  --package FILE       Install from a local .tar.gz, .deb, .rpm, .pkg.tar.zst, or .apk
  --prefix DIR         Install prefix (default: ~/.local for --user, /usr/local for --system tarball)
  --links-dir DIR      Isolated directory for purr's Slurm command links
  --config FILE        Path for generated coexist.toml
  --state-dir DIR      Dedicated purr state/WAL directory
  --run-dir DIR        Dedicated purr Unix socket directory (sets PURR_RUN_DIR in wrappers)
  --no-systemd         Start daemon directly in background without registering a systemd unit
  --no-start           Install files and config without starting the daemon
  --no-self-test       Skip the post-start smoke job
  --dry-run            Print planned paths and coexistence setup without modifying anything
  -h, --help           Show this help and exit

Examples:
  # Zero-root user install alongside system Slurm:
  sh install-coexist.sh --user --cpus 8 --mem 16G

  # System-wide root install with full cgroup v2 + GPU device fencing beside Slurm:
  sudo sh install-coexist.sh --system --cpus 16 --mem 32G --gpus 1 --shards 96

  # Afterwards:
  squeue                                  # still talks to Slurm
  purr run --cpus 2 --mem 2G --time 5m -- hostname   # runs on purr
  with-purr sbatch train.sh               # runs an unmodified #SBATCH script on purr
  . ~/.local/share/purr/activate          # switches current shell's sbatch/srun/squeue to purr
EOF
}

log_section() { printf '==> %s\n' "$*"; }
log_step()    { printf '  -> %s\n' "$*"; }
log_ok()      { printf '  [ok] %s\n' "$*"; }
log_warn()    { printf '  [warn] %s\n' "$*" >&2; }
log_err()     { printf '  [err ] %s\n' "$*" >&2; }
log_note()    { printf '       %s\n' "$*"; }
die()         { log_err "$*"; exit 1; }

have() { command -v "$1" >/dev/null 2>&1; }

parse_mem_mb() {
    raw="$1"
    case "$raw" in
        *[Gg])
            num="${raw%[Gg]}"
            case "$num" in ''|*[!0-9]*) die "invalid --mem value '$raw' (use e.g. 16G or 16384M)" ;; esac
            printf '%s\n' "$((num * 1024))"
            ;;
        *[Mm])
            num="${raw%[Mm]}"
            case "$num" in ''|*[!0-9]*) die "invalid --mem value '$raw' (use e.g. 16G or 16384M)" ;; esac
            printf '%s\n' "$num"
            ;;
        *)
            case "$raw" in ''|*[!0-9]*) die "invalid --mem value '$raw' (use e.g. 16G or 16384M)" ;; esac
            printf '%s\n' "$raw"
            ;;
    esac
}

require_uint() {
    flag_name="$1"
    val="$2"
    case "$val" in
        ''|*[!0-9]*) die "$flag_name expects a non-negative integer, got '$val'" ;;
    esac
}

while [ $# -gt 0 ]; do
    case "$1" in
        --user) MODE="user" ;;
        --system) MODE="system" ;;
        --no-systemd) USE_SYSTEMD=0 ;;
        --no-start) START_DAEMON=0 ;;
        --no-self-test) SELF_TEST=0 ;;
        --dry-run) DRY_RUN=1 ;;
        --cpus)
            [ $# -ge 2 ] || die "--cpus requires an integer"
            require_uint "--cpus" "$2"
            [ "$2" -ge 1 ] || die "--cpus must be >= 1"
            SLICE_CPUS="$2"
            shift
            ;;
        --cpus=*)
            val="${1#*=}"
            require_uint "--cpus" "$val"
            [ "$val" -ge 1 ] || die "--cpus must be >= 1"
            SLICE_CPUS="$val"
            ;;
        --mem)
            [ $# -ge 2 ] || die "--mem requires a size (e.g. 16G or 16384M)"
            SLICE_MEM=$(parse_mem_mb "$2")
            shift
            ;;
        --mem=*)
            SLICE_MEM=$(parse_mem_mb "${1#*=}")
            ;;
        --gpus)
            [ $# -ge 2 ] || die "--gpus requires an integer"
            require_uint "--gpus" "$2"
            SLICE_GPUS="$2"
            shift
            ;;
        --gpus=*)
            val="${1#*=}"
            require_uint "--gpus" "$val"
            SLICE_GPUS="$val"
            ;;
        --shards)
            [ $# -ge 2 ] || die "--shards requires an integer"
            require_uint "--shards" "$2"
            SLICE_SHARDS="$2"
            shift
            ;;
        --shards=*)
            val="${1#*=}"
            require_uint "--shards" "$val"
            SLICE_SHARDS="$val"
            ;;
        --cluster)
            [ $# -ge 2 ] || die "--cluster requires a name"
            CLUSTER_NAME="$2"
            shift
            ;;
        --cluster=*) CLUSTER_NAME="${1#*=}" ;;
        --version)
            [ $# -ge 2 ] || die "--version requires a value"
            VERSION="${2#v}"
            shift
            ;;
        --version=*) VERSION="${1#*=}"; VERSION="${VERSION#v}" ;;
        --package)
            [ $# -ge 2 ] || die "--package requires a file path"
            PACKAGE="$2"
            shift
            ;;
        --package=*) PACKAGE="${1#*=}" ;;
        --prefix)
            [ $# -ge 2 ] || die "--prefix requires a directory"
            PREFIX="$2"
            shift
            ;;
        --prefix=*) PREFIX="${1#*=}" ;;
        --links-dir)
            [ $# -ge 2 ] || die "--links-dir requires a directory"
            LINKS_DIR="$2"
            shift
            ;;
        --links-dir=*) LINKS_DIR="${1#*=}" ;;
        --config)
            [ $# -ge 2 ] || die "--config requires a file path"
            CONFIG_FILE="$2"
            shift
            ;;
        --config=*) CONFIG_FILE="${1#*=}" ;;
        --state-dir)
            [ $# -ge 2 ] || die "--state-dir requires a directory"
            STATE_DIR="$2"
            shift
            ;;
        --state-dir=*) STATE_DIR="${1#*=}" ;;
        --run-dir)
            [ $# -ge 2 ] || die "--run-dir requires a directory"
            RUN_DIR="$2"
            shift
            ;;
        --run-dir=*) RUN_DIR="${1#*=}" ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (run with --help for usage)"
            ;;
    esac
    shift
done

IS_ROOT=0
if [ "$(id -u)" -eq 0 ]; then
    IS_ROOT=1
fi

if [ "$MODE" = "auto" ]; then
    if [ "$IS_ROOT" -eq 1 ]; then
        MODE="system"
    else
        MODE="user"
    fi
fi

if [ "$MODE" = "user" ] && [ "$IS_ROOT" -eq 1 ]; then
    die "--user mode must be run as an ordinary user, not root (use --system for a root install)"
fi

as_root() {
    if [ "$IS_ROOT" -eq 1 ]; then
        "$@"
    elif have sudo; then
        sudo "$@"
    else
        die "--system mode requires root privileges (run with sudo or use --user)"
    fi
}

maybe_root() {
    if [ "$MODE" = "system" ]; then
        as_root "$@"
    else
        "$@"
    fi
}

fetch() {
    if have curl; then
        curl -fsSL --proto '=https' "$1"
    elif have wget; then
        wget -qO- "$1"
    else
        die "curl or wget is required to download purr releases"
    fi
}

fetch_to() {
    if have curl; then
        curl -fsSL --proto '=https' -o "$2" "$1"
    elif have wget; then
        wget -qO "$2" "$1"
    else
        die "curl or wget is required to download purr releases"
    fi
}

verify_sha256() {
    sums_file="$1"
    asset_name="$2"
    asset_dir="$3"
    expected_line=$(grep " ${asset_name}\$" "$sums_file" || true)
    [ -n "$expected_line" ] || die "SHA256SUMS does not list $asset_name"
    (
        cd "$asset_dir"
        if have sha256sum; then
            printf '%s\n' "$expected_line" | sha256sum -c - >/dev/null 2>&1
        elif have shasum; then
            printf '%s\n' "$expected_line" | shasum -a 256 -c - >/dev/null 2>&1
        else
            die "neither sha256sum nor shasum is available to verify download integrity"
        fi
    ) || die "SHA-256 verification failed for $asset_name"
}

needs_musl() {
    if [ "${PURR_LIBC:-}" = "musl" ]; then
        return 0
    fi
    if [ -f /etc/alpine-release ]; then
        return 0
    fi
    if ! have ldd; then
        return 0
    fi
    ldd_out=$(ldd --version 2>&1 || true)
    case "$ldd_out" in
        *musl*) return 0 ;;
    esac
    glibc_ver=$(printf '%s\n' "$ldd_out" | sed -n '1s/.* \([0-9][0-9]*\.[0-9][0-9]*\)$/\1/p')
    case "$glibc_ver" in
        2.[0-9]|2.1[0-9]|2.2[0-7]) return 0 ;;
    esac
    return 1
}

resolve_version() {
    if [ -n "$VERSION" ]; then
        return 0
    fi
    if [ -n "$PACKAGE" ]; then
        VERSION="local"
        return 0
    fi
    latest_json=$(fetch "$API_LATEST")
    VERSION=$(printf '%s\n' "$latest_json" | sed -n 's/.*"tag_name": *"v\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$VERSION" ] || die "could not determine latest release version; pass --version VERSION"
}

systemd_active() {
    [ -d /run/systemd/system ] && have systemctl && systemctl is-active --quiet "$1" 2>/dev/null
}

# Compute separate defaults for the system and user installations.
if [ "$MODE" = "system" ]; then
    [ -n "$PREFIX" ] || PREFIX="/usr/local"
    [ -n "$LINKS_DIR" ] || LINKS_DIR="$PREFIX/lib/purr/slurm-bin"
    [ -n "$CONFIG_FILE" ] || CONFIG_FILE="/etc/purr/coexist.toml"
    [ -n "$STATE_DIR" ] || STATE_DIR="/var/lib/purr-coexist"
    [ -n "$RUN_DIR" ] || RUN_DIR="/run/purr"
    ACTIVATE_FILE="/etc/purr/activate"
else
    [ -n "$PREFIX" ] || PREFIX="$HOME/.local"
    [ -n "$LINKS_DIR" ] || LINKS_DIR="$PREFIX/lib/purr/slurm-bin"
    [ -n "$CONFIG_FILE" ] || CONFIG_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/purr/coexist.toml"
    [ -n "$STATE_DIR" ] || STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/purr-coexist"
    if [ -z "$RUN_DIR" ]; then
        # If a root /run/purr daemon already listens on this host, isolate the user socket dir automatically.
        if [ -S /run/purr/ctl.sock ] || [ -S /run/purr/node.sock ]; then
            RUN_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/purr-coexist"
        else
            RUN_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/purr"
        fi
    fi
    ACTIVATE_FILE="${XDG_DATA_HOME:-$HOME/.local/share}/purr/activate"
fi

# Wrappers and services may run in a different working directory from the installer.
case "$PREFIX" in /*) ;; *) PREFIX="$PWD/$PREFIX" ;; esac
case "$LINKS_DIR" in /*) ;; *) LINKS_DIR="$PWD/$LINKS_DIR" ;; esac
case "$CONFIG_FILE" in /*) ;; *) CONFIG_FILE="$PWD/$CONFIG_FILE" ;; esac
case "$STATE_DIR" in /*) ;; *) STATE_DIR="$PWD/$STATE_DIR" ;; esac
case "$RUN_DIR" in /*) ;; *) RUN_DIR="$PWD/$RUN_DIR" ;; esac
WRAPPER_BIN="$PREFIX/bin/with-purr"

# Refuse shared command directories, including aliases via symlinks or a trailing slash.
case "$LINKS_DIR" in
    *:*) die "--links-dir cannot contain the PATH separator ':'" ;;
esac
check_links_dir() {
    if [ "$LINKS_DIR" = "$1" ] || { [ -d "$LINKS_DIR" ] && [ -d "$1" ] &&
        [ "$(CDPATH='' cd -P "$LINKS_DIR" && pwd)" = "$(CDPATH='' cd -P "$1" && pwd)" ]; }; then
        die "--links-dir '$LINKS_DIR' would shadow Slurm's commands. Choose an isolated directory."
    fi
}
for dir in /bin /usr/bin /usr/local/bin "$HOME/.local/bin" "$PREFIX/bin"; do
    check_links_dir "$dir"
done
remaining_path="$PATH:"
while [ -n "$remaining_path" ]; do
    dir=${remaining_path%%:*}
    remaining_path=${remaining_path#*:}
    check_links_dir "${dir:-.}"
done

install_tarball() {
    tarball="$1"
    extract_dir="$WORK_DIR/unpack"
    mkdir -p "$extract_dir"
    tar -xzf "$tarball" -C "$extract_dir"
    src_dir=$(find "$extract_dir" -mindepth 1 -maxdepth 1 -type d | head -n 1)
    [ -n "$src_dir" ] && [ -f "$src_dir/purr" ] || die "expected a release archive with a top-level directory containing purr"

    maybe_root mkdir -p "$PREFIX/bin"
    for prog in purr purr-daemon; do
        if [ -f "$src_dir/$prog" ]; then
            maybe_root cp "$src_dir/$prog" "$PREFIX/bin/.$prog.new"
            maybe_root chmod 755 "$PREFIX/bin/.$prog.new"
            maybe_root mv "$PREFIX/bin/.$prog.new" "$PREFIX/bin/$prog"
        fi
    done
    if [ -d "$src_dir/lib" ]; then
        maybe_root mkdir -p "$PREFIX/lib/purr"
        for shlib in "$src_dir"/lib/libpmi*.so; do
            if [ -f "$shlib" ]; then
                maybe_root cp "$shlib" "$PREFIX/lib/purr/"
                maybe_root chmod 755 "$PREFIX/lib/purr/$(basename "$shlib")"
            fi
        done
    fi
    if [ -f "$src_dir/man/purr.1" ]; then
        maybe_root mkdir -p "$PREFIX/share/man/man1"
        maybe_root cp "$src_dir/man/purr.1" "$PREFIX/share/man/man1/purr.1"
    fi
    if [ -d "$src_dir/completions" ]; then
        maybe_root mkdir -p \
            "$PREFIX/share/bash-completion/completions" \
            "$PREFIX/share/zsh/site-functions" \
            "$PREFIX/share/fish/vendor_completions.d"
        [ ! -f "$src_dir/completions/purr.bash" ] || \
            maybe_root cp "$src_dir/completions/purr.bash" "$PREFIX/share/bash-completion/completions/purr"
        [ ! -f "$src_dir/completions/_purr" ] || \
            maybe_root cp "$src_dir/completions/_purr" "$PREFIX/share/zsh/site-functions/_purr"
        [ ! -f "$src_dir/completions/purr.fish" ] || \
            maybe_root cp "$src_dir/completions/purr.fish" "$PREFIX/share/fish/vendor_completions.d/purr.fish"
    fi
    PURR_BIN="$PREFIX/bin/purr"
}

install_purr_binaries() {
    os_s=$(uname -s)
    arch_m=$(uname -m)

    if [ -n "$PACKAGE" ]; then
        [ -f "$PACKAGE" ] || die "package file not found: $PACKAGE"
        case "$PACKAGE" in
            *.tar.gz) ;;
            *.deb|*.rpm|*.pkg.tar.zst|*.apk)
                [ "$MODE" = system ] || die "OS packages require --system. Use a .tar.gz for --user."
                ;;
            *) die "unsupported package format: $PACKAGE" ;;
        esac
        if [ "$DRY_RUN" -eq 1 ]; then
            log_note "[dry-run] would install purr from $PACKAGE"
            return 0
        fi
        case "$PACKAGE" in
            /*) ;;
            *) PACKAGE="$PWD/$PACKAGE" ;;
        esac
        case "$PACKAGE" in
            *.tar.gz)
                install_tarball "$PACKAGE"
                ;;
            *.deb)
                if have apt-get; then
                    as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y --reinstall --allow-downgrades "$PACKAGE" >/dev/null
                else
                    as_root dpkg -i "$PACKAGE" >/dev/null
                fi
                PURR_BIN="/usr/bin/purr"
                ;;
            *.rpm)
                if have dnf; then
                    as_root dnf install -y "$PACKAGE" >/dev/null
                elif have zypper; then
                    as_root zypper --non-interactive install --allow-unsigned-rpm "$PACKAGE" >/dev/null
                elif have yum; then
                    as_root yum localinstall -y "$PACKAGE" >/dev/null
                else
                    as_root rpm -Uvh --replacepkgs --nosignature "$PACKAGE" >/dev/null
                fi
                PURR_BIN="/usr/bin/purr"
                ;;
            *.pkg.tar.zst)
                as_root pacman -U --noconfirm "$PACKAGE" >/dev/null
                PURR_BIN="/usr/bin/purr"
                ;;
            *.apk)
                as_root apk add --allow-untrusted "$PACKAGE" >/dev/null
                PURR_BIN="/usr/bin/purr"
                ;;
        esac
        log_ok "$("$PURR_BIN" version) installed ($PURR_BIN)"
        return 0
    fi

    case "${os_s}-${arch_m}" in
        Linux-x86_64)
            if needs_musl; then platform="linux-x86_64-musl"; else platform="linux-x86_64"; fi
            ;;
        Linux-aarch64|Linux-arm64)
            if needs_musl; then platform="linux-aarch64-musl"; else platform="linux-aarch64"; fi
            ;;
        Linux-ppc64le) platform="linux-ppc64le" ;;
        Linux-riscv64) platform="linux-riscv64" ;;
        Darwin-*) platform="macos" ;;
        *) die "no prebuilt release archive for ${os_s}-${arch_m}" ;;
    esac

    asset="purr-${VERSION}-${platform}.tar.gz"
    if [ "$DRY_RUN" -eq 1 ]; then
        log_note "[dry-run] would download and SHA-256 verify $asset into $PREFIX/bin"
        PURR_BIN="$PREFIX/bin/purr"
        return 0
    fi

    log_step "Downloading $asset and SHA256SUMS (purr v$VERSION)"
    fetch_to "$REPOSITORY/releases/download/v$VERSION/$asset" "$WORK_DIR/$asset"
    fetch_to "$REPOSITORY/releases/download/v$VERSION/SHA256SUMS" "$WORK_DIR/SHA256SUMS"
    verify_sha256 "$WORK_DIR/SHA256SUMS" "$asset" "$WORK_DIR"
    log_ok "Verified SHA-256 checksum for $asset"
    install_tarball "$WORK_DIR/$asset"
    log_ok "$("$PURR_BIN" version) installed ($PURR_BIN)"
}

write_coexist_config() {
    hw_line=$("$PURR_BIN" hardware -C 2>/dev/null | head -n 1 || true)
    node_name=$(printf '%s\n' "$hw_line" | sed -n 's/.*NodeName=\([^ ]*\).*/\1/p')
    det_cpus=$(printf '%s\n' "$hw_line" | sed -n 's/.*CPUs=\([0-9][0-9]*\).*/\1/p')
    det_sockets=$(printf '%s\n' "$hw_line" | sed -n 's/.*SocketsPerBoard=\([0-9][0-9]*\).*/\1/p')
    det_cores=$(printf '%s\n' "$hw_line" | sed -n 's/.*CoresPerSocket=\([0-9][0-9]*\).*/\1/p')
    det_threads=$(printf '%s\n' "$hw_line" | sed -n 's/.*ThreadsPerCore=\([0-9][0-9]*\).*/\1/p')
    det_mem=$(printf '%s\n' "$hw_line" | sed -n 's/.*RealMemory=\([0-9][0-9]*\).*/\1/p')
    det_gpus=$(printf '%s\n' "$hw_line" | sed -n 's/.*Gres=gpu:\([0-9][0-9]*\).*/\1/p')

    [ -n "$node_name" ] || node_name=$(hostname -s 2>/dev/null || hostname)
    [ -n "$det_cpus" ] || det_cpus=2
    [ -n "$det_sockets" ] || det_sockets=1
    [ -n "$det_cores" ] || det_cores="$det_cpus"
    [ -n "$det_threads" ] || det_threads=1
    [ -n "$det_mem" ] || det_mem=2048
    [ -n "$det_gpus" ] || det_gpus=0

    if [ -n "$SLICE_CPUS" ]; then
        cfg_cpus="$SLICE_CPUS"
        cfg_sockets=1
        cfg_cores="$SLICE_CPUS"
        cfg_threads=1
    else
        cfg_cpus="$det_cpus"
        cfg_sockets="$det_sockets"
        cfg_cores="$det_cores"
        cfg_threads="$det_threads"
    fi

    if [ -n "$SLICE_MEM" ]; then
        cfg_mem="$SLICE_MEM"
    else
        cfg_mem="$det_mem"
    fi

    if [ -n "$SLICE_GPUS" ]; then
        cfg_gpus="$SLICE_GPUS"
    else
        cfg_gpus="$det_gpus"
    fi

    if [ "$MODE" = "system" ]; then
        constrain_devices="true"
    else
        constrain_devices="false"
    fi

    tmp_cfg="$WORK_DIR/coexist.toml"
    {
        printf '# Generated by install-coexist.sh so purr runs alongside Slurm without conflict.\n'
        printf 'schema = 1\n\n'
        printf '[cluster]\n'
        printf 'ClusterName = "%s"\n' "$CLUSTER_NAME"
        printf 'SlurmctldHost = "localhost"\n'
        printf 'SelectTypeParameters = "CR_Core_Memory"\n'
        if [ "$cfg_gpus" -gt 0 ]; then
            if [ -n "$SLICE_SHARDS" ] && [ "$SLICE_SHARDS" -gt 0 ]; then
                printf 'GresTypes = ["gpu", "shard"]\n'
            else
                printf 'GresTypes = ["gpu"]\n'
            fi
        fi
        printf '\n[[nodes]]\n'
        printf 'NodeName = "%s"\n' "$node_name"
        printf 'CPUs = %s\n' "$cfg_cpus"
        printf 'Sockets = %s\n' "$cfg_sockets"
        printf 'CoresPerSocket = %s\n' "$cfg_cores"
        printf 'ThreadsPerCore = %s\n' "$cfg_threads"
        printf 'RealMemory = %s\n' "$cfg_mem"
        if [ "$cfg_gpus" -gt 0 ]; then
            if [ -n "$SLICE_SHARDS" ] && [ "$SLICE_SHARDS" -gt 0 ]; then
                printf 'Gres = ["gpu:%s", "shard:%s"]\n' "$cfg_gpus" "$SLICE_SHARDS"
            else
                printf 'Gres = ["gpu:%s"]\n' "$cfg_gpus"
            fi
        fi

        if [ "$cfg_gpus" -gt 0 ]; then
            idx=0
            while [ "$idx" -lt "$cfg_gpus" ]; do
                printf '\n[[gres]]\n'
                printf 'Name = "gpu"\n'
                printf 'File = "/dev/nvidia%s"\n' "$idx"
                idx=$((idx + 1))
            done
        fi

        printf '\n[[partitions]]\n'
        printf 'PartitionName = "main"\n'
        printf 'Nodes = "ALL"\n'
        printf 'Default = true\n'
        printf '\n[cgroup]\n'
        printf 'ConstrainCores = true\n'
        printf 'ConstrainRAMSpace = true\n'
        printf 'ConstrainDevices = %s\n' "$constrain_devices"
    } > "$tmp_cfg"

    if ! chk_out=$("$PURR_BIN" check --config "$tmp_cfg" 2>&1); then
        printf '%s\n' "$chk_out" >&2
        die "generated coexist.toml failed validation"
    fi

    cfg_parent=$(dirname "$CONFIG_FILE")
    maybe_root mkdir -p "$cfg_parent"
    maybe_root cp "$tmp_cfg" "$CONFIG_FILE"
    maybe_root chmod 644 "$CONFIG_FILE"
    log_ok "Validated and installed $CONFIG_FILE ($(printf '%s\n' "$chk_out" | tail -n 1))"
}

# Store literal paths in the generated scripts. Always select the coexistence
# socket even if the calling shell already has PURR_RUN_DIR set.
shell_literal() {
    printf "'"
    printf '%s' "$1" | sed "s/'/'\\\\''/g"
    printf "'"
}

write_target() {
    printf "PATH=%s:%s:\"\$PATH\"\n" "$(shell_literal "$LINKS_DIR")" "$(shell_literal "$(dirname "$PURR_BIN")")"
    printf 'SLURM_CONF=%s\n' "$(shell_literal "$CONFIG_FILE")"
    printf 'PURR_RUN_DIR=%s\n' "$(shell_literal "$RUN_DIR")"
    printf 'export PATH SLURM_CONF PURR_RUN_DIR\n'
}

write_wrappers_and_activation() {
    bin_dir=$(dirname "$WRAPPER_BIN")
    act_dir=$(dirname "$ACTIVATE_FILE")
    maybe_root mkdir -p "$bin_dir" "$act_dir" "$LINKS_DIR"
    maybe_root "$PURR_BIN" links "$LINKS_DIR"
    log_ok "Created isolated purr Slurm links in $LINKS_DIR (host Slurm commands untouched)"

    tmp_wrap="$WORK_DIR/with-purr"
    {
        printf '#!/bin/sh\nset -eu\n'
        write_target
        cat <<'WRAPPER'
if [ "$#" -eq 0 ]; then
    exec "${SHELL:-/bin/sh}"
fi
exec "$@"
WRAPPER
    } > "$tmp_wrap"
    maybe_root cp "$tmp_wrap" "$WRAPPER_BIN"
    maybe_root chmod 755 "$WRAPPER_BIN"
    log_ok "Installed command wrapper $WRAPPER_BIN"

    tmp_act="$WORK_DIR/activate"
    {
        cat <<'ACTIVATE'
# Source this file to select purr. Run purr_deactivate to restore the previous settings.
if [ "${_PURR_OLD_PATH+x}" != x ]; then
    _PURR_OLD_PATH=$PATH
    _PURR_HAD_CONF=${SLURM_CONF+x}
    _PURR_OLD_CONF=${SLURM_CONF-}
    _PURR_HAD_RUN_DIR=${PURR_RUN_DIR+x}
    _PURR_OLD_RUN_DIR=${PURR_RUN_DIR-}
fi
ACTIVATE
        write_target
        cat <<'DEACTIVATE'
purr_deactivate() {
    export PATH="$_PURR_OLD_PATH"
    if [ "$_PURR_HAD_CONF" = x ]; then
        export SLURM_CONF="$_PURR_OLD_CONF"
    else
        unset SLURM_CONF
    fi
    if [ "$_PURR_HAD_RUN_DIR" = x ]; then
        export PURR_RUN_DIR="$_PURR_OLD_RUN_DIR"
    else
        unset PURR_RUN_DIR
    fi
    unset _PURR_OLD_PATH _PURR_HAD_CONF _PURR_OLD_CONF _PURR_HAD_RUN_DIR _PURR_OLD_RUN_DIR
    unset -f purr_deactivate 2>/dev/null || true
    hash -r 2>/dev/null || true
}
hash -r 2>/dev/null || true
DEACTIVATE
    } > "$tmp_act"
    maybe_root cp "$tmp_act" "$ACTIVATE_FILE"
    maybe_root chmod 644 "$ACTIVATE_FILE"
    log_ok "Installed shell activation file $ACTIVATE_FILE"
}

start_coexist_service() {
    [ "$START_DAEMON" -eq 1 ] || { log_note "Skipping daemon startup (--no-start)"; return 0; }
    maybe_root mkdir -p "$STATE_DIR" "$STATE_DIR/spool"

    if [ "$MODE" = "system" ]; then
        if [ "$USE_SYSTEMD" -eq 1 ] && [ -d /run/systemd/system ] && have systemctl; then
            unit_file="/etc/systemd/system/purr-coexist.service"
            tmp_unit="$WORK_DIR/purr-coexist.service"
            {
                printf '# Coexistence service: runs purr alongside slurmctld/slurmd without systemd Conflicts.\n'
                printf '[Unit]\n'
                printf 'Description=purr workload manager (coexisting alongside Slurm)\n'
                printf 'Documentation=%s/tree/main/docs\n' "$REPOSITORY"
                printf 'After=network-online.target remote-fs.target\n'
                printf 'Wants=network-online.target\n\n'
                printf '[Service]\n'
                printf 'Type=notify\n'
                printf 'ExecStart=%s daemon --config=%s --state-dir=%s --spool-dir=%s/spool --run-dir=%s\n' \
                    "$PURR_BIN" "$CONFIG_FILE" "$STATE_DIR" "$STATE_DIR" "$RUN_DIR"
                printf "ExecReload=/bin/kill -HUP \$MAINPID\n"
                printf 'Restart=always\n'
                printf 'RestartSec=1\n'
                printf 'KillMode=process\n'
                printf 'Delegate=yes\n'
                printf 'DelegateSubgroup=daemon\n'
                if [ "$RUN_DIR" = "/run/purr" ]; then
                    printf 'RuntimeDirectory=purr\n'
                    printf 'RuntimeDirectoryMode=0755\n'
                    printf 'RuntimeDirectoryPreserve=restart\n'
                fi
                printf 'LimitNOFILE=524288\n'
                printf 'LimitMEMLOCK=infinity\n'
                printf 'LimitSTACK=infinity\n'
                printf 'TasksMax=infinity\n'
                printf 'OOMScoreAdjust=-900\n\n'
                printf '[Install]\n'
                printf 'WantedBy=multi-user.target\n'
            } > "$tmp_unit"
            as_root install -m 644 "$tmp_unit" "$unit_file"
            as_root mkdir -p "$RUN_DIR"
            as_root chmod 755 "$RUN_DIR"
            as_root systemctl daemon-reload
            as_root systemctl enable --now purr-coexist.service
            log_ok "Started system service purr-coexist.service"
        else
            as_root mkdir -p "$RUN_DIR"
            as_root chmod 755 "$RUN_DIR"
            # The child shell expands its positional arguments and records its background PID.
            # shellcheck disable=SC2016
            as_root sh -c 'nohup "$1" daemon --config="$2" --state-dir="$3" --spool-dir="$3/spool" --run-dir="$4" >"$3/daemon.log" 2>&1 & echo $! >"$3/daemon.pid"' \
                sh "$PURR_BIN" "$CONFIG_FILE" "$STATE_DIR" "$RUN_DIR"
            log_ok "Started background system purr daemon (PID $(cat "$STATE_DIR/daemon.pid"))"
        fi
    else
        mkdir -p "$RUN_DIR"
        chmod 700 "$RUN_DIR"
        if [ "$USE_SYSTEMD" -eq 1 ]; then
            user_unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
            mkdir -p "$user_unit_dir"
            cat > "$user_unit_dir/purr-coexist.service" <<EOF
# Rootless coexistence service: runs purr for one user without touching system Slurm.
[Unit]
Description=purr workload manager (user coexistence service)
Documentation=$REPOSITORY/tree/main/docs

[Service]
Type=notify
ExecStart=$PURR_BIN daemon --config=$CONFIG_FILE --state-dir=$STATE_DIR --spool-dir=$STATE_DIR/spool --run-dir=$RUN_DIR
ExecReload=/bin/kill -HUP \$MAINPID
Restart=always
RestartSec=1
KillMode=process
Delegate=yes
DelegateSubgroup=daemon

[Install]
WantedBy=default.target
EOF
        fi
        if [ "$USE_SYSTEMD" -eq 1 ] && have systemctl && systemctl --user show-environment >/dev/null 2>&1; then
            systemctl --user daemon-reload
            systemctl --user enable --now purr-coexist.service
            log_ok "Started rootless user service purr-coexist.service"
        else
            nohup "$PURR_BIN" daemon \
                --config="$CONFIG_FILE" \
                --state-dir="$STATE_DIR" \
                --spool-dir="$STATE_DIR/spool" \
                --run-dir="$RUN_DIR" \
                >"$STATE_DIR/daemon.log" 2>&1 &
            printf '%s\n' "$!" > "$STATE_DIR/daemon.pid"
            log_ok "Started rootless background purr daemon (PID $(cat "$STATE_DIR/daemon.pid"); log: $STATE_DIR/daemon.log)"
        fi
    fi

    # Wait up to 10s for the coexisting purr controller to report ready.
    ready=0
    i=0
    while [ "$i" -lt 50 ]; do
        if "$WRAPPER_BIN" sinfo -h -o %t 2>/dev/null | grep -qE '^(idle|mix|alloc|comp|drain|drng)'; then
            ready=1
            break
        fi
        sleep 0.2
        i=$((i + 1))
    done
    [ "$ready" -eq 1 ] || die "purr coexistence daemon did not report ready within 10s (check logs in $STATE_DIR or journalctl)"
}

verify_coexistence() {
    # 1. Verify Slurm daemons that were active before are STILL active.
    if [ "$SLURMCTLD_BEFORE" -eq 1 ]; then
        systemd_active slurmctld || die "coexistence check failed: slurmctld was active before and is no longer active"
        log_ok "Verified slurmctld.service is still active and undisturbed"
    fi
    if [ "$SLURMD_BEFORE" -eq 1 ]; then
        systemd_active slurmd || die "coexistence check failed: slurmd was active before and is no longer active"
        log_ok "Verified slurmd.service is still active and undisturbed"
    fi

    # 2. Verify host sbatch on default PATH was not hijacked.
    sbatch_after=$(command -v sbatch 2>/dev/null || true)
    if [ -n "$SBATCH_BEFORE" ] && [ "$sbatch_after" != "$SBATCH_BEFORE" ]; then
        die "coexistence check failed: default 'sbatch' changed from '$SBATCH_BEFORE' to '$sbatch_after'"
    fi
    if [ -n "$SBATCH_BEFORE" ]; then
        log_ok "Verified default PATH 'sbatch' still resolves to '$SBATCH_BEFORE'"
    fi

    # 3. Verify purr coexistence instance runs a test job cleanly.
    if [ "$START_DAEMON" -eq 1 ] && [ "$SELF_TEST" -eq 1 ] && [ "$(uname -s)" = "Linux" ]; then
        # Expand the cluster name inside the job.
        # shellcheck disable=SC2016
        got=$("$WRAPPER_BIN" purr run --cpus 1 --mem 128M --time 2m --name coexist-selftest -- sh -c 'echo ok:$SLURM_CLUSTER_NAME' 2>&1 | tail -n 1)
        [ "$got" = "ok:$CLUSTER_NAME" ] || die "coexistence smoke job failed (expected 'ok:$CLUSTER_NAME', got '$got')"
        log_ok "Verified job execution on purr cluster '$CLUSTER_NAME' alongside host scheduler"
    fi
}

WORK_DIR=$(mktemp -d)
trap 'rm -rf "$WORK_DIR"' EXIT INT TERM

log_section "purr side-by-side coexistence installer (mode: $MODE)"
resolve_version

SLURMCTLD_BEFORE=0
SLURMD_BEFORE=0
systemd_active slurmctld && SLURMCTLD_BEFORE=1
systemd_active slurmd && SLURMD_BEFORE=1
SBATCH_BEFORE=$(command -v sbatch 2>/dev/null || true)

if [ "$DRY_RUN" -eq 1 ]; then
    log_note "[dry-run] Mode:            $MODE"
    log_note "[dry-run] Version:         $VERSION"
    log_note "[dry-run] Binary prefix:   $PREFIX"
    log_note "[dry-run] Slurm links dir: $LINKS_DIR (off default PATH so host Slurm stays default)"
    log_note "[dry-run] Wrapper script:  $WRAPPER_BIN"
    log_note "[dry-run] Shell activate:  $ACTIVATE_FILE"
    log_note "[dry-run] Config file:     $CONFIG_FILE (ClusterName=$CLUSTER_NAME)"
    log_note "[dry-run] State directory: $STATE_DIR"
    log_note "[dry-run] Socket run dir:  $RUN_DIR"
    log_note "[dry-run] Host Slurm now:  slurmctld_active=$SLURMCTLD_BEFORE, slurmd_active=$SLURMD_BEFORE, sbatch=${SBATCH_BEFORE:-none}"
    install_purr_binaries
    exit 0
fi

# Never take over another daemon's sockets or signal a process from a stale PID file.
if [ "$START_DAEMON" -eq 1 ] && [ "$(uname -s)" = Linux ]; then
    if [ -S "$RUN_DIR/ctl.sock" ] || [ -S "$RUN_DIR/node.sock" ]; then
        die "purr sockets already exist in $RUN_DIR. Choose another --run-dir or inspect the existing daemon."
    fi
    if [ -f "$STATE_DIR/daemon.pid" ]; then
        old_pid=$(cat "$STATE_DIR/daemon.pid")
        case "$old_pid" in
            ''|*[!0-9]*|0) die "check the invalid PID file $STATE_DIR/daemon.pid before starting" ;;
        esac
        if maybe_root kill -0 "$old_pid" 2>/dev/null; then
            die "PID $old_pid from $STATE_DIR/daemon.pid is still running. Inspect it before starting."
        fi
    fi
fi
if [ "$MODE" = system ]; then
    case "$PACKAGE" in
        *.deb|*.rpm|*.pkg.tar.zst|*.apk)
            for unit in purr purr-ctld purr-node purr-login; do
                if systemd_active "$unit.service"; then
                    die "a package upgrade may restart $unit.service. Choose a separate tarball installation."
                fi
            done
            ;;
    esac
fi

PURR_BIN=""
install_purr_binaries

if [ "$(uname -s)" = "Darwin" ]; then
    maybe_root mkdir -p "$LINKS_DIR"
    maybe_root "$PURR_BIN" links "$LINKS_DIR"
    log_ok "Installed macOS client at $PURR_BIN and isolated Slurm links at $LINKS_DIR"
    exit 0
fi

write_coexist_config
write_wrappers_and_activation
start_coexist_service
verify_coexistence

if [ "$START_DAEMON" -eq 0 ]; then
    log_section "Coexistence files installed. No daemon started."
    exit 0
fi

log_section "Slurm + purr coexistence ready"
cat <<EOF
  Host sbatch (unchanged):
    ${SBATCH_BEFORE:-not installed on default PATH}

  Coexisting purr commands:
    $WRAPPER_BIN purr queue
    $WRAPPER_BIN purr run --cpus 2 --mem 2G --time 10m -- hostname
    $WRAPPER_BIN sbatch your_slurm_job.sh
    $WRAPPER_BIN squeue

  Switch an interactive shell to purr (and back to Slurm):
    . $ACTIVATE_FILE
    squeue                  # talks to purr ($CLUSTER_NAME)
    purr_deactivate         # restores host Slurm
EOF
case ":$PATH:" in
    *":$(dirname "$PURR_BIN"):"*) ;;
    *) log_warn "$(dirname "$PURR_BIN") is not in your current PATH; add 'export PATH=$(dirname "$PURR_BIN"):\$PATH'" ;;
esac
