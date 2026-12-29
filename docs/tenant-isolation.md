# Tenant partitions

Declaring a tenant enables **mandatory isolation by default**. Sites with
no tenant declarations keep ordinary execution. On a protected partition, the
controller retains the submitting account for scheduling and authorization.
The native Linux launcher runs the workload with a reserved non-login UID
and GID, an isolated root, network, mount and IPC namespaces, and a fresh
short-lived workload certificate. A job never receives the issuer's key.

## Configuration

Give **every** partition, including the default, a tenant policy. The
parser rejects an uncovered partition. Both the controller and the node
check the identity. Set `RequireTenant=yes` in `purr.conf` or
`RequireTenant = true` in the unified file's `[purr]` table to also reject
accidental removal of the last declaration. No setting creates an issuer,
network or identity range automatically.

**Upgrading a mixed site** requires an explicit choice. To keep ordinary
partitions alongside protected ones, set `RequireTenant=no` (or `false`
in TOML). This opts out of cluster-wide restrictions on visibility and
partition selection. Individual protected partitions still require the
correct tenant identity. Avoid mixed execution on a host shared between
mutually untrusted users.

In this mode a nonoperator may see only their own tenant jobs. A scoped
credential is still confined to its subtree and lifetime. Job lists,
history, watches and cancellation are checked independently. Accounting
catalogs and reports require an operator. Aggregate capacity and machine
state are still visible. Use distinct Unix users for distinct owners.
The configuration of the tenant trust boundary is an administrator's
decision. Enabling or disabling this setting requires a controller
restart because existing subscriptions retain their visibility filters.
The controller refuses to start in mandatory mode with unprotected
unfinished jobs in the store. Finish those jobs under the original
policy before migrating.

Use an exclusive CPU partition with no spare jobs or lending. Reserve a
non-overlapping numeric ID range outside all interactive accounts and groups
on every participating host. Every daemon managing a physical host must use
a coordinated runtime and allocation policy. A host with no trusted node
daemon or no job cgroup cannot launch tenant work.

```text
# slurm.conf
PartitionName=sandbox Nodes=test[1-4] OverSubscribe=EXCLUSIVE

# purr.conf
Tenant=lab Partition=sandbox TrustDomain=lab.example Root=/srv/lab-image Runtime=/run/purr-tenant UIDBase=210000 UIDCount=64 CACert=/etc/purr/tenant-ca.pem CAKey=/etc/purr/tenant-ca.key Program=/opt/site/bin/tenant-access PKey=lab-network LeaseSeconds=3600
```

Each `Tenant` line selects one partition. Names, partitions and ID ranges
must be disjoint. The range starts at 65536 or above and contains 1–4096
entries. The launcher skips existing user and group names and occupied
slots. Its reservation covers the lifetime of all processes in the job.
The random 128-bit generation is fresh even when a later attempt uses
the same numeric ID.

| Setting | Site requirement |
|---|---|
| `Root` | Trusted, root-owned tree with `/tmp`, `/run`, `/work`, `/dev` directories and an ordinary `/dev/null` placeholder. Include the loader, libraries and executables the workload needs. Exclude host credentials, sockets, procfs and sensitive data. |
| `Runtime` | Existing, private root-owned directory on tmpfs. Give only root access, e.g. mode 0700. Each attempt gets a fresh subdirectory. Empty UID lock files may persist for safe reuse. |
| `CACert`, `CAKey` | A local signing authority for this trust domain with restricted access. The root-only private key must be usable noninteractively. Keep both outside the workload image. A trusted issuance node can sign identities in its domain. |
| `OpenSSL` | Absolute trusted executable, default `/usr/bin/openssl`. The test uses OpenSSL 3.5 with Ed25519 and explicit certificate expiry. |
| `Program` | Required site program for generation-aware authorization and network withdrawal. It runs under the node's credentials. |
| `PKey` or `Fabric` | Optional site policy name for a PKey, network filter or other controlled connectivity. Omission supplies `-` to the program. The newly created namespace initially has no route to the host. |
| `LeaseSeconds` | 1–86400 seconds, default 86400. Require a finite job duration within this limit. The original allocation end is also an upper bound, even during suspension. |

Use one protected partition per submission. A running tenant job may be
shortened, but extending its lifetime would require a fresh certificate.
A queued job retains the
controller-assigned policy name in the event log. Removing or changing
that assignment cannot turn a retry into an ordinary launch.
`scontrol show config` lists partition and policy names. Configuration
queries redact local execution, authority and runtime paths. Job details
include the policy name alone.

## Scopes and workload rights

Enabling **any** tenant partition restricts scoped JWTs cluster-wide.
A token scope must be confined to protected partitions by its own or
ancestor partition limits. A mixed branch containing ordinary active work
is refused. A token cannot share a sibling's keys, read a sibling's output,
or cancel a job outside its branch. The controller checks the scope at
issuance, authentication and subsequent requests. End outstanding scopes
and rotate controller keys before removing isolation policy if access
must remain revoked after the cluster returns to ordinary mode.

```bash
purr agent start lab-check --partition sandbox --lease 30m
scontrol token scope=lab-check lifespan=600
sbatch --scope=lab-check -p sandbox --time=10m example.sh
```

A scoped controller token and the workload's X.509 identity have different
purposes. The certificate grants no controller rights. An unconfined login
or ordinary token keeps its existing rights on other partitions. Do not
give a worker the host login, the controller's signing secret or an
unrestricted token.

Batch scripts and direct `srun` commands start inside the image at
`/work`. This directory and `/tmp` have separate temporary filesystems.
The read-only `/run` mount contains the workload's public trust bundle,
leaf certificate, private key and, for batch, the script. The process gets
no supplementary groups and runs with `no_new_privs`. The launcher drops
host stream descriptors and relays interactive output. It refuses
`salloc`, additional steps, SSH adoption, PMI sockets, user overlays and
additional devices. The sandbox does not import the submitting directory.
Use a bounded output tail with `purr agent run --tail 8k`, or direct
command streams, when the result needs to leave the private directory.
Ordinary files inside the private working directory disappear with the job.

The environment gives applications `PURR_SPIFFE_ID`, `PURR_TENANT_UID`,
`PURR_SVID_CERT`, `PURR_SVID_KEY` and `PURR_SVID_BUNDLE`. The SPIFFE URI
includes the policy name, job ID, attempt number, node rank and generation.
OpenSSL verifies client and server purposes before launch. Obtain application
settings from a trusted source and avoid placing any credentials in the
submitted environment or output. The launcher never writes signing keys or
leaf credentials into controller records. A task can disclose its own leaf
key to a destination it can reach.

## Admission and withdrawal contract

The site program gets the following positional arguments and an empty JSON
object on standard input. It must finish within five seconds.

```text
PROGRAM activate GENERATION URI UID END_UNIX FABRIC NETNS CERTIFICATE
PROGRAM revoke   GENERATION URI UID END_UNIX FABRIC -     CERTIFICATE
```

Activation receives the path of the supervisor's network namespace
descriptor under `/proc`. Open and pin it while the supervisor is alive.
Validate its identity before applying any change. Configure only the job's
own interface, policy and PKey membership. Associate them with the exact
generation and expiry. The activation acknowledgement is the single JSON
line `{"message":"activate GENERATION"}`, with the actual hexadecimal
generation substituted. A program that does not recognize the requested
fabric policy must refuse activation.

Revocation is idempotent, including after partial activation, and never
touches another generation. Remove access, invalidate the registration and
tear down its network attachments before replying
`{"message":"revoke GENERATION"}` (the built-in adapter also emits
`{"message":"revoke GENERATION already-revoked"}` for duplicate revocations
and `{"message":"revoke GENERATION stale-ignored"}` when a stale withdrawal
is ignored without touching a newer active generation). The certificate file
or namespace may already be gone during recovery. Never use a recycled PID as
the identity of a resource. Keep the generation authorization independent of
the job filesystem.

Typed software contracts (`PKeyValue` in `0x0001..=0x7fff`, `PKeyMembership`,
`FabricKind`, `FabricRequest`, `FabricReply`, and `CredentialWithdrawal` in
`purr_core::tenant`, plus `FabricProvider`, `CredentialRevoker`,
`FabricError`, `SubprocessFabricProvider`, and the pure-software reference
`IbPKeySm` state machine in `purr_node::tenant_fabric`) define the extension
seams for external providers and out-of-band revocation while keeping the
frozen format-5 `Policy` wire and store layout unchanged. Sensitive hook and
provider paths are redacted in `Debug` output and `redact()` helpers.

**Gateways must check the live generation and expiry and end existing
sessions on withdrawal.** Certificate validity alone does not revoke a
copied key. The Linux adapter below supplies a kernel-enforced path to a
dedicated local gateway. InfiniBand PKeys (physical OpenSM/RDMA programming),
external gateway enforcement, site-wide traffic controls, hardware-backed
KMS/HSM issuance, and remote/multi-site credential revocation remain open
for site integration and hardware testing.

The supervisor zeroes and truncates `key.pem` (and `svid.pem` and `batch`
during cleanup) on tmpfs before unlinking, and requests withdrawal when
ending the job before waiting for its processes. Protected intent records
(`tenant-intent-v1`) use a magic-prefixed SHA-256 envelope (still reading
legacy unchecksummed records) opened with `O_NOFOLLOW | O_NONBLOCK`, `fstat`
checks, and trailing-byte rejection. UID reservations (`uid-<N>`) enforce
`fstat` ownership/mode/single-link checks and atomic locked replacement via
temporary file, `fsync`, and rename. If activation fails and rollback also
fails, the original activation error is preserved with the rollback error
attached. An acknowledgement failure forces cleanup. A replacement daemon
revokes the interrupted lease and terminates any remaining work. It retries
unresolved withdrawal before returning the node to service. The node blocks
new launches on unresolved cleanup. Keep the protected spool and the matching
site policy available until recovery completes. Reusing a numerical ID
requires the old cgroup to be empty or gone. These guarantees depend on
trusted administrators and a persistent spool. A shared kernel is still part
of the trust boundary.

## Linux tenant gateways

Use `--tenant NAME` to require an exact protected policy when asking for
a new allocation. This prevents redirection to an ordinary partition.
Previously bound work waits if its policy disappears while queued.
Local input and output are relayed so a task need never receive a host
terminal or file descriptor.

For each trust domain, prepare a separate Linux network namespace with
the site gateway already listening in it. Configure the policy's
`Fabric` to name this namespace and install a trusted program such as
the following wrapper for the earlier `lab` example. The gateway name
must match the configuration, including when the alias `PKey` is used.

```sh
#!/bin/sh
exec /usr/bin/purr tenant-fabric --runtime /run/purr-tenant \
    --gateway lab-network --uids 210000:64 --network 10.179.0.0 \
    --tcp 8443 --identity lab.example/lab "$@"
```

The adapter requires root, a private runtime on tmpfs, iproute2,
nsenter, nftables and kernel TCP diagnostic and socket-destruction support.
The supervisor supplies `PURR_TENANT_CGROUP` and
`PURR_TENANT_CGROUP_INO` in the activation program's clean environment.
Preserve both through the wrapper. The built-in adapter requires an empty
root-owned job cgroup matching the job ID, attempt naming rules and pinned
directory inode. It attaches [cgroup eBPF connection filters](https://docs.ebpf.io/linux/program-type/BPF_PROG_TYPE_CGROUP_SOCK_ADDR/)
before opening the link. Only IPv4 TCP streams to the lease's gateway
address and listed ports can connect, including from descendant step
cgroups. IPv6 and mapped IPv4 connects are refused. This also restricts
loopback connections. A missing cgroup, a changed inode or either failed
attachment aborts activation. The filters die with this job cgroup.

Connection hooks are one part of the policy. The separate timed nftables
rules still cover packets sent without connect, open sockets and expiry.
The gateway must destroy established sessions on withdrawal, including
after the job cgroup has disappeared. The [guest test](../tests/vm/tenant-fabric.sh)
checks immediate connection errors independently from packet drops.

Reserve a private IPv4 /16 inside the gateway namespace and a distinct
range per gateway. Each UID receives a separate /30. For slot zero, the
gateway gets `10.179.0.1` and the job gets `10.179.0.2`. The next slot
uses addresses 5 and 6. There is no host endpoint. Use a dedicated namespace
for each gateway so there are no unrelated sockets for these address pairs.

The adapter pins both namespaces, checks the generation and UID reservation,
validates `/usr/bin/nsenter`, `/usr/sbin/ip`, `/usr/sbin/nft`, and
`/usr/bin/ss` via `purr_plugin::trust::check` before exec with a bounded
per-command timeout, validates gateway names with `purr_core::tenant::name`,
installs default-drop input, output and forwarding rules, creates the gateway
veth peer under a deterministic token-bound temporary name (`pt-<12 hex>`)
before assigning the `purr-<token>` alias and renaming it to `pu<uid>`, and
enables the link last. Because `pu<uid>` is never created unaliased, a crash
between veth creation and alias assignment can be cleaned safely on revoke
without ever deleting an unaliased or foreign `pu<uid>`. It allows loopback
plus client-initiated TCP exchanges on the named gateway ports. A timed set
applies to existing connections too. Timeouts reserve the full five-second
callback budget and can expire up to five seconds early. Leases with too
little time left are refused. Use a stable clock, a dedicated gateway,
verified peer certificates and an application policy that checks the intended
workload identity.

Withdrawal checks the link alias, removes the link, closes TCP sessions for
the specific address pair and verifies the result. Missing kernel support
or residual live sessions block reuse. A stale withdrawal cannot close
another generation's link. The adapter serializes operations per UID.
See [network namespaces](https://man7.org/linux/man-pages/man7/network_namespaces.7.html),
[nftables](https://www.netfilter.org/projects/nftables/manpage.html) and
[socket diagnostics](https://man7.org/linux/man-pages/man8/ss.8.html).

## Checks and limits

The [VM tests](../crates/node/tests/node/tenant.rs) build a temporary root
and authority and perform mutual TLS on isolated loopback. They compare
namespace identities and Unix IDs, confirm that the interface goes down
while an old process still exists, exercise a fresh attempt, force daemon
failure and failed withdrawal, check symlinked/corrupt intents, and verify
the software `IbPKeySm` provider and gateway-name validation. Unit tests in
`crates/node/src/tenant.rs` and `crates/node/src/tenant_fabric.rs` exercise
SHA-256 intent envelopes, `fstat` reservation checks, atomic locked slot
writes, activation-error preservation on rollback failure, secret
zero/truncate-before-unlink, command timeouts, link ownership safety, and
external `CredentialRevoker` fail-closed polling. The test fabric is an
emulated policy. A separate [gateway VM trial](../tests/vm/tenant-fabric.sh)
uses two namespaces and issuers, overlapping addresses, permitted and
forbidden live ports, revocation with an existing session, stale-revoke and
duplicate-revoke status lines, crash recovery for a token-bound unaliased
`pt-<hash>` temp link, unaliased `pu<uid>` ownership refusal, changed
gateway inode refusal, expiry and repeated UIDs. There is no production
tenant key, external traffic, physical OpenSM/RDMA PKey programming, or
multi-site revocation deployment; those hardware and integration checks
remain open. [Controller tests](../crates/ctld/tests/tokens.rs) cover
protected scopes, PKey validation, and redaction.
[Lean](../proof/PurrProofs/Tenant.lean) and
[TLA+](../proof/tla/Tenant.tla) cover the access predicate and bounded
lifecycle. They assume trusted issuance and enforcement by the site.
