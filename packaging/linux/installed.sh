#!/bin/sh
# Runs after the package was installed, or has replaced an older one.
set -e
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
    # Only what is running already. Jobs and their sessions go on meanwhile.
    systemctl try-restart purr.service purr-ctld.service purr-node.service purr-login.service || true
fi
