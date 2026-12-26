#!/usr/bin/env bash
# Runs at image build time: adds the kernel modules to the guest tree and turns
# the tree into a disk image, without mounting anything.
#
#   mkdisk.sh ROOT_TREE KERNEL_DIR OUT_DIR
set -euo pipefail

root=$1 kernel=$2 out=$3
kver=$(<"$kernel/kernel-version")

mkdir -p "$out" "$root/usr/lib/modules"
cp "$kernel/vmlinuz" "$kernel/kernel-version" "$out/"
cp -a "$kernel/modules/$kver" "$root/usr/lib/modules/"
depmod -b "$root" "$kver"

# A sparse 8 GiB ext4 filled straight from the directory tree, then compressed.
# Guest writes go to a throwaway overlay.
raw=$(mktemp)
truncate -s 8G "$raw"
mke2fs -q -F -t ext4 -L vmroot -O '^has_journal' -N 262144 \
    -E lazy_itable_init=0 -d "$root" "$raw"
qemu-img convert -f raw -O qcow2 -c -o compression_type=zstd "$raw" "$out/rootfs.qcow2"
chmod 0644 "$out/rootfs.qcow2"
rm -- "$raw"
