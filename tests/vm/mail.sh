#!/usr/bin/env bash
# The only provider in this disposable guest writes to a local file.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -f /in/purr && -d /out && ! -e /dev/nvidia0 ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
cp /in/purr /usr/local/bin/purr
purr links /usr/local/bin
mkdir -p /etc/slurm /run/mail-test
chmod 700 /run/mail-test
cat >/etc/slurm/slurm.conf <<EOF
ClusterName=mailtest
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
MailProg=/run/mail-test/provider
MailDomain=site.invalid
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=100 MaxTime=10
EOF
cat > /run/mail-test/provider <<'EOF'
#!/bin/sh
set -eu
test "$1" = -s
test -z "${PRIVATE_FIXTURE_SECRET:-}"
read -r subject
test "$subject" = "$2"
printf '%s|%s|%s|%s|%s|%s|%s|%s|%s\n' "$PURR_MAIL_ID" "$PURR_MAIL_TRY" "$SLURM_JOB_ID" \
    "$SLURM_JOB_MAIL_TYPE" "$SLURM_JOB_STATE" "$3" "${SLURM_ARRAY_TASK_ID:-}" "$SLURM_JOB_EXIT_CODE_MAX" "${4:-}" >> /run/mail-test/results
case "$3:$PURR_MAIL_TRY" in
    retry@site.invalid:1) exit 12 ;;
    timeout@site.invalid:1) sleep 20 ;;
    crash@site.invalid:1) sleep 2 ;;
esac
EOF
chmod 700 /run/mail-test/provider
cd /root
log=/run/mail-test/results
touch "$log"
start() {
    PRIVATE_FIXTURE_SECRET=hidden purr daemon >>/run/mail-test/controller.log 2>&1 &
    daemon=$!
    until_true "the node is idle" sh -c 'sinfo -h -o %T | grep -qx idle'
}
trap 'rc=$?; kill "$daemon" 2>/dev/null || true; cat "$log"; if ((rc)); then cat /run/mail-test/controller.log; fi' EXIT
start
refused "invalid recipient" "mail-user" as alice sbatch --mail-type=ALL '--mail-user=-Bbad' --wrap=true
refused "invalid event" "mail-type" as alice sbatch --mail-type=BOGUS --wrap=true
job=$(as alice sbatch --parsable --mail-type=BEGIN,END --wrap=true)
until_true "provider saw end" grep -F "|$job|END|COMPLETED|alice@site.invalid|" "$log"
grep -Fq "|$job|BEGIN|RUNNING|alice@site.invalid|" "$log"
as alice scontrol show job "$job" | grep -Fq 'MailUser=alice@site.invalid MailType=BEGIN,END'
if as bob scontrol show job "$job" | grep -Fq 'site.invalid'; then exit 1; fi
# shellcheck disable=SC2016 # The job shell expands its own task number.
base=$(as alice sbatch --parsable --array=3-5 --mail-type=ALL --mail-user=team,ops@ext.invalid --wrap='exit "$((SLURM_ARRAY_TASK_ID == 4 ? 7 : 0))"')
until_true "failed array" grep -F "|$base|FAIL|FAILED|team@site.invalid||7|ops@ext.invalid" "$log"
[[ $(grep -Fc 'team@site.invalid' "$log") == 2 ]]
as alice sbatch --parsable --array=8-9 --mail-type=END,ARRAY_TASKS --mail-user=each --wrap=true
until_true "task 8" grep -F '|each@site.invalid|8|' "$log"
until_true "task 9" grep -F '|each@site.invalid|9|' "$log"
for name in retry timeout; do
    job=$(as alice sbatch --parsable --mail-type=END --mail-user="$name" --wrap=true)
    until_true "first $name call" grep -F "|1|$job|END|" "$log"
    # A blocked provider must leave the controller available.
    as alice scontrol show job "$job" | grep -Fq "MailUser=$name@site.invalid"
    until_true "second $name call" grep -F "|2|$job|END|" "$log"
    [[ $(grep -F "|$name@site.invalid|" "$log" | cut -d'|' -f1 | sort -u | wc -l) == 1 ]]
done
kill "$daemon"
wait "$daemon" || true
start
job=$(as alice sbatch --parsable --mail-type=END --mail-user=final --wrap=true)
until_true "post-restart mail" grep -F "|$job|END|COMPLETED|final@site.invalid|" "$log"
[[ $(wc -l < "$log") == 11 && $failures == 0 ]]
# Crash between the fixture recording the message and its successful exit.
# The durable claim must be spent, with another try on the original key.
job=$(as alice sbatch --parsable --mail-type=END --mail-user=crash --wrap=true)
until_true "dispatch before crash" grep -F "|1|$job|END|" "$log"
kill -KILL "$daemon"
wait "$daemon" 2>/dev/null || true
start
until_true "dispatch after crash" grep -F "|2|$job|END|" "$log"
[[ $(grep -F '|crash@site.invalid|' "$log" | cut -d'|' -f1 | sort -u | wc -l) == 1 ]]
[[ $(wc -l < "$log") == 13 ]]
until_true "durable provider counts" sh -c 'sdiag | grep -Fq "Accepted by MailProg: 10"'
sdiag | grep -Fq 'Uncertain attempts: 2'
sdiag --json | grep -Eq '"accepted_by_program"[[:space:]]*:[[:space:]]*10'
kill "$daemon"
wait "$daemon" || true
chmod 777 /run/mail-test/provider
start
refused "untrusted provider" "MailProg" as alice sbatch --mail-type=BEGIN --wrap=true
[[ $(wc -l < "$log") == 13 ]]
kill "$daemon"
wait "$daemon" || true
sed -i 's,^MailProg=.*,MailProg=None,' /etc/slurm/slurm.conf
start
refused "disabled mail" "MailProg" as alice sbatch --mail-type=BEGIN --wrap=true
as alice sbatch --mail-type=NONE --wrap=true
[[ $failures == 0 ]]
echo 'job mail mock provider, array groups, address privacy, failed and timed-out calls, retry keys and restart passed'
