#!/usr/bin/env bash
# Runs at image build time: fetches the distribution's kernel packages and keeps
# the boot image and the few modules the guest needs.
#
#   kernel.sh OUT_DIR [VERSION]
set -euo pipefail

mkdir -p "$1"
out=$(realpath "$1")
kver=${2:-}

# 9p carries /in and /out; the rest is for simulating clusters in one guest
# (links, latency and loss, partitions) and for overlay roots.
modules=(
    9p 9pnet_virtio
    veth dummy bridge br_netfilter macvlan vxlan tcp_diag
    sch_netem sch_tbf sch_htb
    nf_tables nft_compat nft_chain_nat nft_ct nft_limit nft_log nft_masq nft_nat nft_reject_inet
    overlay
)

if [[ -z $kver ]]; then
    kver=$(apt-cache depends linux-image-virtual |
        sed -n 's/^ *Depends: linux-image-\([0-9].*\)$/\1/p' | head -n 1)
fi
[[ -n $kver ]] || {
    echo "kernel.sh: cannot determine the kernel version" >&2
    exit 1
}

work=$(mktemp -d)
cd "$work"
apt-get download "linux-image-$kver" "linux-modules-$kver"
for deb in ./*.deb; do
    dpkg-deb -x "$deb" pkg
done
rm -- ./*.deb

# modprobe and depmod look under <base>/lib/modules.
ln -s usr/lib pkg/lib
depmod -b pkg "$kver"

tree=$out/modules/$kver
mkdir -p "$tree"
cp "pkg/usr/lib/modules/$kver"/modules.{builtin,builtin.modinfo,order} "$tree/"
for name in "${modules[@]}"; do
    modprobe -d "$work/pkg" -S "$kver" --show-depends "$name"
done | awk '$1 == "insmod" { print $2 }' | sort -u |
    while read -r ko; do
        install -D -m 0644 "$ko" "$tree/${ko#*/lib/modules/"$kver"/}"
    done

install -m 0644 "pkg/boot/vmlinuz-$kver" "$out/vmlinuz"
echo "$kver" >"$out/kernel-version"

cd /
rm -rf -- "$work"
