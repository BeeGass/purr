#!/bin/sh
# Installs purr from its latest release, into ~/.local, or as root into /usr/local. Download this
# file, have a look at it, and run it with sh.
#
# PREFIX names another place, VERSION (such as 0.2.2) another release, and PURR_LIBC=musl forces
# the static musl build on x86_64 or aarch64 Linux. On a Mac you get the client, which submits
# jobs to a cluster of Linux machines.
set -eu

fail() {
    echo "purr: $*" >&2
    exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }
fetch() {
    if have curl; then
        curl -fsSL --proto '=https' "$1"
    else
        wget -qO- "$1"
    fi
}

needs_musl() {
    if [ "${PURR_LIBC:-}" = musl ]; then
        return 0
    fi
    if [ -f /etc/alpine-release ]; then
        return 0
    fi
    if ! have ldd; then
        return 0
    fi
    ldd_out=$(ldd --version 2>&1 || true)
    case $ldd_out in
        *musl*) return 0 ;;
    esac
    glibc_ver=$(printf '%s\n' "$ldd_out" | sed -n '1s/.* \([0-9][0-9]*\.[0-9][0-9]*\)$/\1/p')
    case $glibc_ver in
        2.[0-9] | 2.1[0-9] | 2.2[0-7]) return 0 ;;
    esac
    return 1
}

repository=https://github.com/BeeGass/purr
have curl || have wget || fail "needs curl or wget"
if [ -z "${PREFIX:-}" ]; then
    if [ "$(id -u)" = 0 ]; then PREFIX=/usr/local; else PREFIX=$HOME/.local; fi
fi
if [ -z "${VERSION:-}" ]; then
    latest=$(fetch https://api.github.com/repos/BeeGass/purr/releases/latest)
    VERSION=$(echo "$latest" | sed -n 's/.*"tag_name": *"v\([^"]*\)".*/\1/p')
    [ -n "$VERSION" ] || fail "cannot find out which version is the latest; set VERSION"
fi

case $(uname -s)-$(uname -m) in
    Linux-x86_64)
        if needs_musl; then platform=linux-x86_64-musl; else platform=linux-x86_64; fi
        ;;
    Linux-aarch64 | Linux-arm64)
        if needs_musl; then platform=linux-aarch64-musl; else platform=linux-aarch64; fi
        ;;
    Linux-ppc64le) platform=linux-ppc64le ;;
    Linux-riscv64) platform=linux-riscv64 ;;
    Darwin-*) platform=macos ;;
    *) fail "there is no release for $(uname -s) on $(uname -m)" ;;
esac
name=purr-$VERSION-$platform
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

echo "purr $VERSION for $platform"
fetch "$repository/releases/download/v$VERSION/$name.tar.gz" >"$work/$name.tar.gz"
fetch "$repository/releases/download/v$VERSION/SHA256SUMS" >"$work/SHA256SUMS"
cd "$work"
grep " $name.tar.gz\$" SHA256SUMS >expected || fail "the release does not list $name.tar.gz"
if have sha256sum; then
    sha256sum -c expected >/dev/null || fail "the download is damaged"
else
    shasum -a 256 -c expected >/dev/null || fail "the download is damaged"
fi
tar -xzf "$name.tar.gz"

mkdir -p "$PREFIX/bin"
# Renamed into place, so that a daemon that runs the old one is not disturbed.
for prog in purr purr-daemon; do
    if [ -f "$name/$prog" ]; then
        cp "$name/$prog" "$PREFIX/bin/.$prog.new"
        chmod 755 "$PREFIX/bin/.$prog.new"
        mv "$PREFIX/bin/.$prog.new" "$PREFIX/bin/$prog"
    fi
done
if [ -d "$name/lib" ]; then
    mkdir -p "$PREFIX/lib/purr"
    cp "$name"/lib/libpmi*.so "$PREFIX/lib/purr/" 2>/dev/null || true
fi
if [ -f "$name/man/purr.1" ]; then
    mkdir -p "$PREFIX/share/man/man1"
    cp "$name/man/purr.1" "$PREFIX/share/man/man1/purr.1"
fi
if [ -d "$name/completions" ]; then
    mkdir -p "$PREFIX/share/bash-completion/completions" \
        "$PREFIX/share/zsh/site-functions" \
        "$PREFIX/share/fish/vendor_completions.d"
    [ ! -f "$name/completions/purr.bash" ] || cp "$name/completions/purr.bash" "$PREFIX/share/bash-completion/completions/purr"
    [ ! -f "$name/completions/_purr" ] || cp "$name/completions/_purr" "$PREFIX/share/zsh/site-functions/_purr"
    [ ! -f "$name/completions/purr.fish" ] || cp "$name/completions/purr.fish" "$PREFIX/share/fish/vendor_completions.d/purr.fish"
fi
if [ -d "$name/systemd" ] && [ "$(id -u)" = 0 ] && [ -d /etc/systemd/system ]; then
    for unit in purr.service purr-ctld.service purr-node.service purr-login.service; do
        if [ -f "$name/systemd/$unit" ]; then
            cp "$name/systemd/$unit" "/etc/systemd/system/$unit"
        fi
    done
fi

echo "installed as $PREFIX/bin/purr"
case :$PATH: in
    *":$PREFIX/bin:"*) ;;
    *) echo "$PREFIX/bin is not in your PATH" ;;
esac
echo "next: run '$PREFIX/bin/purr doctor' to check readiness, or see $repository/blob/main/docs/getting-started.md"
