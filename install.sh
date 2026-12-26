#!/bin/sh
# Installs purr from its latest release, into ~/.local, or as root into /usr/local. Download this
# file, have a look at it, and run it with sh.
#
# PREFIX names another place, and VERSION (such as 0.1.0) another release. On a Mac you get the
# client, which submits jobs to a cluster of Linux machines.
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
    Linux-x86_64) platform=linux-x86_64 ;;
    Linux-aarch64 | Linux-arm64) platform=linux-aarch64 ;;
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
cp "$name/purr" "$PREFIX/bin/.purr.new"
chmod 755 "$PREFIX/bin/.purr.new"
mv "$PREFIX/bin/.purr.new" "$PREFIX/bin/purr"
if [ -d "$name/systemd" ] && [ "$(id -u)" = 0 ] && [ -d /etc/systemd/system ]; then
    cp "$name/systemd/purr.service" "$name/systemd/purr-node.service" \
        "$name/systemd/purr-login.service" /etc/systemd/system/
fi

echo "installed as $PREFIX/bin/purr"
case :$PATH: in
    *":$PREFIX/bin:"*) ;;
    *) echo "$PREFIX/bin is not in your PATH" ;;
esac
echo "how to go on: $repository/blob/main/docs/getting-started.md"
