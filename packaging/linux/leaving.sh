#!/bin/sh
# Runs before the package is removed, and in some package managers before it is replaced.
set -e
case "${1:-}" in
    upgrade | 1) exit 0 ;;
esac
if [ -d /run/systemd/system ]; then
    systemctl disable --now purr.service purr-ctld.service purr-node.service purr-login.service || true
fi
