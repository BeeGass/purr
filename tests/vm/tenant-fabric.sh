#!/usr/bin/env bash
# Dedicated gateway, client and root directories exist only in this guest.
set -euo pipefail
[[ ${PURR_VM:-} == 1 && $EUID == 0 && -d /.vmctl && -f /in/purr ]] || exit 2
# Older test images may lack the TCP diagnostic modules. Only the guest
# loads modules, and only those matching its exact kernel release.
if ! modprobe tcp_diag 2>/dev/null; then
    for module in inet_diag tcp_diag; do
        insmod "/in/$(uname -r)-$module.ko.zst"
    done
fi
# shellcheck source=lib.sh
. /in/lib.sh
install -m755 /in/purr /usr/local/bin/purr
purr links /usr/local/bin
if [[ ! -x /usr/bin/openssl ]]; then install -m755 /in/fixture-openssl /usr/bin/openssl; fi
mkdir -p /etc/slurm
root=/srv/image
mkdir -p "$root"/{dev,run,tmp,work,bin}
touch "$root/dev/null"
for tool in /bin/sh /usr/bin/openssl /bin/sleep /usr/local/bin/purr; do
    install -D -m755 "$tool" "$root/$tool"
    while read -r lib; do install -D -m755 "$lib" "$root/$lib"; done < <(
        ldd "$tool" | awk '{for(i=1;i<=NF;i++)if ($i ~ /^\//) print $i}'
    )
done
export OPENSSL_CONF=/dev/null
for gw in alpha beta; do
    ip netns add "$gw"
    ip -n "$gw" link set lo up
    mkdir -m700 /run/"$gw"
    openssl req -x509 -newkey ed25519 -noenc -keyout "/root/$gw.key" -out "/root/$gw.pem" \
        -days 1 -subj "/CN=$gw" -addext basicConstraints=critical,CA:TRUE \
        -addext keyUsage=critical,keyCertSign,cRLSign,digitalSignature >/dev/null 2>&1
    openssl req -new -newkey ed25519 -noenc -keyout "/root/$gw.server" -subj "/CN=$gw" \
        -out "/root/$gw.csr" >/dev/null 2>&1
    openssl x509 -req -in "/root/$gw.csr" -CA "/root/$gw.pem" -CAkey "/root/$gw.key" \
        -set_serial 2 -days 1 -out "/root/$gw.crt" >/dev/null 2>&1
    for port in 8443 8444; do
        ip netns exec "$gw" openssl s_server -accept "0.0.0.0:$port" -cert "/root/$gw.crt" \
            -key "/root/$gw.server" -CAfile "/root/$gw.pem" -Verify 1 -verify_return_error -www \
            >/tmp/"$gw-$port".log 2>&1 &
    done
    until_true "server on $gw" ip netns exec "$gw" bash -c 'echo >/dev/tcp/127.0.0.1/8443'
    until_true "control on $gw" ip netns exec "$gw" bash -c 'echo >/dev/tcp/127.0.0.1/8444'
done

# Two concurrent namespaces with identical network addresses. Check actual
# endpoint reachability, an unlisted live port and a stale revoke after reuse.
callback() {
    local gw=$1 cmd=$2 id=$3 cutoff=$4 net=$5 uid=$6
    local group="/sys/fs/cgroup/fabric-$id/job_11"
    if [[ $cmd == activate ]]; then
        mkdir -p "$group"
        export PURR_TENANT_CGROUP="$group"
        PURR_TENANT_CGROUP_INO=$(stat -c%i "$group")
        export PURR_TENANT_CGROUP_INO
    fi
    purr tenant-fabric --runtime "/run/$gw" --gateway "$gw" --uids "$uid:1" \
      --network 10.179.0.0 --tcp 8443 --identity "lab.test/$gw" \
      "$cmd" "$id" "spiffe://lab.test/purr/$gw/job/11/attempt/0/node/0/$id" \
      "$uid" "$cutoff" "$gw" "$net" "/run/$gw/lease-$id/svid.pem"
}
lease_slot() {
    local gw=$1 id=$2 uid=$3
    mkdir -p "/run/$gw/lease-$id"
    printf %s "$id" >"/run/$gw/uid-$uid"
    chmod 600 "/run/$gw/uid-$uid"
    touch "/run/$gw/lease-$id"/{key.pem,svid.pem}
}
access() {
    ip netns exec "$1" timeout 1 setpriv --reuid "$2" --regid "$2" --clear-groups \
        bash -c "echo >/dev/tcp/10.179.0.1/$3" >/dev/null 2>&1
}
a=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
b=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
new=cccccccccccccccccccccccccccccccc
cutoff=$(($(date +%s) + 70))
for who in one two again; do ip netns add "$who"; done
lease_slot alpha "$a" 210000
lease_slot beta "$b" 220000
callback alpha activate "$a" "$cutoff" /run/netns/one 210000
callback beta activate "$b" "$cutoff" /run/netns/two 220000
access one 210000 8443
access two 220000 8443
# Check the separate connect hooks. The immediate EPERM distinguishes a
# blocked connect syscall from a dropped packet or a missing route.
filtered() (
    echo "$BASHPID" >"/sys/fs/cgroup/fabric-$a/job_11/cgroup.procs"
    ip netns exec one timeout 2 setpriv --reuid 210000 --regid 210000 --clear-groups \
        bash -c 'echo >"/dev/tcp/$1/$2"' test "$1" "$2"
)
filtered 10.179.0.1 8443
for dst in 10.179.0.1 10.179.0.2 ::1 ::ffff:10.179.0.1; do
    if filtered "$dst" 8444 2>/tmp/denied; then exit 1; fi
    grep -q 'Operation not permitted' /tmp/denied || { cat /tmp/denied; exit 1; }
done
if filtered 10.179.0.2 8443 2>/tmp/denied; then exit 1; fi
grep -q 'Operation not permitted' /tmp/denied
echo 'cgroup connect4 and connect6 filters enforced gateway and port'
if access one 210000 8444 || access two 220000 8444; then exit 1; fi
# A peer that has finished the handshake is still checked on every packet.
# Delay the request until after the link disappears or the timed set expires.
open_session() {
    local client=$1
    mkfifo "/tmp/$client.in"
    exec 8<>"/tmp/$client.in"
    ip netns exec "$client" timeout 15 openssl s_client -connect 10.179.0.1:8443 \
        -cert /root/alpha.crt -key /root/alpha.server -CAfile /root/alpha.pem \
        -verify_hostname alpha -verify_return_error -brief -quiet \
        <&8 >/tmp/"$client".reply 2>/tmp/"$client".session &
    session=$!
    until_true "live session in $client" grep -q 'Verification: OK' "/tmp/$client.session" || {
        cat "/tmp/$client.session"; exit 1
    }
}
get_page() { printf 'GET / HTTP/1.0\r\n\r\n' >&8; }
blocked_session() {
    local client=$1
    get_page
    sleep .4
    if grep -q 'HTTP/1.0 200' "/tmp/$client.reply"; then exit 1; fi
    kill "$session" 2>/dev/null || true
    wait "$session" || true
    exec 8>&-
}
open_session one
get_page
until_true "valid session can read" grep -q 'HTTP/1.0 200' /tmp/one.reply
wait "$session" || true
exec 8>&-
mv /tmp/one.in /tmp/before-revoke
open_session one
ip netns exec one sleep 90 &
survivor=$!
callback alpha revoke "$a" "$cutoff" - 210000 || {
    ip netns exec alpha ss -ntH state connected src 10.179.0.1 dst 10.179.0.2
    cat /tmp/alpha-8443.log
    exit 1
}
blocked_session one
kill -0 "$survivor"
if access one 210000 8443; then exit 1; fi
if callback alpha activate "$a" "$cutoff" /run/netns/one 210000; then exit 1; fi
access two 220000 8443
lease_slot alpha "$new" 210000
short=$(($(date +%s) + 9))
callback alpha activate "$new" "$short" /run/netns/again 210000
stale_out=$(callback alpha revoke "$a" "$cutoff" - 210000)
echo "$stale_out" | grep -q 'stale-ignored'
access again 210000 8443
open_session again
sleep 5
blocked_session again
if access again 210000 8443; then exit 1; fi
access two 220000 8443
callback alpha revoke "$new" "$short" - 210000
already_out=$(callback alpha revoke "$new" "$short" - 210000)
echo "$already_out" | grep -q 'already-revoked'
# Simulate a crash between veth creation (token-bound pt-<hash> temp peer) and alias set.
crash_id=dddddddddddddddddddddddddddddddd
gw_ino=$(stat -Lc%i /run/netns/alpha)
temp_hash=$(printf '%s:%s:%s:%s' "$crash_id" 210000 alpha "$gw_ino" | sha256sum | cut -c1-12)
temp_if="pt-$temp_hash"
ip netns add crashed
ip -n crashed link add veth-crashed type veth peer name "$temp_if" netns alpha
printf 'active %s alpha %s 10.179.0.1 10.179.0.2' "$crash_id" "$gw_ino" >/run/alpha/fabric-210000
chmod 600 /run/alpha/fabric-210000
callback alpha revoke "$crash_id" "$cutoff" - 210000
if ip -n alpha link show "$temp_if" >/dev/null 2>&1; then exit 1; fi
grep -qx "revoked $crash_id" /run/alpha/fabric-210000
# An unaliased pu<uid> must never be deleted on revoke.
mismatch_id=eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee
ip -n crashed link add veth-foreign type veth peer name pu210000 netns alpha
printf 'active %s alpha %s 10.179.0.1 10.179.0.2' "$mismatch_id" "$gw_ino" >/run/alpha/fabric-210000
chmod 600 /run/alpha/fabric-210000
if callback alpha revoke "$mismatch_id" "$cutoff" - 210000; then exit 1; fi
ip -n alpha link show pu210000 >/dev/null
ip -n alpha link del pu210000
ip netns del crashed
# A changed gateway netns inode must fail closed on revoke.
printf 'active %s alpha %s 10.179.0.1 10.179.0.2' "$mismatch_id" "$((gw_ino + 1))" >/run/alpha/fabric-210000
chmod 600 /run/alpha/fabric-210000
if callback alpha revoke "$mismatch_id" "$cutoff" - 210000; then exit 1; fi
printf 'revoked %s' "$crash_id" >/run/alpha/fabric-210000
chmod 600 /run/alpha/fabric-210000
callback beta revoke "$b" "$cutoff" - 220000
kill "$survivor" || true
: >/run/alpha/uid-210000
: >/run/beta/uid-220000
echo 'separate gateway namespaces, port restriction, stale denial, crash recovery, inode check, live withdrawal and kernel expiry passed'

cat >/etc/slurm/slurm.conf <<EOF
ClusterName=sandbox
SlurmctldHost=$(hostname)
SlurmUser=root
StateSaveLocation=/var/spool/slurmctld
SlurmdSpoolDir=/var/spool/slurmd
SelectTypeParameters=CR_CPU_Memory
KillWait=1
NodeName=vm1 NodeHostname=$(hostname) CPUs=$(nproc) RealMemory=900
PartitionName=alpha Nodes=ALL Default=YES OverSubscribe=EXCLUSIVE MaxTime=1
PartitionName=beta Nodes=ALL OverSubscribe=EXCLUSIVE MaxTime=1
EOF
printf 'ConstrainRAMSpace=yes\n' >/etc/slurm/cgroup.conf
: >/etc/slurm/purr.conf
for gw in alpha beta; do
    uid=210000
    [[ $gw == alpha ]] || uid=220000
    cat >"/root/$gw-network" <<EOF
#!/bin/sh
exec /usr/local/bin/purr tenant-fabric --runtime /run/$gw --gateway $gw --uids $uid:1 --network 10.179.0.0 --tcp 8443 --identity lab.test/$gw "\$@" 2>>/root/fabric-errors
EOF
    chmod 700 "/root/$gw-network"
    echo "Tenant=$gw Partition=$gw TrustDomain=lab.test Root=$root Runtime=/run/$gw UIDBase=$uid UIDCount=1 CACert=/root/$gw.pem CAKey=/root/$gw.key Program=/root/$gw-network Fabric=$gw LeaseSeconds=120" >>/etc/slurm/purr.conf
done
purr daemon >/tmp/daemon.log 2>&1 &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true; if [[ -s /root/fabric-errors ]]; then cat /root/fabric-errors; fi' EXIT
until_true "protected node is ready" sh -c 'sinfo -h -o %T | grep -qx idle' || { cat /tmp/daemon.log; exit 1; }
scontrol show config | grep -E '^[[:space:]]*RequireTenant[[:space:]]*=[[:space:]]*yes'
# shellcheck disable=SC2016
cmd='printf "GET / HTTP/1.0\r\n\r\n" | /usr/bin/openssl s_client -connect 10.179.0.1:8443 -CAfile "$PURR_SVID_BUNDLE" -cert "$PURR_SVID_CERT" -key "$PURR_SVID_KEY" -verify_hostname "$1" -verify_return_error -quiet'
for pair in 'alice alpha' 'bob beta'; do
    read -r user gw <<<"$pair"
    as "$user" srun -p "$gw" --mem 128M -t 1 /bin/sh -c "$cmd" probe "$gw" >/tmp/"$gw".out
    grep -q 'HTTP/1.0 200' /tmp/"$gw".out
    if ip -n "$gw" link show | grep -q 'pu[0-9]'; then exit 1; fi
done
echo 'both scheduled users reached their own gateway with separate mutual TLS issuers'
cat >"$root/bin/probe" <<'EOF'
#!/bin/sh
set -eu
read -r value
test ! -e /etc/passwd
test ! -e /tmp/previous
test ! -e /work/previous
test -r /run/key.pem
printf '%s' "$value" >/tmp/previous
printf '%s' "$value" >/work/previous
if [ "$value" = crash ]; then
    kill -KILL "$PPID"
    exit 2
fi
printf '%s/%s/%s' "$value" "$PURR_TENANT_UID" "$PURR_SPIFFE_ID"
EOF
chmod 755 "$root/bin/probe"
worker() { as "$1" purr pool --tenant "$2" --partition "$2" --time 1 --mem 128M --timeout 8s -- /bin/probe; }
echo from-host | as alice srun -p alpha -t1 --mem=128M /bin/probe | grep 'from-host/210000/'
if as alice srun -p alpha --tenant beta -t1 /bin/sh -c 'exit 0'; then exit 1; fi
printf 'first\nsecond\n' | worker alice alpha >/tmp/alpha-pool || { cat /tmp/alpha-pool /tmp/daemon.log; exit 1; }
cat /tmp/alpha-pool
grep -q 'first/210000/' /tmp/alpha-pool
grep -q 'second/210000/' /tmp/alpha-pool
[[ $(grep -Eo '[0-9a-f]{32}' /tmp/alpha-pool | sort -u | wc -l) == 2 ]]
if echo crash | worker alice alpha; then exit 1; fi
echo after | worker bob beta | grep 'after/220000/'
echo after | worker alice alpha | grep 'after/210000/'
echo 'disposable protected workers, fresh credentials, failure and UID reuse passed'
