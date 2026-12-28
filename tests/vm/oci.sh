#!/usr/bin/env bash
# No invocation of the OCI runtime occurs outside an unprivileged job.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /out && -f /in/purr && -f /in/runc && ! -e /dev/nvidia0 ]] || exit 2
# shellcheck source=lib.sh
. /in/lib.sh
cp /in/{purr,runc} /usr/local/bin/
chmod 755 /usr/local/bin/{purr,runc}
if [[ ! -e /lib/x86_64-linux-gnu/libseccomp.so.2 ]]; then
    cp /in/libseccomp.so.2 /lib/x86_64-linux-gnu/
fi
purr links /usr/local/bin
mkdir -p /etc/slurm
cat > /etc/slurm/slurm.conf <<EOF
ClusterName=oci
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=160 MaxTime=10
EOF
printf 'ConstrainCores=yes\nConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
printf 'OciRuntime=/usr/local/bin/runc\n' >/etc/slurm/purr.conf
bundle=/home/alice/oci
mkdir -p "$bundle/rootfs"/{bin,run,tmp,proc,dev}
cp /in/busybox "$bundle/rootfs/bin"
chmod 755 "$bundle/rootfs/bin/busybox"
ln -s busybox "$bundle/rootfs/bin/sh"
touch "$bundle/rootfs/run/purr-batch" "$bundle/rootfs/image-marker"
cat > "$bundle/config.json" <<'EOF'
{"ociVersion":"1.0.2","root":{"path":"rootfs","readonly":true},"process":{"cwd":"/","env":["INSIDE=from-bundle"],"args":["/unused"],"user":{"uid":0,"gid":0},"noNewPrivileges":true},"linux":{}}
EOF
cat > "$bundle/rootfs/bin/check" <<'EOF'
#!/bin/sh
set -eu
bb=/bin/busybox
test -f /image-marker
test ! -e /etc/slurm/slurm.conf
test ! -e /home/alice
test "$INSIDE" = from-bundle
test "$SLURM_CONTAINER" = /home/alice/oci
test "$SLURM_CONTAINER_ID" = my-test
test "$($bb id -u)" = 0
$bb grep -Eq '^ *0 +1001 +1$' /proc/self/uid_map
$bb grep -Eq '^ *0 +1001 +1$' /proc/self/gid_map
$bb grep -Eq '^CapEff:[[:space:]]*0+$' /proc/self/status
$bb grep -Eq '^NoNewPrivs:[[:space:]]*1$' /proc/self/status
$bb grep -Eq "/job_${SLURM_JOB_ID}([.0-9]*)/step_" /proc/self/cgroup
if $bb touch /writable 2>/dev/null; then exit 88; fi
$bb echo 'temporary' >/tmp/ok
echo "inside:$SLURM_JOB_ID:${SLURM_PROCID:-batch}:$1"
$bb cat /proc/self/cgroup
EOF
chmod 755 "$bundle/rootfs/bin/check"
chown -R alice:alice "$bundle"
purr daemon >/tmp/oci-controller.log 2>&1 &
daemon=$!
cleanup() {
    local rc=$?
    kill "$daemon" 2>/dev/null || true
    if ((rc)); then
        cat /tmp/oci-controller.log
        if [[ -f /home/alice/result ]]; then cat /home/alice/result; fi
    fi
}
trap cleanup EXIT
until_true "the test node is idle" sh -c 'sinfo -h -o %T | grep -qx idle'
args=(--container="$bundle" --container-id=my-test)
as alice srun "${args[@]}" /bin/check single
as alice srun "${args[@]}" -n2 /bin/check parallel
as alice salloc "${args[@]}" srun /bin/check inherited
as alice salloc srun "${args[@]}" /bin/check step
job=$(as alice sbatch --parsable "${args[@]}" -o result --wrap='/bin/check script')
until_true "batch completed" over "$job"
[[ $(state "$job") == COMPLETED ]]
grep -Fq "inside:$job:" /home/alice/result
as alice scontrol show job "$job" | grep -Fq "Container=$bundle ContainerId=my-test"
[[ $(as alice sacct -nXP -j "$job" -o Container) == "$bundle" ]]
[[ ! -e "$bundle/rootfs/tmp/ok" ]]
echo 'rootless OCI bundle, cgroup, owner, command, batch and step checks passed'

# The host command would create a visible marker if any refusal fell back.
deny() {
    local description=$1
    shift
    if "$@" >/tmp/oci-failure 2>&1; then
        echo "unexpected success: $description"
        return 1
    fi
    printf 'refused %s: ' "$description"
    head -n 2 /tmp/oci-failure
    [[ ! -e /home/alice/host-exec && ! -e /tmp/oci-hook ]]
}
deny 'host root' srun "${args[@]}" /usr/bin/touch /home/alice/host-exec
deny 'identifier only' as alice srun --container-id=my-test true
deny 'relative bundle' as alice srun --container=oci true
deny 'unattached bundle path' as alice srun --container "$bundle" true
deny 'allocation shell' as alice salloc "${args[@]}"
deny 'host task hook' as alice srun "${args[@]}" --task-prolog=/tmp/invalid true
deny 'mismatched inherited bundle' as alice salloc "${args[@]}" srun --container=/other true
deny 'MPI' as alice srun "${args[@]}" --mpi=pmi2 true
deny 'unsafe pool composition' as alice srun "${args[@]}" purr pool _worker sandbox token
# The ordinary UID cannot read this file. No privileged helper may read it on its behalf.
cp "$bundle/config.json" /root/original
chown root:root "$bundle/config.json"
chmod 600 "$bundle/config.json"
deny 'root-only config' as alice srun "${args[@]}" /bin/check forbidden
grep -qi 'Permission denied' /tmp/oci-failure
# Unsupported controls must be rejected before calling the runtime.
for field in '"hooks":{"prestart":[{"path":"/usr/bin/touch","args":["touch","/tmp/oci-hook"]}]}' \
             '"mounts":[{"destination":"/host","type":"bind","source":"/","options":["rbind"]}]' \
             '"linux":{"cgroupsPath":"/outside"}' \
             '"linux":{"namespaces":[{"type":"mount","path":"/proc/1/ns/mnt"}]}' \
             '"linux":{"uidMappings":[{"containerID":0,"hostID":0,"size":1}]}'; do
    printf '{"ociVersion":"1.0.2","root":{"path":"rootfs"},"process":{"cwd":"/"},%s}\n' "$field" > "$bundle/config.json"
    chmod 644 "$bundle/config.json"
    deny 'unsafe OCI directive' as alice srun "${args[@]}" /usr/bin/touch /home/alice/host-exec
    grep -q 'OCI launch refused' /tmp/oci-failure
done
cp /root/original "$bundle/config.json"
chmod 644 "$bundle/config.json"
if as alice srun "${args[@]}" /bin/busybox sh -c 'exit 17'; then exit 1; else [[ $? == 17 ]]; fi
job=$(as alice sbatch --parsable "${args[@]}" -o slow --wrap='/bin/check ready && /bin/busybox sleep 40')
until_true 'OCI batch running' grep -F ready /home/alice/slow
as alice sdebug "$job" --rank 0 --step batch --exact -- /bin/busybox sh -c '
    set -eu
    bb=/bin/busybox
    test -f /image-marker
    test ! -e /etc/slurm/slurm.conf
    test ! -e /home/alice
    test "$($bb id -u)" = 0
    $bb grep -Eq "^ *0 +1001 +1$" /proc/self/uid_map
    $bb grep -Eq "^ *0 +1001 +1$" /proc/self/gid_map
    $bb grep -Eq "^CapEff:[[:space:]]*0+$" /proc/self/status
    $bb grep -Eq "^NoNewPrivs:[[:space:]]*1$" /proc/self/status
    $bb grep -Eq "/job_'"$job"'([.0-9]*)/step_" /proc/self/cgroup
    test "$$" -gt 1
    test -d "/proc/$$"
    $bb grep -qa purr-batch /proc/1/cmdline
'
if as alice sdebug "$job" --rank 0 --step batch --exact -- /bin/busybox sh -c 'exit 23'; then exit 1; else [[ $? == 23 ]]; fi
deny 'missing host command in exact OCI debug' as alice sdebug "$job" --rank 0 --step batch --exact -- /usr/bin/touch /home/alice/host-exec
deny 'host root exact OCI debug' sdebug "$job" --rank 0 --step batch --exact -- /bin/busybox true
deny 'no non-exact OCI sdebug' as alice sdebug "$job" --rank 0 --step batch -- /usr/bin/touch /home/alice/host-exec
deny 'no rank shell' as alice purr shell --rank 0 --step batch "$job" -- /usr/bin/touch /home/alice/host-exec
as alice sdebug "$job" --rank 0 --step batch --exact -- /bin/busybox sh -c 'echo debug-ready; /bin/busybox sleep 40' >/tmp/oci-debug.out 2>&1 &
dbg=$!
until_true 'exact OCI debug running' grep -F debug-ready /tmp/oci-debug.out
as alice scancel "$job"
until_true 'cancelled OCI job' over "$job"
[[ $(state "$job") == CANCELLED ]]
until_true 'exact OCI debug ended' sh -c "! kill -0 $dbg 2>/dev/null"
if wait "$dbg"; then
    echo 'unexpected success from cancelled exact OCI debug'
    exit 1
fi
[[ ! -e /home/alice/host-exec ]]
until_true 'step group removed' test ! -e "/sys/fs/cgroup/purr/job_$job"
until_true 'spool removed' test ! -e "/var/spool/slurmd/job$job.0"
chmod 777 /usr/local/bin/runc
deny 'untrusted runtime' as alice srun "${args[@]}" /bin/check forbidden
chmod 755 /usr/local/bin/runc
printf 'OciRuntime=None\n' >/etc/slurm/purr.conf
scontrol reconfigure
deny 'disabled allocation' as alice srun "${args[@]}" /usr/bin/touch /home/alice/host-exec
deny 'disabled step' as alice salloc srun "${args[@]}" /usr/bin/touch /home/alice/host-exec
echo 'all OCI refusal, cancellation and cleanup checks passed'
