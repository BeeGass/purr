#!/bin/sh
# install-transition.sh — Install purr and automatically transition from Slurm if present.
#
# Available from GitHub:
#   curl -fsSL https://raw.githubusercontent.com/BeeGass/purr/main/install-transition.sh -o install-transition.sh
#   sh install-transition.sh --wait
#
# What it does:
#   1. Downloads and SHA-256 verifies the matching purr release package (.deb, .rpm, .pkg.tar.zst,
#      .apk, or .tar.gz archive; static musl fallback on older glibc; client install on macOS).
#   2. If Slurm is installed or running on this Linux host:
#        - Validates /etc/slurm/slurm.conf with `purr check` BEFORE touching running Slurm.
#        - Drains and waits (--wait), requeues batch jobs (--now), or refuses to proceed
#          after installation if running jobs are detected (default).
#        - Exports and transfers Slurm's accounting database & scheduler state into purr's standard:
#            * Accounts, associations, users, QOS, fairshare & TRES limits (`sacctmgr dump` -> `sacctmgr -i load`)
#            * Historical job & step accounting (`sacct -P` -> `purr import-slurm` Format-7 store + `purr replay` PSV)
#            * Active/future reservations (`scontrol show reservation` -> `scontrol create reservation`)
#            * Recurring `scrontab` schedules (`scrontab -l` -> `scrontab`)
#            * Waiting/held batch jobs (script, environment, dependencies, `JobHeldUser` holds)
#            * Daemon logs -> `/var/log/purr/from-slurm/` & user job logs -> `~/.local/state/purr/logs/<cluster>/slurm/`
#              (while preserving all original log files in place so existing paths never break).
#        - Updates FirstJobId in slurm.conf above Slurm's highest job ID so log filenames never collide.
#        - Stops Slurm daemons. Package removal is optional and follows the transfer.
#   3. Creates Slurm drop-in links (`purr links /usr/local/bin`), starts the purr systemd service,
#      verifies cgroup CPU/RAM/GPU isolation + `purr doctor`, and replays saved pending/held jobs.
#
# Review the archive and queue before retrying an interrupted cutover.
set -eu

REPOSITORY="${PURR_REPOSITORY:-https://github.com/BeeGass/purr}"
API_LATEST="${PURR_API_LATEST:-https://api.github.com/repos/BeeGass/purr/releases/latest}"
VERSION="${PURR_VERSION:-${VERSION:-}}"
PACKAGE=""
HOW="ask"
PURGE_SLURM=0
SKIP_JOBS=0
DRY_RUN=0
SELF_TEST=1
ROLE="auto"
LINKS_DIR=""
PREFIX=""
SLURM_CONF_PATH="${SLURM_CONF:-/etc/slurm/slurm.conf}"
SAVE_DIR=""

usage() {
    cat <<'EOF'
usage: sh install-transition.sh [OPTIONS]

Installs purr from verified GitHub releases and automatically transitions the host
from Slurm to purr if Slurm is present (or configures purr fresh if Slurm is absent).

Options:
  --wait               If Slurm has running jobs, drain and wait for them to finish before switching
  --now                If Slurm has running jobs, requeue batch jobs under purr and end srun sessions
  --skip-jobs          Skip capture and resubmission of waiting/held Slurm batch jobs
  --purge-slurm        Remove Slurm/Munge packages after cutover. Back up state and logs first.
  --version VERSION    Install a specific release version (e.g. 0.2.1; defaults to latest release)
  --package FILE       Install from a local .deb, .rpm, .pkg.tar.zst, .apk, or .tar.gz
  --links-dir DIR      Where `purr links` places sbatch/srun/squeue/... (default: /usr/local/bin)
  --prefix DIR         Install prefix for tarball/macOS installs (default: /usr/local or ~/.local)
  --slurm-conf FILE    Path to slurm.conf (default: $SLURM_CONF or /etc/slurm/slurm.conf)
  --save-dir DIR       Where migrated Slurm jobs & sacct history are archived
  --role ROLE          Systemd role: auto, single, ctld, node, or login (default: auto)
  --no-self-test       Skip post-start cgroup/accounting verification jobs
  --dry-run            Inspect host & Slurm state and print planned actions without modifying anything
  -h, --help           Show this help and exit

Examples:
  # Inspect what a transition would do without changing anything:
  sh install-transition.sh --dry-run

  # Drain running Slurm jobs, wait for them to finish, migrate pending/held jobs, and switch to purr:
  sh install-transition.sh --wait

  # Full permanent cutover that also uninstalls Slurm and Munge packages:
  sh install-transition.sh --wait --purge-slurm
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

while [ $# -gt 0 ]; do
    case "$1" in
        --wait) HOW="wait" ;;
        --now) HOW="now" ;;
        --skip-jobs) SKIP_JOBS=1 ;;
        --purge-slurm) PURGE_SLURM=1 ;;
        --no-self-test) SELF_TEST=0 ;;
        --dry-run) DRY_RUN=1 ;;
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
        --links-dir)
            [ $# -ge 2 ] || die "--links-dir requires a directory"
            LINKS_DIR="$2"
            shift
            ;;
        --links-dir=*) LINKS_DIR="${1#*=}" ;;
        --prefix)
            [ $# -ge 2 ] || die "--prefix requires a directory"
            PREFIX="$2"
            shift
            ;;
        --prefix=*) PREFIX="${1#*=}" ;;
        --slurm-conf)
            [ $# -ge 2 ] || die "--slurm-conf requires a file path"
            SLURM_CONF_PATH="$2"
            shift
            ;;
        --slurm-conf=*) SLURM_CONF_PATH="${1#*=}" ;;
        --save-dir)
            [ $# -ge 2 ] || die "--save-dir requires a directory"
            SAVE_DIR="$2"
            shift
            ;;
        --save-dir=*) SAVE_DIR="${1#*=}" ;;
        --role)
            [ $# -ge 2 ] || die "--role requires one of: auto, single, ctld, node, login"
            ROLE="$2"
            shift
            ;;
        --role=*) ROLE="${1#*=}" ;;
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

case "$ROLE" in
    auto|single|ctld|node|login) ;;
    *) die "invalid --role '$ROLE' (expected auto, single, ctld, node, or login)" ;;
esac

IS_ROOT=0
if [ "$(id -u)" -eq 0 ]; then
    IS_ROOT=1
fi

as_root() {
    if [ "$IS_ROOT" -eq 1 ]; then
        "$@"
    elif have sudo; then
        sudo "$@"
    else
        die "root privileges are required for '$*' (run as root or install sudo)"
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

# Locate an authentic Slurm binary (ignoring symlinks that already resolve to purr).
find_real_slurm_bin() {
    cmd_name="$1"
    for dir in /usr/bin /usr/sbin /bin /sbin /opt/slurm/bin /opt/slurm/sbin; do
        cand="$dir/$cmd_name"
        if [ -x "$cand" ]; then
            if [ -L "$cand" ]; then
                target=$(readlink "$cand" 2>/dev/null || true)
                case "$target" in
                    *purr*) continue ;;
                esac
            fi
            out=$("$cand" --version 2>/dev/null || true)
            case "$out" in
                *purr*) continue ;;
            esac
            printf '%s\n' "$cand"
            return 0
        fi
    done
    return 1
}

systemd_active() {
    [ -d /run/systemd/system ] && have systemctl && systemctl is-active --quiet "$1" 2>/dev/null
}

default_save_dir() {
    if [ -n "$SAVE_DIR" ]; then
        printf '%s\n' "$SAVE_DIR"
        return 0
    fi
    if [ "$IS_ROOT" -eq 0 ] && [ -n "${HOME:-}" ]; then
        printf '%s\n' "${XDG_STATE_HOME:-$HOME/.local/state}/purr/from-slurm"
        return 0
    fi
    if [ -n "${SUDO_USER:-}" ] && [ "${SUDO_USER}" != "root" ]; then
        sudo_home=$(awk -F: -v u="$SUDO_USER" '$1 == u {print $6}' /etc/passwd 2>/dev/null || true)
        if [ -n "$sudo_home" ] && [ -d "$sudo_home" ]; then
            printf '%s\n' "$sudo_home/.local/state/purr/from-slurm"
            return 0
        fi
    fi
    printf '%s\n' "/var/lib/purr/from-slurm"
}

install_tarball_into_prefix() {
    tarball="$1"
    dest_prefix="$2"
    use_root="$3"
    extract_dir="$WORK_DIR/unpack"
    mkdir -p "$extract_dir"
    tar -xzf "$tarball" -C "$extract_dir"
    src_dir=$(find "$extract_dir" -mindepth 1 -maxdepth 1 -type d | head -n 1)
    [ -n "$src_dir" ] || die "archive $tarball did not unpack a top-level directory"

    run_cmd=""
    if [ "$use_root" -eq 1 ]; then
        run_cmd="as_root"
    fi

    $run_cmd mkdir -p "$dest_prefix/bin"
    for prog in purr purr-daemon; do
        if [ -f "$src_dir/$prog" ]; then
            $run_cmd cp "$src_dir/$prog" "$dest_prefix/bin/.$prog.new"
            $run_cmd chmod 755 "$dest_prefix/bin/.$prog.new"
            $run_cmd mv "$dest_prefix/bin/.$prog.new" "$dest_prefix/bin/$prog"
        fi
    done
    if [ -d "$src_dir/lib" ]; then
        $run_cmd mkdir -p "$dest_prefix/lib/purr"
        for shlib in "$src_dir"/lib/libpmi*.so; do
            if [ -f "$shlib" ]; then
                $run_cmd cp "$shlib" "$dest_prefix/lib/purr/"
                $run_cmd chmod 755 "$dest_prefix/lib/purr/$(basename "$shlib")"
            fi
        done
    fi
    if [ -f "$src_dir/man/purr.1" ]; then
        $run_cmd mkdir -p "$dest_prefix/share/man/man1"
        $run_cmd cp "$src_dir/man/purr.1" "$dest_prefix/share/man/man1/purr.1"
    fi
    if [ -d "$src_dir/completions" ]; then
        $run_cmd mkdir -p \
            "$dest_prefix/share/bash-completion/completions" \
            "$dest_prefix/share/zsh/site-functions" \
            "$dest_prefix/share/fish/vendor_completions.d"
        [ ! -f "$src_dir/completions/purr.bash" ] || \
            $run_cmd cp "$src_dir/completions/purr.bash" "$dest_prefix/share/bash-completion/completions/purr"
        [ ! -f "$src_dir/completions/_purr" ] || \
            $run_cmd cp "$src_dir/completions/_purr" "$dest_prefix/share/zsh/site-functions/_purr"
        [ ! -f "$src_dir/completions/purr.fish" ] || \
            $run_cmd cp "$src_dir/completions/purr.fish" "$dest_prefix/share/fish/vendor_completions.d/purr.fish"
    fi
    if [ "$use_root" -eq 1 ] && [ -d "$src_dir/systemd" ] && [ -d /etc/systemd/system ]; then
        for unit in purr.service purr-ctld.service purr-node.service purr-login.service; do
            if [ -f "$src_dir/systemd/$unit" ]; then
                sed "s|^ExecStart=purr |ExecStart=$dest_prefix/bin/purr |" "$src_dir/systemd/$unit" > "$WORK_DIR/$unit"
                as_root install -m 644 "$WORK_DIR/$unit" "/etc/systemd/system/$unit"
            fi
        done
    fi
}

install_local_or_remote_purr() {
    os_s=$(uname -s)
    arch_m=$(uname -m)

    if [ "$os_s" = "Darwin" ]; then
        [ -n "$PREFIX" ] || { if [ "$IS_ROOT" -eq 1 ]; then PREFIX="/usr/local"; else PREFIX="$HOME/.local"; fi; }
        [ -n "$LINKS_DIR" ] || LINKS_DIR="$PREFIX/bin"
        if [ "$DRY_RUN" -eq 1 ]; then
            log_note "[dry-run] would install purr $VERSION macOS client into $PREFIX/bin and create links in $LINKS_DIR"
            return 0
        fi
        if [ -n "$PACKAGE" ]; then
            install_tarball_into_prefix "$PACKAGE" "$PREFIX" "$IS_ROOT"
        else
            asset="purr-${VERSION}-macos.tar.gz"
            log_step "Downloading $asset and SHA256SUMS"
            fetch_to "$REPOSITORY/releases/download/v$VERSION/$asset" "$WORK_DIR/$asset"
            fetch_to "$REPOSITORY/releases/download/v$VERSION/SHA256SUMS" "$WORK_DIR/SHA256SUMS"
            verify_sha256 "$WORK_DIR/SHA256SUMS" "$asset" "$WORK_DIR"
            install_tarball_into_prefix "$WORK_DIR/$asset" "$PREFIX" "$IS_ROOT"
        fi
        PURR_BIN="$PREFIX/bin/purr"
        return 0
    fi

    [ "$os_s" = "Linux" ] || die "unsupported operating system: $os_s"
    [ -n "$LINKS_DIR" ] || LINKS_DIR="/usr/local/bin"

    if [ -n "$PACKAGE" ]; then
        [ -f "$PACKAGE" ] || die "package file not found: $PACKAGE"
        if [ "$DRY_RUN" -eq 1 ]; then
            log_note "[dry-run] would install local package $PACKAGE"
            PURR_BIN="/usr/bin/purr"
            return 0
        fi
        log_step "Installing local package $PACKAGE"
        case "$PACKAGE" in
            *.deb)
                if have apt-get; then
                    as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y --reinstall --allow-downgrades "$PACKAGE"
                else
                    as_root dpkg -i "$PACKAGE"
                fi
                PURR_BIN="/usr/bin/purr"
                ;;
            *.rpm)
                if have dnf; then
                    as_root dnf install -y "$PACKAGE"
                elif have zypper; then
                    as_root zypper --non-interactive install --allow-unsigned-rpm "$PACKAGE"
                elif have yum; then
                    as_root yum localinstall -y "$PACKAGE"
                else
                    as_root rpm -Uvh --replacepkgs --nosignature "$PACKAGE"
                fi
                PURR_BIN="/usr/bin/purr"
                ;;
            *.pkg.tar.zst)
                as_root pacman -U --noconfirm "$PACKAGE"
                PURR_BIN="/usr/bin/purr"
                ;;
            *.apk)
                as_root apk add --allow-untrusted "$PACKAGE"
                PURR_BIN="/usr/bin/purr"
                ;;
            *.tar.gz)
                [ -n "$PREFIX" ] || PREFIX="/usr/local"
                install_tarball_into_prefix "$PACKAGE" "$PREFIX" 1
                PURR_BIN="$PREFIX/bin/purr"
                ;;
            *)
                die "unrecognized package format: $PACKAGE"
                ;;
        esac
        return 0
    fi

    pkg_kind="tar.gz"
    asset=""
    if [ -n "$PREFIX" ]; then
        pkg_kind="tar.gz"
    elif needs_musl; then
        if have apk && [ -f /etc/alpine-release ]; then
            case "$arch_m" in
                x86_64) pkg_kind="apk"; asset="purr_${VERSION}_x86_64.apk" ;;
                aarch64|arm64) pkg_kind="apk"; asset="purr_${VERSION}_aarch64.apk" ;;
            esac
        fi
    elif have apt-get && have dpkg; then
        case "$arch_m" in
            x86_64) pkg_kind="deb"; asset="purr_${VERSION}_amd64.deb" ;;
            aarch64|arm64) pkg_kind="deb"; asset="purr_${VERSION}_arm64.deb" ;;
            ppc64le) pkg_kind="deb"; asset="purr_${VERSION}_ppc64el.deb" ;;
            riscv64) pkg_kind="deb"; asset="purr_${VERSION}_riscv64.deb" ;;
        esac
    elif have pacman && [ -f /etc/arch-release ]; then
        case "$arch_m" in
            x86_64) pkg_kind="arch"; asset="purr-${VERSION}-1-x86_64.pkg.tar.zst" ;;
            aarch64|arm64) pkg_kind="arch"; asset="purr-${VERSION}-1-aarch64.pkg.tar.zst" ;;
        esac
    elif have dnf || have zypper || have yum || have rpm; then
        if [ -f /etc/redhat-release ] || [ -f /etc/fedora-release ] || [ -f /etc/SuSE-release ] || grep -qiE 'fedora|rhel|rocky|alma|centos|suse|amzn' /etc/os-release 2>/dev/null; then
            case "$arch_m" in
                x86_64) pkg_kind="rpm"; asset="purr-${VERSION}-1.x86_64.rpm" ;;
                aarch64|arm64) pkg_kind="rpm"; asset="purr-${VERSION}-1.aarch64.rpm" ;;
                ppc64le) pkg_kind="rpm"; asset="purr-${VERSION}-1.ppc64le.rpm" ;;
                riscv64) pkg_kind="rpm"; asset="purr-${VERSION}-1.riscv64.rpm" ;;
            esac
        fi
    fi

    if [ -z "$asset" ]; then
        pkg_kind="tar.gz"
        case "$arch_m" in
            x86_64)
                if needs_musl; then asset="purr-${VERSION}-linux-x86_64-musl.tar.gz"; else asset="purr-${VERSION}-linux-x86_64.tar.gz"; fi
                ;;
            aarch64|arm64)
                if needs_musl; then asset="purr-${VERSION}-linux-aarch64-musl.tar.gz"; else asset="purr-${VERSION}-linux-aarch64.tar.gz"; fi
                ;;
            ppc64le) asset="purr-${VERSION}-linux-ppc64le.tar.gz" ;;
            riscv64) asset="purr-${VERSION}-linux-riscv64.tar.gz" ;;
            *) die "unsupported Linux architecture: $arch_m" ;;
        esac
    fi

    if [ "$DRY_RUN" -eq 1 ]; then
        log_note "[dry-run] would download and verify $asset (v$VERSION) from $REPOSITORY"
        if [ "$pkg_kind" = "tar.gz" ]; then
            PURR_BIN="${PREFIX:-/usr/local}/bin/purr"
        else
            PURR_BIN="/usr/bin/purr"
        fi
        return 0
    fi

    log_step "Downloading $asset and SHA256SUMS (purr v$VERSION)"
    fetch_to "$REPOSITORY/releases/download/v$VERSION/$asset" "$WORK_DIR/$asset"
    fetch_to "$REPOSITORY/releases/download/v$VERSION/SHA256SUMS" "$WORK_DIR/SHA256SUMS"
    verify_sha256 "$WORK_DIR/SHA256SUMS" "$asset" "$WORK_DIR"
    log_ok "Verified SHA-256 checksum for $asset"

    chmod 755 "$WORK_DIR"
    chmod 644 "$WORK_DIR/$asset"
    case "$pkg_kind" in
        deb)
            as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y --reinstall --allow-downgrades "$WORK_DIR/$asset" >/dev/null
            PURR_BIN="/usr/bin/purr"
            ;;
        rpm)
            if have dnf; then
                as_root dnf install -y "$WORK_DIR/$asset" >/dev/null
            elif have zypper; then
                as_root zypper --non-interactive install --allow-unsigned-rpm "$WORK_DIR/$asset" >/dev/null
            elif have yum; then
                as_root yum localinstall -y "$WORK_DIR/$asset" >/dev/null
            else
                as_root rpm -Uvh --replacepkgs --nosignature "$WORK_DIR/$asset" >/dev/null
            fi
            PURR_BIN="/usr/bin/purr"
            ;;
        arch)
            as_root pacman -U --noconfirm "$WORK_DIR/$asset" >/dev/null
            PURR_BIN="/usr/bin/purr"
            ;;
        apk)
            as_root apk add --allow-untrusted "$WORK_DIR/$asset" >/dev/null
            PURR_BIN="/usr/bin/purr"
            ;;
        tar.gz)
            [ -n "$PREFIX" ] || PREFIX="/usr/local"
            install_tarball_into_prefix "$WORK_DIR/$asset" "$PREFIX" 1
            PURR_BIN="$PREFIX/bin/purr"
            ;;
    esac
    log_ok "$("$PURR_BIN" version) installed ($PURR_BIN)"
}

SLURM_DRAINED=0
SLURM_STOPPED=0
NODE_SHORT=$(hostname -s 2>/dev/null || hostname)

reopen_slurm() {
    if [ "$SLURM_DRAINED" -eq 1 ] && [ "$SLURM_STOPPED" -eq 0 ] && [ -n "${SLURM_SCONTROL:-}" ]; then
        if [ -n "${SLURM_SINFO:-}" ]; then
            parts=$("$SLURM_SINFO" -h -o %R 2>/dev/null | sort -u || true)
            for p in $parts; do
                as_root "$SLURM_SCONTROL" update PartitionName="$p" State=UP 2>/dev/null || true
            done
        fi
        as_root "$SLURM_SCONTROL" update NodeName="$NODE_SHORT" State=UNDRAIN 2>/dev/null || true
        log_note "Restored Slurm partitions and node state (nothing was stopped)"
    fi
}

bump_first_job_id_if_needed() {
    conf_file="$1"
    max_id="$2"
    save_dir="$3"
    [ -f "$conf_file" ] || return 0
    [ "$max_id" -gt 0 ] 2>/dev/null || return 0

    current_first=$(sed -n 's/^[[:space:]]*FirstJobId[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$conf_file" | tail -n 1)
    target_first=$(( ((max_id / 1000) + 2) * 1000 ))
    if [ "$target_first" -lt 100000 ] && [ "$max_id" -lt 99000 ]; then
        target_first=100000
    fi
    if [ -n "$current_first" ] && [ "$current_first" -gt "$max_id" ]; then
        log_note "FirstJobId=$current_first in $conf_file is already above Slurm max job ID ($max_id)"
        return 0
    fi

    mkdir -p "$save_dir"
    cp "$conf_file" "$save_dir/slurm.conf.bak"
    tmp_conf="$WORK_DIR/slurm.conf.next"
    grep -v '^[[:space:]]*FirstJobId[[:space:]]*=' "$conf_file" > "$tmp_conf" || true
    printf '\n# Raised automatically during Slurm -> purr transition so new job logs do not collide.\nFirstJobId=%s\n' "$target_first" >> "$tmp_conf"
    as_root install -m 644 "$tmp_conf" "$conf_file"
    log_ok "Set FirstJobId=$target_first in $conf_file (backup in $save_dir/slurm.conf.bak)"
}

resolve_cluster_name() {
    conf_file="$1"
    cname=""
    if [ -f "$conf_file" ]; then
        cname=$(sed -n 's/^[[:space:]]*ClusterName[[:space:]]*=[[:space:]]*\([^[:space:]#]*\).*/\1/p' "$conf_file" | tail -n 1 | tr -d '\r')
    fi
    if [ -z "$cname" ] && [ -n "${SLURM_SCONTROL:-}" ]; then
        cname=$("$SLURM_SCONTROL" show config 2>/dev/null | awk '/^[[:space:]]*ClusterName[[:space:]]*=/ {print $3; exit}' || true)
    fi
    [ -n "$cname" ] || cname="$NODE_SHORT"
    printf '%s\n' "$cname"
}

controller_spool() {
    # Match the root controller when loading slurm.conf, including its default.
    state_loc=""
    if [ -f "$1" ]; then
        state_loc=$(awk -F= 'tolower($1) ~ /^[[:space:]]*statesavelocation[[:space:]]*$/ {
            sub(/^[[:space:]]*/, "", $2); sub(/[[:space:]#].*/, "", $2); loc=$2
        } END {print loc}' "$1" | tr -d '\r')
    fi
    printf '%s\n' "${state_loc:-/var/spool/slurmctld}"
}

resolve_purr_state_dir() {
    if [ -f "$1" ]; then
        spool=$(controller_spool "$1")
        printf '%s/purr\n' "${spool%/}"
    else
        printf '/var/lib/purr\n'
    fi
}

backup_controller_spool() {
    spool=$(controller_spool "$SLURM_CONF_PATH")
    as_root test -d "$spool" || return 0
    mkdir -p "$SAVE_DIR/spool-backup"
    for sf in job_state resv_state assoc_mgr_state assoc_usage qos_usage trigger_state fed_mgr_state; do
        if as_root test -f "$spool/$sf"; then
            as_root cp -p "$spool/$sf" "$SAVE_DIR/spool-backup/$sf" \
                || die "Unable to back up $spool/$sf. Slurm packages were retained."
        fi
    done
}

archive_sql() {
    # POSIX pipelines report only the last status. Check the dump separately
    # so gzip cannot turn a failed export into a successful backup.
    sql_tmp=$(mktemp "$db_dir/.dump.XXXXXXXX")
    if as_root "$dump_tool" --single-transaction --quick "$sql_loc" > "$sql_tmp" \
        && [ -s "$sql_tmp" ] && gzip -c "$sql_tmp" > "$sql_tmp.gz"; then
        mv "$sql_tmp.gz" "$db_dir/${sql_loc}.sql.gz"
        log_ok "Archived SQL snapshot $db_dir/${sql_loc}.sql.gz"
    else
        rm -f "$sql_tmp" "$sql_tmp.gz"
        die "SQL backup failed. Check dump permissions and free space before switching."
    fi
    rm -f "$sql_tmp"
}

export_slurm_database_and_logs() {
    save_dir="$1"
    db_dir="$save_dir/db"
    (umask 077 && mkdir -p "$save_dir" "$db_dir" "$db_dir/scrontabs")

    cluster_name=$(resolve_cluster_name "$SLURM_CONF_PATH")
    printf '%s\n' "$cluster_name" > "$db_dir/cluster_name"

    max_id=0

    # 1. Export Slurm accounting hierarchy (QOS, accounts, users, associations, fairshare, limits)
    #    in Slurm's portable `sacctmgr dump` format (loaded directly by purr's `sacctmgr load`).
    if [ -n "${SLURM_SACCTMGR:-}" ]; then
        log_step "Exporting Slurm accounting database (accounts, users, QOS, associations, limits)"
        if "$SLURM_SACCTMGR" -r dump "$cluster_name" file="$db_dir/sacctmgr.cfg" >/dev/null 2>&1 \
            && [ -s "$db_dir/sacctmgr.cfg" ]; then
            log_ok "Exported sacctmgr hierarchy for cluster '$cluster_name' -> $db_dir/sacctmgr.cfg"
        else
            rm -f "$db_dir/sacctmgr.cfg"
            log_note "No multi-account sacctmgr dump returned (slurmdbd not configured or default account only)"
        fi
        for entity in account association qos user wckey cluster tres; do
            "$SLURM_SACCTMGR" -r -P show "$entity" > "$db_dir/sacctmgr-${entity}.psv" 2>/dev/null || rm -f "$db_dir/sacctmgr-${entity}.psv"
            "$SLURM_SACCTMGR" -r show "$entity" --json > "$db_dir/sacctmgr-${entity}.json" 2>/dev/null || rm -f "$db_dir/sacctmgr-${entity}.json"
        done
    fi

    # 2. Preserve slurmdbd.conf, filetxt accounting/jobcomp files, and an optional read-only SQL backup
    #    without ever modifying or dropping the user's live SQL database.
    if as_root test -f /etc/slurm/slurmdbd.conf; then
        as_root install -m 600 /etc/slurm/slurmdbd.conf "$db_dir/slurmdbd.conf.bak"
        sql_type=$(as_root sed -n 's/^[[:space:]]*StorageType[[:space:]]*=[[:space:]]*//p' /etc/slurm/slurmdbd.conf 2>/dev/null | tail -n 1 | tr -d '\r')
        sql_host=$(as_root sed -n 's/^[[:space:]]*StorageHost[[:space:]]*=[[:space:]]*//p' /etc/slurm/slurmdbd.conf 2>/dev/null | tail -n 1 | tr -d '\r')
        sql_loc=$(as_root sed -n 's/^[[:space:]]*StorageLoc[[:space:]]*=[[:space:]]*//p' /etc/slurm/slurmdbd.conf 2>/dev/null | tail -n 1 | tr -d '\r')
        [ -n "$sql_loc" ] || sql_loc="slurm_acct_db"
        case "$sql_type" in
            *mysql*)
                case "$sql_loc" in
                    -*|*/*) die "Invalid database name in slurmdbd.conf" ;;
                esac
                if [ -z "$sql_host" ] || [ "$sql_host" = "localhost" ] || [ "$sql_host" = "127.0.0.1" ]; then
                    dump_tool=""
                    have mariadb-dump && dump_tool="mariadb-dump"
                    [ -n "$dump_tool" ] || { have mysqldump && dump_tool="mysqldump"; }
                    if [ -n "$dump_tool" ] && have gzip; then
                        archive_sql
                    else
                        log_warn "No dump utility or gzip available. Back up the accounting database separately."
                    fi
                fi
                ;;
        esac
    fi

    if [ -f "$SLURM_CONF_PATH" ]; then
        for loc_key in AccountingStorageLoc JobCompLoc; do
            loc_val=$(sed -n "s/^[[:space:]]*${loc_key}[[:space:]]*=[[:space:]]*//p" "$SLURM_CONF_PATH" | tail -n 1 | tr -d '\r')
            if [ -n "$loc_val" ] && as_root test -f "$loc_val"; then
                as_root cp -p "$loc_val" "$db_dir/$(basename "$loc_val").${loc_key}.bak" || die "Unable to archive $loc_key ($loc_val)"
                log_ok "Preserved $loc_key ($loc_val) in place and backed up to $db_dir"
            fi
        done
    fi

    # 3. Export historical job & step records in both `purr import-slurm` and `purr replay` formats.
    if [ -n "$SLURM_SACCT" ]; then
        log_step "Exporting Slurm job & step accounting history to $db_dir"
        full_cols="JobIDRaw,JobID,JobName,User,UID,Group,GID,Account,QOS,WCKey,Partition,WorkDir,StdOut,StdErr,SubmitLine,NodeList,NNodes,NCPUS,ReqCPUS,ReqMem,ReqNodes,ReqTRES,AllocTRES,Submit,Eligible,Start,End,ElapsedRaw,TimelimitRaw,UserCPU,SystemCPU,TotalCPU,MaxRSS,ConsumedEnergyRaw,State,ExitCode"
        replay_cols="JobIDRaw,Partition,Submit,Eligible,Start,End,ElapsedRaw,TimelimitRaw,ReqTRES,State"

        if SLURM_TIME_FORMAT=%s "$SLURM_SACCT" -a -P -S 2000-01-01 -E now -o "$full_cols" \
            > "$db_dir/sacct-full.psv" 2>/dev/null && [ -s "$db_dir/sacct-full.psv" ]; then
            hist_max=$(awk -F'|' 'NR>1 { split($1, a, "."); split(a[1], b, "_"); if (b[1] ~ /^[0-9]+$/ && b[1]+0 > m) m=b[1]+0 } END { print m+0 }' "$db_dir/sacct-full.psv")
            [ "$hist_max" -le "$max_id" ] || max_id="$hist_max"
            cp "$db_dir/sacct-full.psv" "$save_dir/history.txt"
            log_ok "Exported $(wc -l < "$db_dir/sacct-full.psv" | tr -d ' ') job/step accounting rows -> $db_dir/sacct-full.psv"
        else
            rm -f "$db_dir/sacct-full.psv"
            transfer_warning "Full sacct export unavailable (slurmdbd or accounting plugin may not be active)"
        fi

        if SLURM_TIME_FORMAT=%s "$SLURM_SACCT" -a -X -P -S 2000-01-01 -E now -o "$replay_cols" \
            > "$db_dir/replay-jobs.psv" 2>/dev/null && [ -s "$db_dir/replay-jobs.psv" ]; then
            log_ok "Exported purr replay workload trace -> $db_dir/replay-jobs.psv"
        else
            rm -f "$db_dir/replay-jobs.psv"
        fi

        "$SLURM_SACCT" -a -S 2000-01-01 -E now --json > "$db_dir/sacct.json" 2>/dev/null || rm -f "$db_dir/sacct.json"
    else
        transfer_warning "Slurm sacct is unavailable. Job history could not be exported."
    fi

    # 4. Export active/future reservations and user scrontabs.
    if [ -n "${SLURM_SCONTROL:-}" ]; then
        "$SLURM_SCONTROL" show reservation --json > "$db_dir/reservations.json" 2>/dev/null || rm -f "$db_dir/reservations.json"
    fi
    if [ -n "${SLURM_SCRONTAB:-}" ]; then
        if [ "$IS_ROOT" -eq 1 ] && have getent; then
            getent passwd | awk -F: '$3 >= 1000 && $3 < 65534 {print $1}' | while read -r u_name; do
                [ -n "$u_name" ] || continue
                if "$SLURM_SCRONTAB" -u "$u_name" -l > "$db_dir/scrontabs/${u_name}.scrontab" 2>/dev/null \
                    && grep -qv '^[[:space:]]*#' "$db_dir/scrontabs/${u_name}.scrontab" 2>/dev/null; then
                    log_ok "Exported scrontab for user $u_name"
                else
                    rm -f "$db_dir/scrontabs/${u_name}.scrontab"
                fi
            done
        else
            cur_u=$(id -un 2>/dev/null || echo user)
            if "$SLURM_SCRONTAB" -l > "$db_dir/scrontabs/${cur_u}.scrontab" 2>/dev/null \
                && grep -qv '^[[:space:]]*#' "$db_dir/scrontabs/${cur_u}.scrontab" 2>/dev/null; then
                log_ok "Exported scrontab for user $cur_u"
            else
                rm -f "$db_dir/scrontabs/${cur_u}.scrontab"
            fi
        fi
    fi

    # 5. Preserve daemon logs into /var/log/purr/from-slurm/ and index user job logs into
    #    ~/.local/state/purr/logs/<cluster>/slurm/ while leaving every original file untouched!
    transfer_logs_to_purr_standard "$save_dir" "$cluster_name"

    if [ -n "$SLURM_SQUEUE" ]; then
        q_max=$("$SLURM_SQUEUE" -a -h -r -o %i 2>/dev/null | sed 's/_.*//' | awk '$1 ~ /^[0-9]+$/ { if ($1+0 > m) m=$1+0 } END { print m+0 }')
        [ "${q_max:-0}" -le "$max_id" ] || max_id="$q_max"
    fi

    printf '%s\n' "$max_id" > "$save_dir/max_job_id"
}

transfer_logs_to_purr_standard() {
    save_dir="$1"
    cluster_name="$2"
    db_dir="$save_dir/db"

    # A. Daemon logs -> /var/log/purr/from-slurm/ (originals in /var/log/slurm stay intact!)
    purr_daemon_log_dir="/var/log/purr/from-slurm"
    if as_root test -d /var/log/slurm || [ -f "$SLURM_CONF_PATH" ]; then
        as_root mkdir -p "$purr_daemon_log_dir"
        as_root chmod 750 "$purr_daemon_log_dir" 2>/dev/null || true
        if as_root test -d /var/log/slurm; then
            as_root cp -rp /var/log/slurm/. "$purr_daemon_log_dir/" || die "Unable to archive Slurm daemon logs"
            log_ok "Archived /var/log/slurm daemon logs into $purr_daemon_log_dir (original /var/log/slurm preserved)"
        fi
        if [ -f "$SLURM_CONF_PATH" ]; then
            for log_key in SlurmctldLogFile SlurmdLogFile; do
                lf=$(sed -n "s/^[[:space:]]*${log_key}[[:space:]]*=[[:space:]]*//p" "$SLURM_CONF_PATH" | tail -n 1 | tr -d '\r')
                if [ -n "$lf" ] && as_root test -f "$lf"; then
                    as_root cp -p "$lf" "$purr_daemon_log_dir/$(basename "$lf")" 2>/dev/null || true
                fi
            done
        fi
    fi

    # B. User job output/error logs -> ~<user>/.local/state/purr/logs/<cluster>/slurm/<jobid>.out
    #    (kept in the sweep-exempt `slurm/` subdirectory so purr's 14-day top-level batch sweep never deletes them,
    #    while leaving every original user log file untouched in its original path!).
    if have python3 && [ -f "$db_dir/sacct-full.psv" ]; then
        python3 - "$db_dir/sacct-full.psv" "$cluster_name" <<'PY'
import os
import pathlib
import pwd
import sys
import tempfile

sacct_psv = pathlib.Path(sys.argv[1])
cluster = sys.argv[2] or "default"
if "/" in cluster or cluster in (".", ".."):
    raise SystemExit("invalid cluster name for job log directory")

lines = sacct_psv.read_text(encoding="utf-8", errors="replace").splitlines()
if not lines:
    sys.exit(0)

cols = [c.strip() for c in lines[0].split("|")]
idx = {name.lower(): i for i, name in enumerate(cols)}
c_id = idx.get("jobidraw", idx.get("jobid", 0))
c_disp = idx.get("jobid", c_id)
c_user = idx.get("user")
c_uid = idx.get("uid")
c_work = idx.get("workdir")
c_out = idx.get("stdout")
c_err = idx.get("stderr")

home_cache: dict[str, tuple[pathlib.Path, int, int] | None] = {}

def resolve_user(user_s: str, uid_s: str):
    key = f"{user_s}:{uid_s}"
    if key in home_cache:
        return home_cache[key]
    pw = None
    if user_s:
        try:
            pw = pwd.getpwnam(user_s)
        except KeyError:
            pw = None
    if pw is None and uid_s.isdigit():
        try:
            pw = pwd.getpwuid(int(uid_s))
        except KeyError:
            pw = None
    if pw is None:
        home_cache[key] = None
        return None
    res = (pathlib.Path(pw.pw_dir), pw.pw_uid, pw.pw_gid)
    home_cache[key] = res
    return res

def expand_pattern(pat: str, jid: str, disp: str, workdir: str) -> str:
    if not pat:
        return ""
    out = pat.replace("%j", jid).replace("%J", jid)
    if "_" in disp:
        arr_id, task_id = disp.split("_", 1)
        out = out.replace("%A", arr_id).replace("%a", task_id)
    else:
        out = out.replace("%A", jid).replace("%a", "0")
    if not os.path.isabs(out) and workdir:
        out = os.path.join(workdir, out)
    return out

by_owner = {}
euid = os.geteuid()

for raw in lines[1:]:
    if not raw.strip():
        continue
    parts = raw.split("|")
    raw_id = parts[c_id].strip() if c_id < len(parts) else ""
    if not raw_id or "." in raw_id:
        continue
    jid = raw_id.split("_", 1)[0]
    if not jid.isdigit():
        continue
    disp = parts[c_disp].strip() if c_disp < len(parts) else jid
    if not disp or "/" in disp:
        continue
    user_s = parts[c_user].strip() if (c_user is not None and c_user < len(parts)) else ""
    uid_s = parts[c_uid].strip() if (c_uid is not None and c_uid < len(parts)) else ""
    info = resolve_user(user_s, uid_s)
    if info is None:
        continue
    home_dir, uid, gid = info
    if euid != 0 and uid != euid:
        continue
    if not home_dir.is_dir():
        continue

    workdir = parts[c_work].strip() if (c_work is not None and c_work < len(parts)) else ""
    stdout_p = expand_pattern(parts[c_out].strip() if (c_out is not None and c_out < len(parts)) else "", jid, disp, workdir)
    stderr_p = expand_pattern(parts[c_err].strip() if (c_err is not None and c_err < len(parts)) else "", jid, disp, workdir)
    if not stdout_p and workdir:
        cand = os.path.join(workdir, f"slurm-{disp}.out")
        if os.path.isfile(cand):
            stdout_p = cand

    by_owner.setdefault(info, []).append((disp, stdout_p, stderr_p))

def index_logs(home, files):
    # Create files with the job owner's permissions. Keep existing output
    # and avoid changing the ownership of any part of the home directory.
    directory = home / ".local" / "state" / "purr" / "logs" / cluster / "slurm"
    rows = []
    for disp, stdout_p, stderr_p in files:
        added = False
        for suffix, src in ((".out", stdout_p), (".err", stderr_p)):
            if not src or (suffix == ".err" and src == stdout_p) or not os.path.isfile(src):
                continue
            directory.mkdir(parents=True, exist_ok=True)
            dest = directory / f"{disp}{suffix}"
            if not dest.exists() and not dest.is_symlink():
                os.symlink(os.path.abspath(src), dest)
            added = True
        if added:
            rows.append(f"{disp}\t{stdout_p}\t{stderr_p}\n")
    if rows:
        with tempfile.NamedTemporaryFile(dir=directory, mode="w", delete=False) as out:
            out.write("job_id\tstdout\tstderr\n")
            out.writelines(rows)
        os.replace(out.name, directory / "manifest.tsv")
        print(f"  [ok] Indexed output for {len(rows)} jobs in {directory}", flush=True)

for (home, uid, gid), files in by_owner.items():
    child = os.fork()
    if child == 0:
        try:
            if euid == 0:
                os.initgroups(pwd.getpwuid(uid).pw_name, gid)
                os.setgid(gid)
                os.setuid(uid)
            index_logs(home, files)
        except OSError as err:
            print(f"Cannot index logs for UID {uid}: {err}", file=sys.stderr)
            os._exit(1)
        os._exit(0)
    if os.waitpid(child, 0)[1] != 0:
        raise SystemExit(f"Failed to index job logs for UID {uid}")
PY
    fi
}

import_offline_history_into_purr_store() {
    save_dir="$1"
    db_dir="$save_dir/db"
    purr_state_dir=$(resolve_purr_state_dir "$SLURM_CONF_PATH")
    as_root mkdir -p "$purr_state_dir"

    if [ -f "$db_dir/replay-jobs.psv" ]; then
        as_root install -m 600 "$db_dir/replay-jobs.psv" "$purr_state_dir/from-slurm-replay.psv"
    fi

    [ -f "$db_dir/sacct-full.psv" ] || return 0
    if "$PURR_BIN" import-slurm --help >/dev/null 2>&1; then
        log_step "Importing historical Slurm sacct records into purr Format-7 store ($purr_state_dir)"
        if imp_out=$(as_root "$PURR_BIN" import-slurm --state-dir="$purr_state_dir" --sacct="$db_dir/sacct-full.psv" 2>&1); then
            log_ok "$(printf '%s\n' "$imp_out" | tail -n 1)"
        else
            transfer_warning "purr import-slurm reported: $imp_out (raw sacct exports remain preserved in $db_dir)"
        fi
    else
        transfer_warning "Installed purr binary predates 'purr import-slurm'. Keep $db_dir/sacct-full.psv for a later import."
    fi
}

import_live_slurm_metadata_into_purr() {
    save_dir="$1"
    db_dir="$save_dir/db"
    [ -d "$db_dir" ] || return 0

    cluster_name=$("$LINKS_DIR/scontrol" show config 2>/dev/null | awk '/^[[:space:]]*ClusterName[[:space:]]*=/ {print $3; exit}' || true)
    [ -n "$cluster_name" ] || cluster_name=$(cat "$db_dir/cluster_name" 2>/dev/null || echo "$NODE_SHORT")

    # 1. Load accounts, associations, users, QOS, fairshare & TRES limits via purr's `sacctmgr load`.
    if [ -s "$db_dir/sacctmgr.cfg" ] && [ ! -f "$db_dir/sacctmgr.loaded" ]; then
        log_step "Loading Slurm accounts, users, QOS, and TRES limits into purr WAL"
        if as_root "$LINKS_DIR/sacctmgr" -i load "$db_dir/sacctmgr.cfg" cluster="$cluster_name" >/dev/null 2>&1; then
            touch "$db_dir/sacctmgr.loaded"
            log_ok "Transferred sacctmgr accounts, users, associations, QOS, and limits into purr"
        else
            transfer_warning "sacctmgr load failed. Review $db_dir/sacctmgr.cfg."
        fi
    fi

    # 2. Recreate active/future reservations in purr.
    if [ -s "$db_dir/reservations.json" ] && [ ! -f "$db_dir/reservations.loaded" ] && have python3; then
        if python3 - "$db_dir/reservations.json" "$LINKS_DIR/scontrol" <<'PY'
import json
import pathlib
import subprocess
import sys
import time

resv_path = pathlib.Path(sys.argv[1])
scontrol_bin = sys.argv[2]
doc = json.loads(resv_path.read_text(encoding="utf-8"))
now_s = int(time.time())

def num(v):
    if isinstance(v, dict):
        return v.get("number") if v.get("set") and not v.get("infinite") else None
    return v if isinstance(v, int) else None

restored = 0
failed = 0
for r in doc.get("reservations", []):
    name = r.get("name") or ""
    end_t = num(r.get("end_time"))
    start_t = num(r.get("start_time"))
    if not name or (end_t is not None and end_t <= now_s):
        continue
    args = [scontrol_bin, "create", "reservation", f"ReservationName={name}"]
    st = max(start_t or now_s, now_s)
    dur_min = max(((end_t - st) // 60), 1) if end_t else 60
    args.append("StartTime=now" if st <= now_s + 5 else f"StartTime={time.strftime('%Y-%m-%dT%H:%M:%S', time.localtime(st))}")
    args.append(f"Duration={dur_min}")
    if r.get("node_list"):
        args.append(f"Nodes={r['node_list']}")
    users = r.get("users") or ""
    accounts = r.get("accounts") or ""
    if users:
        args.append(f"Users={users}")
    if accounts:
        args.append(f"Accounts={accounts}")
    if not users and not accounts:
        args.append("Users=root")
    core_cnt = num(r.get("core_count"))
    if core_cnt and core_cnt > 0:
        args.append(f"CoreCnt={core_cnt}")
    res = subprocess.run(args, capture_output=True, text=True)
    if res.returncode == 0:
        restored += 1
    else:
        print(f"Could not restore reservation {name}: {res.stderr.strip()}", file=sys.stderr)
        failed += 1

if restored > 0:
    print(f"  [ok] Transferred {restored} active/future Slurm reservation(s) into purr")
if failed:
    sys.exit(1)
PY
        then
            touch "$db_dir/reservations.loaded"
        else
            transfer_warning "Review incomplete reservation restore against $db_dir/reservations.json"
        fi
    fi

    # 3. Load user scrontab schedules into purr.
    if [ -d "$db_dir/scrontabs" ] && [ ! -f "$db_dir/scrontabs.loaded" ]; then
        schedules_ok=1
        for sc_file in "$db_dir/scrontabs"/*.scrontab; do
            [ -f "$sc_file" ] || continue
            u_base=$(basename "$sc_file" .scrontab)
            if [ "$IS_ROOT" -eq 1 ]; then
                "$LINKS_DIR/scrontab" -u "$u_base" "$sc_file" >/dev/null 2>&1 \
                    || schedules_ok=0
            else
                "$LINKS_DIR/scrontab" "$sc_file" >/dev/null 2>&1 \
                    || schedules_ok=0
            fi
        done
        if [ "$schedules_ok" -eq 1 ]; then
            touch "$db_dir/scrontabs.loaded"
        else
            transfer_warning "Review incomplete schedule restore against $db_dir/scrontabs"
        fi
    fi
}

save_slurm_jobs_and_history() {
    save_dir="$1"
    export_slurm_database_and_logs "$save_dir"

    if [ "$SKIP_JOBS" -eq 1 ]; then
        return 0
    fi
    [ -n "$SLURM_SQUEUE" ] && [ -n "$SLURM_SCONTROL" ] || die "Need Slurm squeue and scontrol to save waiting jobs."

    "$SLURM_SQUEUE" -a -h -r -t PENDING -o %i > "$save_dir/pending.ids" || die "Unable to list pending Slurm jobs"
    pending_count=$(wc -l < "$save_dir/pending.ids" | tr -d ' ')
    if [ "${pending_count:-0}" -eq 0 ]; then
        log_note "No pending Slurm jobs to transfer"
        return 0
    fi

    have python3 || die "$pending_count pending Slurm job(s) found, but python3 is not installed to migrate them safely (install python3 or pass --skip-jobs)"

    state_loc=$(controller_spool "$SLURM_CONF_PATH")

    log_step "Saving $pending_count pending/held Slurm job(s) into $save_dir"
    "$SLURM_SCONTROL" show job --json > "$save_dir/all_jobs.json"

    python3 - "$save_dir" "$SLURM_SCONTROL" "$state_loc" <<'PY'
import json
import os
import pathlib
import re
import subprocess
import sys

save_dir = pathlib.Path(sys.argv[1])
scontrol_bin = sys.argv[2]
state_loc = pathlib.Path(sys.argv[3])

doc = json.loads((save_dir / "all_jobs.json").read_text(encoding="utf-8"))
pending = []
for job in doc.get("jobs", []):
    states = job.get("job_state", [])
    if isinstance(states, str):
        states = [states]
    if "PENDING" not in states:
        continue
    if not job.get("batch_flag", False):
        raise SystemExit(f"pending interactive session {job.get('job_id')} cannot be migrated; cancel it or retry with --now")
    pending.append(job)

if not pending:
    raise SystemExit("squeue listed pending jobs but scontrol returned none. Review the queue before switching.")

pending.sort(key=lambda j: int(j["job_id"]))
by_id = {int(j["job_id"]): j for j in pending}

def extract_deps(dep_raw: str) -> list[tuple[str, int, str]]:
    if not dep_raw:
        return []
    cleaned = dep_raw.replace("(unfulfilled)", "")
    if "(failed)" in cleaned:
        return [("FAILED_DEP", 0, "")]
    terms = []
    for part in re.split(r"([,?])", cleaned):
        if part in (",", "?", ""):
            terms.append(("SEP", 0, part))
            continue
        m = re.match(r"^([A-Za-z]+):([0-9]+)(.*)$", part)
        if m:
            terms.append((m.group(1), int(m.group(2)), m.group(3)))
        else:
            terms.append(("RAW", 0, part))
    return terms

# Topological ordering across waiting jobs so parents are submitted before children.
remaining = [int(j["job_id"]) for j in pending]
ordered: list[int] = []
while remaining:
    progressed = False
    for jid in list(remaining):
        dep_str = by_id[jid].get("dependency") or ""
        parents_waiting = [
            ref_id
            for kind, ref_id, _ in extract_deps(dep_str)
            if kind not in ("SEP", "RAW", "FAILED_DEP") and ref_id in by_id and ref_id not in ordered
        ]
        if not parents_waiting:
            ordered.append(jid)
            remaining.remove(jid)
            progressed = True
    if not progressed:
        raise SystemExit(f"circular or unresolvable pending dependencies among jobs: {remaining}")

def val_num(obj):
    if isinstance(obj, dict):
        if obj.get("set") and not obj.get("infinite"):
            return obj.get("number")
        return None
    return obj

def gres_list(tres_str: str) -> str:
    if not tres_str:
        return ""
    items = []
    for item in tres_str.split(","):
        if item.startswith("gres/"):
            items.append(item[len("gres/"):])
    return ",".join(items)

def migrate_log(path_str: str) -> str:
    if not path_str:
        return ""
    out = re.sub(r"/\.local/state/lease/logs/[0-9]+\.out$", "/.local/state/purr/logs/%j.out", path_str)
    out = out.replace("/.local/state/lease/logs/", "/.local/state/purr/logs/")
    return out

manifest = []
for jid in ordered:
    job = by_id[jid]
    if job.get("user_id") is None:
        raise SystemExit(f"cannot identify owner of job {jid}")
    if os.geteuid() not in (0, int(job["user_id"])):
        raise SystemExit(f"migrating another user's job {jid} requires root")
    jdir = save_dir / str(jid)
    jdir.mkdir(parents=True, exist_ok=True)
    (jdir / "job.json").write_text(json.dumps(job, indent=2) + "\n", encoding="utf-8")

    script_path = jdir / "script"
    res = subprocess.run([scontrol_bin, "write", "batch_script", str(jid), str(script_path)], capture_output=True, text=True)
    if res.returncode != 0 or not script_path.exists() or script_path.stat().st_size == 0:
        raise SystemExit(f"failed to save batch script for job {jid}: {res.stderr.strip()}")
    script_path.chmod(0o700)

    arr_id = val_num(job.get("array_job_id"))
    env_jid = arr_id if (arr_id and int(arr_id) > 0) else jid
    matches = sorted(state_loc.glob(f"hash.*/job.{env_jid}/environment"))
    env_out = jdir / "environment"
    if matches:
        raw = matches[0].read_bytes()
        env_out.write_bytes(raw[4:] if len(raw) >= 4 else raw)

    opts: list[str] = []
    if job.get("name"):
        opts.append(f"--job-name={job['name']}")
    if job.get("partition"):
        opts.append(f"--partition={job['partition']}")
    nodes_n = val_num(job.get("node_count"))
    if nodes_n:
        opts.append(f"--nodes={nodes_n}")
    tasks_n = val_num(job.get("tasks"))
    if tasks_n:
        opts.append(f"--ntasks={tasks_n}")
    if job.get("nice") is not None:
        opts.append(f"--nice={job['nice']}")
    cpus_t = val_num(job.get("cpus_per_task"))
    if cpus_t:
        opts.append(f"--cpus-per-task={cpus_t}")
    mem_node = job.get("memory_per_node") or {}
    mem_cpu = job.get("memory_per_cpu") or {}
    if isinstance(mem_node, dict) and mem_node.get("set") and not mem_node.get("infinite"):
        opts.append(f"--mem={mem_node['number']}M")
    elif isinstance(mem_cpu, dict) and mem_cpu.get("set") and not mem_cpu.get("infinite"):
        opts.append(f"--mem-per-cpu={mem_cpu['number']}M")
    tlim = job.get("time_limit") or {}
    if isinstance(tlim, dict) and tlim.get("infinite"):
        opts.append("--time=UNLIMITED")
    elif val_num(tlim):
        opts.append(f"--time={val_num(tlim)}")
    tpj = gres_list(job.get("tres_per_job") or "")
    if tpj.startswith("gpu:"):
        opts.append(f"--gpus={tpj[len('gpu:'):]}")
    tpn = gres_list(job.get("tres_per_node") or "")
    if tpn:
        opts.append(f"--gres={tpn}")
    if job.get("features"):
        opts.append(f"--constraint={job['features']}")
    for flag, field in [("--output=", "standard_output"), ("--error=", "standard_error"), ("--input=", "standard_input")]:
        v = migrate_log(job.get(field) or "") if field != "standard_input" else (job.get(field) or "")
        if v:
            opts.append(f"{flag}{v}")
    if job.get("account"):
        opts.append(f"--account={job['account']}")
    if job.get("qos"):
        opts.append(f"--qos={job['qos']}")
    if job.get("wckey"):
        opts.append(f"--wckey={job['wckey']}")
    if job.get("requeue", True):
        opts.append("--requeue")
    else:
        opts.append("--no-requeue")
    flags = job.get("flags") or []
    if "KILL_INVALID_DEPENDENCY" in flags:
        opts.append("--kill-on-invalid-dep=yes")
    held = (bool(job.get("hold")) or job.get("state_reason") in ("JobHeldUser", "JobHeldAdmin")
            or "(failed)" in (job.get("dependency") or ""))
    if held:
        opts.append("--hold")

    (jdir / "options.json").write_text(json.dumps(opts, indent=2) + "\n", encoding="utf-8")
    manifest.append({
        "old_id": jid,
        "name": job.get("name") or str(jid),
        "user_name": job.get("user_name") or "",
        "user_id": int(job.get("user_id", 0)),
        "cwd": job.get("current_working_directory") or "/tmp",
        "hold": held,
        "dependency": job.get("dependency") or "",
    })

(save_dir / "transfer_plan.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
PY

    # Capture root-only job environment files if the initial pass was non-root.
    for jdir in "$save_dir"/[0-9]*; do
        [ -d "$jdir" ] || continue
        if [ ! -s "$jdir/environment" ]; then
            jid=$(basename "$jdir")
            as_root sh -c '
                for f in "$1"/hash.*/job."$2"/environment; do
                    if [ -f "$f" ]; then
                        tail -c +5 "$f"
                        exit 0
                    fi
                done
                exit 1
            ' sh "$state_loc" "$jid" > "$jdir/environment" 2>/dev/null || true
        fi
    done
    log_ok "Saved pending/held Slurm batch jobs into $save_dir"
}

replay_saved_jobs() {
    save_dir="$1"
    [ "$SKIP_JOBS" -eq 0 ] || return 0
    [ -f "$save_dir/transfer_plan.json" ] || return 0
    [ ! -f "$save_dir/complete" ] || return 0

    have python3 || die "python3 is required to replay saved jobs in $save_dir"
    log_step "Re-submitting saved waiting Slurm jobs into purr"

    python3 - "$save_dir" "$LINKS_DIR/sbatch" "$LINKS_DIR/squeue" "$LINKS_DIR/scontrol" <<'PY'
import hashlib
import json
import os
import pathlib
import pwd
import re
import subprocess
import sys

save_dir = pathlib.Path(sys.argv[1])
sbatch_bin = sys.argv[2]
squeue_bin = sys.argv[3]
scontrol_bin = sys.argv[4]

plan = json.loads((save_dir / "transfer_plan.json").read_text(encoding="utf-8"))
if not plan:
    (save_dir / "complete").write_text("", encoding="utf-8")
    sys.exit(0)

nonce_file = save_dir / "nonce"
if not nonce_file.exists():
    nonce_file.write_text(hashlib.sha256(os.urandom(32)).hexdigest()[:16] + "\n", encoding="utf-8")
nonce = nonce_file.read_text(encoding="utf-8").strip()

id_map: dict[int, int] = {}
ids_file = save_dir / "ids"
if ids_file.exists():
    for line in ids_file.read_text(encoding="utf-8").splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0].isdigit() and parts[1].isdigit():
            id_map[int(parts[0])] = int(parts[1])

SKIP_PREFIXES = (
    "SLURM_",
    "SBATCH_",
    "PURR_",
    "HYDRA_",
    "I_MPI_HYDRA_",
    "OMPI_MCA_plm_",
    "PRTE_MCA_plm_",
)

def remap_dep(dep_raw: str) -> str:
    if not dep_raw:
        return "0"
    cleaned = dep_raw.replace("(unfulfilled)", "")
    if "(failed)" in cleaned:
        return "0"
    out = []
    for token in re.split(r"([,?])", cleaned):
        if token in (",", "?", ""):
            out.append(token)
            continue
        m = re.match(r"^([A-Za-z]+:)([0-9]+)(.*)$", token)
        if m:
            old_ref = int(m.group(2))
            if old_ref in id_map:
                out.append(f"{m.group(1)}{id_map[old_ref]}{m.group(3)}")
            # Completed historical Slurm dependencies are already satisfied.
        else:
            out.append(token)
    joined = "".join(out).strip(",?")
    joined = re.sub(r"[,?]{2,}", ",", joined)
    return joined if joined else "0"

is_root = (os.geteuid() == 0)

for item in plan:
    old_id = int(item["old_id"])
    if old_id in id_map:
        continue
    jdir = save_dir / str(old_id)
    opts = json.loads((jdir / "options.json").read_text(encoding="utf-8"))
    dep_mapped = remap_dep(item.get("dependency") or "")

    env = {}
    env_file = jdir / "environment"
    if env_file.exists() and env_file.stat().st_size > 0:
        for entry in env_file.read_bytes().split(b"\x00"):
            if b"=" not in entry:
                continue
            k_b, v_b = entry.split(b"=", 1)
            k = k_b.decode("utf-8", errors="surrogateescape")
            if not k or k.startswith(SKIP_PREFIXES):
                continue
            env[k] = v_b.decode("utf-8", errors="surrogateescape")
    owner = pwd.getpwuid(item["user_id"])
    if not env:
        env = {"HOME": owner.pw_dir, "USER": owner.pw_name, "PATH": os.defpath}
    if "PURR_RUN_DIR" in os.environ:
        env["PURR_RUN_DIR"] = os.environ["PURR_RUN_DIR"]

    cwd = item.get("cwd") or "/tmp"
    if not os.path.isdir(cwd):
        raise SystemExit(f"restore the working directory for job {old_id} before replay")

    cmd = [
        sbatch_bin,
        "--parsable",
        *opts,
        f"--dependency={dep_mapped}",
        "--hold",
        f"--key=move-{nonce}-{old_id}",
    ]
    # Only the owner runs the client with the job's environment. Feed the
    # script over stdin so the migration archive can remain private.
    identity = {}
    if is_root and owner.pw_uid != 0:
        identity = dict(user=owner.pw_uid, group=owner.pw_gid,
                        extra_groups=os.getgrouplist(owner.pw_name, owner.pw_gid))
    elif owner.pw_uid != os.geteuid():
        raise SystemExit(f"cannot submit job {old_id} as its owner")
    with (jdir / "script").open("rb") as script:
        res = subprocess.run(cmd, cwd=cwd, env=env, stdin=script, capture_output=True, text=True, **identity)
    if res.returncode != 0:
        raise SystemExit(f"failed to transfer job {old_id} ({item['name']}): {res.stderr.strip()}")
    new_tok = res.stdout.strip().split(";")[0]
    if not new_tok.isdigit():
        raise SystemExit(f"unexpected sbatch output for job {old_id}: {res.stdout.strip()!r}")
    new_id = int(new_tok)
    id_map[old_id] = new_id
    with ids_file.open("a", encoding="utf-8") as fh:
        fh.write(f"{old_id} {new_id}\n")
    print(f"  [ok] job {old_id} ({item['name']}) -> purr job {new_id} (held={item['hold']})")

# Verify every staged job is held before releasing unheld ones.
for item in plan:
    new_id = id_map[int(item["old_id"])]
    chk = subprocess.run([squeue_bin, "--json", "-j", str(new_id)], capture_output=True, text=True)
    if chk.returncode != 0:
        raise SystemExit(f"squeue verification failed for migrated job {new_id}")
    jobs = json.loads(chk.stdout).get("jobs", [])
    if not jobs or not all(j.get("hold") for j in jobs):
        raise SystemExit(f"migrated job {new_id} was not held during staging; refusing to release")

for item in plan:
    if item["hold"]:
        continue
    new_id = id_map[int(item["old_id"])]
    rel = subprocess.run([scontrol_bin, "release", str(new_id)], capture_output=True, text=True)
    if rel.returncode != 0:
        raise SystemExit(f"failed to release unheld job {new_id}: {rel.stderr.strip()}")

(save_dir / "complete").write_text("", encoding="utf-8")
PY
}

purge_slurm_packages() {
    log_step "Purging legacy Slurm and Munge packages (--purge-slurm)"
    if have apt-get && have dpkg-query; then
        pkgs=$(dpkg-query -W -f '${db:Status-Abbrev} ${Package}\n' 'slurm*' 'libslurm*' 'munge*' 'libmunge*' 2>/dev/null \
            | awk '$1 ~ /^[ihr]/ && $2 != "purr" {print $2}' | tr '\n' ' ')
        if [ -n "$pkgs" ]; then
            # shellcheck disable=SC2086
            as_root env DEBIAN_FRONTEND=noninteractive apt-get remove -y $pkgs
        fi
    elif have dnf; then
        pkgs=$(rpm -qa 'slurm*' 'munge*' 2>/dev/null | tr '\n' ' ' || true)
        # shellcheck disable=SC2086
        [ -z "$pkgs" ] || as_root dnf remove -y $pkgs
    elif have zypper; then
        pkgs=$(rpm -qa 'slurm*' 'munge*' 2>/dev/null | tr '\n' ' ' || true)
        # shellcheck disable=SC2086
        [ -z "$pkgs" ] || as_root zypper --non-interactive remove $pkgs
    elif have yum; then
        pkgs=$(rpm -qa 'slurm*' 'munge*' 2>/dev/null | tr '\n' ' ' || true)
        # shellcheck disable=SC2086
        [ -z "$pkgs" ] || as_root yum remove -y $pkgs
    elif have pacman; then
        pkgs=$(pacman -Qq 2>/dev/null | grep -E '^(slurm|munge)' | tr '\n' ' ' || true)
        # shellcheck disable=SC2086
        [ -z "$pkgs" ] || as_root pacman -R --noconfirm $pkgs
    elif have apk; then
        pkgs=$(apk info 2>/dev/null | grep -E '^(slurm|munge)' | tr '\n' ' ' || true)
        # shellcheck disable=SC2086
        [ -z "$pkgs" ] || as_root apk del $pkgs
    fi

    log_ok "Package removal finished. Retain the migration archive in $SAVE_DIR."
}

select_systemd_service() {
    case "$ROLE" in
        single) printf 'purr.service\n'; return 0 ;;
        ctld)   printf 'purr-ctld.service\n'; return 0 ;;
        node)   printf 'purr-node.service\n'; return 0 ;;
        login)  printf 'purr-login.service\n'; return 0 ;;
    esac
    # auto: if slurmctld and slurmd were individually active on a multi-node cluster, match the role.
    if [ "$WAS_SLURMCTLD" -eq 1 ] && [ "$WAS_SLURMD" -eq 0 ]; then
        printf 'purr-ctld.service\n'
    elif [ "$WAS_SLURMCTLD" -eq 0 ] && [ "$WAS_SLURMD" -eq 1 ]; then
        printf 'purr-node.service\n'
    else
        printf 'purr.service\n'
    fi
}

run_self_test() {
    [ "$SELF_TEST" -eq 1 ] || return 0
    [ "$SERVICE_UNIT" = "purr.service" ] || return 0

    log_step "Verifying cgroup isolation, GPU fencing, accounting, and purr doctor"
    if [ -n "$("$LINKS_DIR/squeue" -h 2>/dev/null || true)" ]; then
        log_note "Queue is non-empty; skipping active self-test jobs and running purr doctor"
        "$PURR_BIN" doctor
        return 0
    fi
    state_now=$("$LINKS_DIR/sinfo" -h -o %t 2>/dev/null | sort -u | tr -d '[:space:]' || true)
    if [ "$state_now" != "idle" ]; then
        log_note "Node state is '$state_now'; skipping active self-test jobs and running purr doctor"
        "$PURR_BIN" doctor
        return 0
    fi

    cpu_got=$("$PURR_BIN" run --cpus 1 --mem 200M --time 2m --name purr-selftest -- nproc 2>&1 | tail -n 1)
    [ "$cpu_got" = "1" ] || die "CPU cgroup check failed (expected 1 CPU, got '$cpu_got')"
    log_ok "CPU cgroup cpuset isolation verified (nproc=1)"

    # shellcheck disable=SC2016
    mem_probe='d=/sys/fs/cgroup$(sed -n "s/^0:://p" /proc/self/cgroup)
while [ "$d" != /sys/fs/cgroup ] && [ -n "$d" ]; do
  m=$(cat "$d/memory.max" 2>/dev/null || echo max)
  [ "$m" = max ] || { echo "$m"; exit; }
  d=${d%/*}
done
echo none'
    mem_got=$("$PURR_BIN" run --cpus 1 --mem 200M --time 2m --name purr-selftest -- sh -c "$mem_probe" 2>&1 | tail -n 1)
    if [ "$mem_got" = "209715200" ]; then
        log_ok "Memory cgroup v2 enforcement verified (memory.max=209715200)"
    else
        log_note "Memory cgroup probe reported '$mem_got' (ConstrainRAMSpace may be disabled in cgroup.conf)"
    fi

    if [ -e /dev/nvidia0 ]; then
        not_enforced=$("$LINKS_DIR/scontrol" show node "$NODE_SHORT" 2>/dev/null | sed -n 's/.*NotEnforced=//p')
        case "$not_enforced" in
            *devices*)
                log_note "GPU device fencing is not enabled in cgroup.conf (ConstrainDevices=no)"
                ;;
            *)
                no_gpu=$("$PURR_BIN" run --cpus 1 --mem 200M --time 2m --name purr-selftest -- \
                    sh -c '(: </dev/nvidia0) 2>/dev/null && echo 1 || echo 0' 2>&1 | tail -n 1)
                [ "$no_gpu" = "0" ] || die "GPU fencing check failed: non-GPU job opened /dev/nvidia0"
                log_ok "Non-GPU job blocked from opening /dev/nvidia0"

                if "$LINKS_DIR/scontrol" show node "$NODE_SHORT" 2>/dev/null | grep -q 'shard:'; then
                    gpu_arg="--shards 1"
                else
                    gpu_arg="--gpu"
                fi
                # shellcheck disable=SC2086,SC2016
                yes_gpu=$("$PURR_BIN" run --cpus 1 --mem 200M --time 2m --name purr-selftest $gpu_arg -- \
                    sh -c '[ -n "${CUDA_VISIBLE_DEVICES:-}" ] && (: </dev/nvidia0) 2>/dev/null && echo 1 || echo 0' 2>&1 | tail -n 1)
                [ "$yes_gpu" = "1" ] || die "GPU job could not access /dev/nvidia0 under $gpu_arg"
                log_ok "GPU job granted /dev/nvidia0 access ($gpu_arg)"

                if have nvidia-smi && ! nvidia-smi -L >/dev/null 2>&1; then
                    nvml_msg=$({ nvidia-smi -L 2>&1 || true; } | head -n 1)
                    log_warn "host nvidia-smi failed ($nvml_msg); reboot to align NVIDIA kernel module and NVML"
                fi
                ;;
        esac
    fi

    acct_state=$("$LINKS_DIR/sacct" -X -n -P --name purr-selftest -o State 2>/dev/null | tail -n 1)
    [ "$acct_state" = "COMPLETED" ] || die "sacct accounting check failed (got '$acct_state')"
    log_ok "Accounting record verified (COMPLETED)"
    "$PURR_BIN" doctor
}

TRANSFER_INCOMPLETE=0
transfer_warning() {
    TRANSFER_INCOMPLETE=1
    log_warn "$*"
}

cleanup() {
    reopen_slurm
    rm -rf "$WORK_DIR"
}
main() {
    WORK_DIR=$(mktemp -d)
    trap cleanup EXIT
    trap 'exit 1' INT TERM

    log_section "purr automatic installer & Slurm transition"
    resolve_version

    SLURM_SQUEUE=$(find_real_slurm_bin squeue || true)
    SLURM_SCONTROL=$(find_real_slurm_bin scontrol || true)
    SLURM_SINFO=$(find_real_slurm_bin sinfo || true)
    SLURM_SACCT=$(find_real_slurm_bin sacct || true)
    SLURM_SACCTMGR=$(find_real_slurm_bin sacctmgr || true)
    SLURM_SCRONTAB=$(find_real_slurm_bin scrontab || true)
    SLURM_SCANCEL=$(find_real_slurm_bin scancel || true)
    SLURM_CTLD_BIN=$(find_real_slurm_bin slurmctld || true)
    SLURM_D_BIN=$(find_real_slurm_bin slurmd || true)

    WAS_SLURMCTLD=0
    WAS_SLURMD=0
    systemd_active slurmctld && WAS_SLURMCTLD=1
    systemd_active slurmd && WAS_SLURMD=1

    SLURM_PRESENT=0
    if [ "$WAS_SLURMCTLD" -eq 1 ] || [ "$WAS_SLURMD" -eq 1 ] || [ -n "$SLURM_CTLD_BIN" ] || [ -n "$SLURM_D_BIN" ] || [ -n "$SLURM_SQUEUE" ]; then
        SLURM_PRESENT=1
    fi

    SAVE_DIR=$(default_save_dir)
    case "$SAVE_DIR" in
        /*) ;;
        *) SAVE_DIR="$PWD/$SAVE_DIR" ;;
    esac
    PURR_BIN=""

    if [ "$SLURM_PRESENT" -eq 1 ]; then
        log_note "Detected Slurm installation (slurmctld_active=$WAS_SLURMCTLD, slurmd_active=$WAS_SLURMD)"
    else
        log_note "No existing Slurm installation detected; performing clean purr setup"
    fi

    # Step 1: Install purr binaries & units (leaves running Slurm untouched).
    install_local_or_remote_purr

    if [ "$(uname -s)" = "Darwin" ]; then
        if [ "$DRY_RUN" -eq 0 ]; then
            "$PURR_BIN" links "$LINKS_DIR"
            log_ok "Created Slurm client command links in $LINKS_DIR"
            "$PURR_BIN" doctor || true
        fi
        exit 0
    fi

    # Step 2: Validate existing slurm.conf before touching running Slurm.
    if [ -f "$SLURM_CONF_PATH" ]; then
        log_step "Validating $SLURM_CONF_PATH with purr check"
        if [ -x "$PURR_BIN" ]; then
            if ! check_out=$("$PURR_BIN" check --config "$SLURM_CONF_PATH" 2>&1); then
                printf '%s\n' "$check_out" >&2
                die "purr check reported severe incompatibilities in $SLURM_CONF_PATH; Slurm was left untouched"
            fi
            log_ok "$(printf '%s\n' "$check_out" | tail -n 1)"
        else
            log_note "[dry-run] purr binary not yet installed; will run 'purr check --config $SLURM_CONF_PATH' before cutover"
        fi
    fi

    # Step 3: If Slurm is running, drain/wait, archive queue + sacct history, and stop Slurm.
    if [ "$WAS_SLURMCTLD" -eq 1 ] || [ "$WAS_SLURMD" -eq 1 ]; then
        if systemd_active purr || systemd_active purr-ctld || systemd_active purr-node; then
            die "both Slurm and purr services are active simultaneously; inspect running jobs before transitioning"
        fi

        active_jobs=""
        if [ "$WAS_SLURMCTLD" -eq 1 ] && [ -n "$SLURM_SQUEUE" ]; then
            active_jobs=$("$SLURM_SQUEUE" -h -t RUNNING,COMPLETING,SUSPENDED,CONFIGURING -o '%i %j %u %M' 2>/dev/null || true)
        fi

        if [ "$DRY_RUN" -eq 1 ]; then
            log_note "[dry-run] Slurm is active."
            if [ -n "$active_jobs" ]; then
                log_note "[dry-run] Currently running Slurm jobs (mode=$HOW):"
                printf '%s\n' "$active_jobs" | sed 's/^/         /'
            fi
            if [ "$WAS_SLURMCTLD" -eq 1 ] && [ -n "$SLURM_SQUEUE" ]; then
                pend_n=$("$SLURM_SQUEUE" -a -h -r -t PENDING -o %i 2>/dev/null | wc -l | tr -d ' ')
                log_note "[dry-run] Would archive $pend_n pending job(s) + sacct history to $SAVE_DIR"
            fi
            log_note "[dry-run] Would stop Slurm services (purge_slurm=$PURGE_SLURM), run 'purr links $LINKS_DIR', and start $(select_systemd_service)"
            exit 0
        fi

        if [ -n "$active_jobs" ] && [ "$HOW" = "ask" ]; then
            log_err "Slurm currently has running jobs:"
            printf '%s\n' "$active_jobs" | sed 's/^/         /' >&2
            log_note "Re-run with --wait to drain and wait for them to finish, or --now to requeue batch jobs and end interactive sessions."
            exit 1
        fi

        if [ "$WAS_SLURMCTLD" -eq 1 ]; then
            [ -n "$SLURM_SCONTROL" ] && [ -n "$SLURM_SQUEUE" ] || die "The running controller needs its Slurm scontrol and squeue clients."
            if [ -e "$SAVE_DIR" ] && [ -n "$(ls -A "$SAVE_DIR")" ]; then
                die "Choose a fresh --save-dir to avoid overwriting an earlier migration in $SAVE_DIR"
            fi
            (umask 077 && mkdir -p "$SAVE_DIR" && chmod 700 "$SAVE_DIR")
            log_step "Draining Slurm node/partitions so no new jobs start during cutover"
            SLURM_DRAINED=1
            if [ "$WAS_SLURMD" -eq 1 ]; then
                as_root "$SLURM_SCONTROL" update NodeName="$NODE_SHORT" State=DRAIN Reason="transitioning to purr"
            fi
            if [ -n "$SLURM_SINFO" ]; then
                for part in $("$SLURM_SINFO" -h -o %R 2>/dev/null | sort -u || true); do
                    as_root "$SLURM_SCONTROL" update PartitionName="$part" State=DRAIN
                done
            fi

            if [ "$HOW" = "wait" ] && [ -n "$active_jobs" ]; then
                log_note "Waiting for running Slurm jobs to finish (Ctrl-C undrains and aborts):"
                printf '%s\n' "$active_jobs" | sed 's/^/         /'
                while [ -n "$("$SLURM_SQUEUE" -h -t RUNNING,COMPLETING,SUSPENDED,CONFIGURING -o %i 2>/dev/null || true)" ]; do
                    sleep 5
                done
            elif [ "$HOW" = "now" ] && [ -n "$active_jobs" ]; then
                log_step "Requeueing running batch jobs and ending interactive sessions (--now)"
                "$SLURM_SQUEUE" -h -t RUNNING,SUSPENDED,CONFIGURING -O 'JobID:20,BatchFlag:4,Name:60' > "$WORK_DIR/running.txt"
                while read -r r_id r_batch r_name; do
                    [ -n "$r_id" ] || continue
                    if [ "$r_batch" != "1" ]; then
                        log_warn "Ending interactive session $r_id ($r_name)"
                        [ -z "$SLURM_SCANCEL" ] || as_root "$SLURM_SCANCEL" "$r_id"
                    else
                        as_root "$SLURM_SCONTROL" requeuehold "$r_id" 2>/dev/null \
                            || die "could not requeue running batch job $r_id ($r_name); retry with --wait"
                    fi
                done < "$WORK_DIR/running.txt"
                i=0
                while [ "$i" -lt 60 ]; do
                    [ -z "$("$SLURM_SQUEUE" -h -t RUNNING,COMPLETING,SUSPENDED,CONFIGURING -o %i 2>/dev/null || true)" ] && break
                    sleep 1
                    i=$((i + 1))
                done
            fi
        fi

        if [ "$WAS_SLURMCTLD" -eq 1 ]; then
            remaining=$("$SLURM_SQUEUE" -h -t RUNNING,COMPLETING,SUSPENDED,CONFIGURING -o %i) || die "Unable to verify the Slurm drain"
            [ -z "$remaining" ] || die "Slurm still has active jobs. Wait for them before switching."
            save_slurm_jobs_and_history "$SAVE_DIR"
            max_saved=$(cat "$SAVE_DIR/max_job_id" 2>/dev/null || echo 0)
            bump_first_job_id_if_needed "$SLURM_CONF_PATH" "$max_saved" "$SAVE_DIR"
        fi

        log_step "Stopping and disabling Slurm daemons"
        SLURM_STOPPED=1
        if [ -d /run/systemd/system ] && have systemctl; then
            as_root systemctl disable --now slurmd slurmctld slurmdbd slurmrestd 2>/dev/null || true
            if [ "$PURGE_SLURM" -eq 1 ]; then
                as_root systemctl disable --now munge 2>/dev/null || true
            fi
        fi
        if systemd_active slurmctld || systemd_active slurmd; then
            die "Slurm services did not stop cleanly"
        fi
        log_ok "Slurm daemons stopped"
    fi

    if [ "$DRY_RUN" -eq 1 ]; then
        log_note "[dry-run] Would run '$PURR_BIN links $LINKS_DIR' and enable/start $(select_systemd_service)"
        exit 0
    fi

    if [ "$PURGE_SLURM" -eq 1 ] && [ "$SLURM_PRESENT" -eq 1 ]; then
        backup_controller_spool
    fi

    # Step 4: Import historical Slurm accounting records into purr's store before starting the daemon,
    #         then link Slurm commands and start purr.
    if [ "$WAS_SLURMCTLD" -eq 1 ] && ! systemd_active purr.service && ! systemd_active purr-ctld.service; then
        import_offline_history_into_purr_store "$SAVE_DIR"
    fi

    log_step "Linking Slurm commands into $LINKS_DIR"
    as_root mkdir -p "$LINKS_DIR"
    as_root "$PURR_BIN" links "$LINKS_DIR"
    log_ok "Linked sbatch, srun, squeue, scontrol, sacct, ... -> $PURR_BIN in $LINKS_DIR"

    SERVICE_UNIT=$(select_systemd_service)
    if [ -d /run/systemd/system ] && have systemctl; then
        log_step "Enabling and starting $SERVICE_UNIT"
        as_root systemctl daemon-reload
        as_root systemctl enable "$SERVICE_UNIT" >/dev/null 2>&1 || true
        if systemd_active "$SERVICE_UNIT"; then
            as_root systemctl reload-or-restart "$SERVICE_UNIT"
        else
            as_root systemctl start "$SERVICE_UNIT"
        fi

        if [ "$SERVICE_UNIT" = "purr.service" ] || [ "$SERVICE_UNIT" = "purr-ctld.service" ]; then
            ready=0
            i=0
            while [ "$i" -lt 50 ]; do
                if "$LINKS_DIR/sinfo" -h -o %t 2>/dev/null | grep -qE '^(idle|mix|alloc|comp|drain|drng)'; then
                    ready=1
                    break
                fi
                sleep 0.2
                i=$((i + 1))
            done
            [ "$ready" -eq 1 ] || die "$SERVICE_UNIT started, but sinfo did not report ready; check 'journalctl -u $SERVICE_UNIT'"
            as_root "$PURR_BIN" on >/dev/null 2>&1 || true
        fi
        log_ok "$("$PURR_BIN" version) is active ($SERVICE_UNIT)"
    else
        log_warn "systemd is not active on this host; start the daemon directly with: $PURR_BIN daemon"
    fi

    # Step 5: Self-test and transfer Slurm accounts/QOS/reservations/scrontabs + pending/held jobs.
    if [ -d /run/systemd/system ] && have systemctl && systemd_active "$SERVICE_UNIT"; then
        if [ "$WAS_SLURMCTLD" -eq 1 ]; then
            import_live_slurm_metadata_into_purr "$SAVE_DIR"
        fi
        run_self_test
        if [ "$WAS_SLURMCTLD" -eq 1 ]; then
            replay_saved_jobs "$SAVE_DIR"
        fi
    fi

    if [ "$PURGE_SLURM" -eq 1 ] && [ "$SLURM_PRESENT" -eq 1 ]; then
        systemd_active "$SERVICE_UNIT" || die "purr service unavailable. Slurm packages were retained."
        [ "$TRANSFER_INCOMPLETE" -eq 0 ] || die "Transfer incomplete. Slurm packages were retained. Review $SAVE_DIR."
        purge_slurm_packages
    fi

    if [ "$TRANSFER_INCOMPLETE" -eq 1 ]; then
        log_warn "purr started with incomplete transfers. Review $SAVE_DIR and the preceding warnings."
    else
        log_section "purr transition complete"
    fi
    if [ -x "$PURR_BIN" ] && [ -d /run/systemd/system ] && systemd_active "$SERVICE_UNIT"; then
        "$PURR_BIN" queue || true
    fi
    case ":$PATH:" in
        *":$LINKS_DIR:"*) ;;
        *) log_warn "$LINKS_DIR is not in your current PATH; add 'export PATH=$LINKS_DIR:\$PATH'" ;;
    esac
    log_note "Open shells may cache old command paths: run 'hash -r' (bash/sh) or 'rehash' (zsh)."
    if [ "$SLURM_PRESENT" -eq 1 ] && [ "$PURGE_SLURM" -eq 0 ]; then
        log_note "Slurm packages and state were left intact (disabled) for rollback; see docs/installation.md#going-back."
    fi
}

main "$@"
