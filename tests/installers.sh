#!/bin/sh
# Run from the repository root with sh tests/installers.sh.
set -eu
umask 077
fixture=$(mktemp -d "${TMPDIR:-/tmp}/purr-installers.XXXXXXXX")
trap 'rm -rf "$fixture"' EXIT
trap 'exit 1' HUP INT TERM

fail() {
    echo "installer test failed: $*" >&2
    exit 1
}

expect() {
    [ "$1" = "$2" ] || fail "expected '$2', got '$1'"
}

# Keep installer defaults inside the fixture. Any network, privilege or service
# change attempt must fail the test even if the installer ignores its exit code.
export HOME="$fixture/home" TMPDIR="$fixture" PATH="$fixture/bin:/usr/bin:/bin"
export XDG_RUNTIME_DIR="$fixture/run" XDG_CONFIG_HOME="$fixture/config"
export XDG_DATA_HOME="$fixture/data" XDG_STATE_HOME="$fixture/state"
export SLURM_CONF="$fixture/absent.conf"
mkdir "$fixture/bin" "$HOME"
cat > "$fixture/bin/systemctl" <<'STUB'
#!/bin/sh
if [ "${0##*/}" = systemctl ] && [ "${1:-}" = is-active ]; then
    exit 3
fi
echo "$0 $*" >> "$HOME/unexpected"
exit 1
STUB
chmod +x "$fixture/bin/systemctl"
for cmd in curl wget sudo; do
    ln -s systemctl "$fixture/bin/$cmd"
done

for installer in install-coexist.sh install-transition.sh; do
    sh "$installer" --help > "$fixture/help"
    grep -Fq -- '--dry-run' "$fixture/help" || fail "$installer help"
    sh "$installer" --dry-run --version 0.2.0 --prefix "$fixture/prefix" \
        --links-dir "$fixture/links" > "$fixture/preview"
    grep -Fq '[dry-run]' "$fixture/preview" || fail "$installer preview"
    grep -Fq 'purr-0.2.0-linux-' "$fixture/preview" || fail "$installer version"
    [ ! -e "$fixture/prefix" ] && [ ! -e "$fixture/links" ] || fail "$installer wrote files"
    [ ! -e "$HOME/unexpected" ] || fail "$(cat "$HOME/unexpected")"
done

# Only source definitions. Refuse to source the copy if the entry point changes.
expect "$(tail -n 1 install-transition.sh)" 'main "$@"'
sed '$d' install-transition.sh > "$fixture/transition-functions.sh"
set --
# shellcheck source=/dev/null
. "$fixture/transition-functions.sh"
as_root() { "$@"; }

expect "$(controller_spool "$SLURM_CONF")" /var/spool/slurmctld
expect "$(resolve_purr_state_dir "$SLURM_CONF")" /var/lib/purr
SLURM_CONF_PATH="$fixture/slurm.conf"
printf 'ClusterName=test\n' > "$SLURM_CONF_PATH"
expect "$(controller_spool "$SLURM_CONF_PATH")" /var/spool/slurmctld
expect "$(resolve_purr_state_dir "$SLURM_CONF_PATH")" /var/spool/slurmctld/purr
printf 'StateSaveLocation=/var/spool/slurmctld\n' >> "$SLURM_CONF_PATH"
expect "$(resolve_purr_state_dir "$SLURM_CONF_PATH")" /var/spool/slurmctld/purr
printf '  StateSaveLocation = %s/spool/ # custom location\n' "$fixture" >> "$SLURM_CONF_PATH"
expect "$(controller_spool "$SLURM_CONF_PATH")" "$fixture/spool/"
expect "$(resolve_purr_state_dir "$SLURM_CONF_PATH")" "$fixture/spool/purr"

SAVE_DIR="$fixture/archive"
mkdir "$fixture/spool"
printf 'preserved job\n' > "$fixture/spool/job_state"
printf 'preserved reservation\n' > "$fixture/spool/resv_state"
printf 'unrelated\n' > "$fixture/spool/unrelated"
backup_controller_spool
for file in job_state resv_state; do
    cmp "$fixture/spool/$file" "$SAVE_DIR/spool-backup/$file"
done
[ ! -e "$SAVE_DIR/spool-backup/unrelated" ] || fail "copied unrelated spool file"

db_dir="$SAVE_DIR/db"
mkdir "$db_dir"
sql_loc=slurm_acct_db
dump_tool=fixture_dump
fixture_dump() {
    expect "$*" "--single-transaction --quick $sql_loc"
    printf '%s\n' "$dump_text"
    return "$dump_status"
}
dump_status=0
dump_text='complete snapshot'
archive_sql
snapshot="$db_dir/$sql_loc.sql.gz"
expect "$(gzip -dc "$snapshot")" "$dump_text"

# A failing exporter can still write data. Preserve the last valid archive.
dump_status=1
dump_text='partial snapshot'
if (archive_sql) > "$fixture/failed-dump.log" 2>&1; then
    fail "accepted a partial SQL dump"
fi
grep -Fq 'SQL backup failed' "$fixture/failed-dump.log" || fail "unexpected export error"
expect "$(gzip -dc "$snapshot")" 'complete snapshot'
for file in "$db_dir"/.dump.*; do
    [ ! -e "$file" ] || fail "left temporary SQL data at $file"
done
echo "Installer previews, store paths, spool backup and SQL archive checks passed."
