#!/usr/bin/env bash
# Exercise scheduler dispatch without touching the host scheduler or invoking a build.
set -euo pipefail
fixture=$(mktemp -d "${TMPDIR:-/tmp}/purr-dispatch.XXXXXXXX")
trap 'rm -rf "$fixture"' EXIT

ln -s "$(command -v dirname)" "$fixture/dirname"
cat > "$fixture/hostname" <<'SH'
#!/bin/sh
echo "$TEST_HOST"
SH
cat > "$fixture/purr" <<'SH'
#!/bin/sh
printf '<%s>' "$@"
exit "$TEST_STATUS"
SH
cat > "$fixture/probe" <<'SH'
#!/bin/sh
echo local
SH
chmod +x "$fixture"/{hostname,purr,probe}

verify() {
  /usr/bin/env -i PATH="$fixture" TEST_HOST="${host:-Manifold}" TEST_STATUS="${status:-0}" \
    SLURM_JOB_ID="${slurm:-}" PURR_JOB_ID="${purr_job:-}" \
    VERIFY_CPUS="${cpus:-}" VERIFY_MEM="${mem:-}" VERIFY_TIME="${limit:-}" VERIFY_SHARDS="${shards:-}" \
    "$BASH" scripts/verify_fast.sh "$@"
}

expect_failure() {
  local expected=$1 actual=0
  shift
  verify "$@" > "$fixture/log" 2>&1 || actual=$?
  if [[ "$actual" != "$expected" ]]; then
    cat "$fixture/log" >&2
    echo "expected exit $expected, got $actual" >&2
    exit 1
  fi
}

job="<--name><verify-${PWD##*/}><-->"
default="<run><--cpus><4><--mem><8G><--time><30m>"
for stage in 0 1 all; do
  [[ "$(verify --stage="$stage")" == "$default<--shards><1>$job<$PWD/scripts/verify_fast.sh><--stage><$stage>" ]]
done
[[ "$(cpus=3 mem=5G limit=15m shards=2 verify -- probe 'two words')" == \
   "<run><--cpus><3><--mem><5G><--time><15m><--shards><2>$job<probe><two words>" ]]
[[ "$(host=other verify -- probe)" == "$default$job<probe>" ]]
[[ "$(slurm=123 verify -- probe)" == local ]]
[[ "$(purr_job=456 verify -- probe)" == local ]]
[[ "$(verify --stage 2)" == *'DEFERRED_EXTERNAL'* ]]
status=31 expect_failure 31 -- probe
expect_failure 2 --stage bad
expect_failure 2 --stage
expect_failure 2 --
mv "$fixture/purr" "$fixture/absent"
expect_failure 127 -- probe
grep -q 'purr doctor' "$fixture/log"
[[ "$(host=other verify -- probe)" == local ]]
echo "Verification dispatch checks passed."
