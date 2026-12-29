#!/usr/bin/env bash
# Fallback-safe RUSTC_WRAPPER (`scripts/rustc-wrapper.sh`, `chmod +x`).
# IMPORTANT: Must use `#!/usr/bin/env bash`, NOT `#!/usr/bin/env sh`! On Debian/Ubuntu Linux,
# `/bin/sh` (`dash`) strips hyphenated environment variable names such as
# `CARGO_BIN_EXE_my-cli-bin` at shell startup before `exec "$@"`, breaking integration tests
# that inspect `env!("CARGO_BIN_EXE_...")`.
case "${1:-}" in
  *clippy-driver*) exec "$@" ;;
esac
if command -v sccache >/dev/null 2>&1; then
  exec sccache "$@"
else
  exec "$@"
fi
