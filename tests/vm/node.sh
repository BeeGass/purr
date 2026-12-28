#!/usr/bin/env bash
# For cached test images with libcrypto but no openssl command.
set -euo pipefail
[[ -d /.vmctl ]]
if [[ ! -x /usr/bin/openssl && -x /in/fixture-openssl ]]; then
    install -m 755 /in/fixture-openssl /run/purr-test-openssl
    /run/purr-test-openssl version
fi
exec /in/node
