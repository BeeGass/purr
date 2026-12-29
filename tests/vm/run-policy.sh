#!/usr/bin/env bash
# Only the guest installs the helper or starts a private user service.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/in"
executables() {
    cargo "$@" --locked --message-format=json |
        sed -n 's/.*"executable":"\([^"]*\)".*/\1/p'
}
runner=$(executables build --manifest-path policy/Cargo.toml | grep '/purr-policy$' | tail -n 1)
tokens=$(executables test -p purr-ctld --test tokens --no-run | grep '/tokens-' | tail -n 1)
install -m755 "$tokens" "$work/in/tokens"
executables test -p purr --test cluster --no-run > "$work/files"
binary=$(grep '/purr$' "$work/files" | tail -n 1)
cluster=$(grep '/cluster-' "$work/files" | tail -n 1)
install -m755 "$runner" "$work/in/purr-policy"
install -m755 "$binary" "$work/in/purr"
install -m755 "$cluster" "$work/in/cluster"
# CARGO_BIN_EXE_purr is an absolute path embedded in the cluster test binary.
printf '%s\n' "$binary" > "$work/in/binary-path"
cat > "$work/in/check.sh" <<'GUEST'
#!/usr/bin/env bash
set -euo pipefail
[[ ${PURR_VM:-} == 1 ]]
binary=$(cat /in/binary-path)
[[ $binary = /*/purr && $binary != /out/* && $binary != /in/* ]]
install -Dm755 /in/purr "$binary"
install -Dm755 /in/purr-policy /usr/libexec/purr/purr-policy
/in/tokens required_tenants_filter --nocapture
systemctl start user@1001.service
cd /home/alice
export XDG_RUNTIME_DIR=/run/user/1001 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1001/bus
runuser -u alice -- systemctl --user show-environment >/dev/null
exec runuser -u alice -- /in/cluster policy:: --ignored --nocapture --test-threads=1
GUEST
tests/vm/run.sh --systemd --cpus 2 --mem 2048 --timeout 120 --out "$work/out" "$work/in" check.sh
