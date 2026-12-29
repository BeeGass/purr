#!/usr/bin/env bash
# A two-package guest with no GPU or network passthrough.
set -euo pipefail
cd -- "$(dirname -- "$0")/../.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/in"
cargo test -p purr --test cluster --no-run --locked --message-format=json |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' > "$work/files"
binary=$(grep '/purr$' "$work/files" | tail -n 1)
cluster=$(grep '/cluster-' "$work/files" | tail -n 1)
install -m755 "$binary" "$work/in/purr"
install -m755 "$cluster" "$work/in/cluster"
printf '%s\n' "$binary" > "$work/in/binary-path"
cat > "$work/in/check.sh" <<'GUEST'
#!/usr/bin/env bash
set -euo pipefail
[[ $PURR_VM == 1 && ! -e /dev/nvidia0 ]]
binary=$(cat /in/binary-path)
[[ $binary = /*/purr && $binary != /out/* && $binary != /in/* ]]
install -Dm755 /in/purr "$binary"
systemctl start user@1001.service
cd /home/alice
export XDG_RUNTIME_DIR=/run/user/1001 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1001/bus
exec runuser -u alice -- /in/cluster sockets:: --ignored --nocapture --test-threads=1
GUEST
tests/vm/run.sh --systemd --cpus 4 --sockets 2 --mem 1792 --timeout 120 --out "$work/out" "$work/in" check.sh
install -m644 tests/vm/{lib,socket-gpu}.sh "$work/in"
tests/vm/run.sh --cpus 4 --sockets 2 --mem 1792 --timeout 120 --out "$work/out-gpu" "$work/in" socket-gpu.sh
