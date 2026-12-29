# Whole-device clearance for GPU jobs

`GpuScrub` is an opt-in node policy for dedicated GPU partitions. It covers
**every allocation** on a guarded node, including an ordinary job following
a disposable [sandbox](pools.md). Every configured card is cleared before
the first user task and again after the final job process and epilog. A
failed or incomplete readback blocks the node and the pool withholds the
failed request's output.

Two **site-provided** programs do the physical work. Use this policy only
on hardware and drivers for which the site can independently verify the
entire device, including host mappings. A tool that can check only an
application buffer, observe a low utilization counter or reset a driver
without readback cannot satisfy this contract. The bundled VM test models
device memory with an ordinary file. No physical erasure claim follows
from that test.

## Configuration

Drain the host and finish all earlier work before enrollment. Use one
system node daemon, one durable local spool and one scheduling authority
per machine. Configure `NodeHostname` to the kernel hostname. The site
must prevent out-of-band users and other schedulers from opening or
reconfiguring the protected devices during the transaction. Include all
physical cards and the full driver-specific access paths in site checks.
Use an absolute spool path through root-owned directories with no symlinks
and no group or other write access.

```ini
# slurm.conf
GresTypes=gpu
NodeName=g1 NodeHostname=compute1 CPUs=16 RealMemory=64000 Gres=gpu:1
PartitionName=clean Nodes=g1 OverSubscribe=EXCLUSIVE

# gres.conf
NodeName=g1 Name=gpu File=/dev/nvidia0

# cgroup.conf
ConstrainDevices=yes
ConstrainCores=yes
ConstrainRAMSpace=yes

# purr.conf
PrivateTmp=yes
GpuScrub=clean Program=/opt/site/erase Verify=/opt/site/readback TimeoutSeconds=5
```

Replace both program paths with qualified local executables. For the
[single-file configuration](configuration.md) the equivalent policy is

```toml
[[gpu_scrubs]]
GpuScrub = "clean"
Program = "/opt/site/erase"
Verify = "/opt/site/readback"
TimeoutSeconds = 5
```

The partition must be exclusive. Each node needs a unique hostname and
address, a nonzero machine ID and 1–16 explicitly named whole GPU device
files. The parser rejects overlapping partitions, implicit file ordinals,
MIG-style `MultipleFiles`, shards, MPS, lending, guests, hardware transitions
and tenant partitions. Protected tenant workers remain CPU-only. The
system daemon refuses root or unmapped job identities, detected slices,
changed device numbers, aliased files, uncovered discovered devices and a
disagreement between the allocation and the enrolled inventory.

A user can submit a normal disposable request once the node is ready.

```sh
printf 'fixture-a\nfixture-b\n' |
    purr pool --sandbox --slots 1 --partition clean --gpus 1 \
        --mem 512M --time 5m --startup 2m --timeout 1m -- ./evaluate
```

`./evaluate` receives one request line. Set deadlines that include the
site's readback time on every card. This policy clears devices at a **job
boundary**. Calls within one trusted `--backend --reuse` job still depend
on that application's own reset protocol. Disposable workers get new
processes, cgroups, private temporary storage and working-directory
overlays. They retain their Unix account's permissions elsewhere.

## Site program contract

Both commands run as root with no job environment, `PATH=/usr/bin:/bin`
and working directory `/`. Purr checks file ownership, path trust and
different executable identities. Standard input holds a kernel lock.
Keep descriptor 0 open, never read or replace it, wait for all operations
and children, and return only after device activity is quiescent. Programs
must not daemonize. Diagnostics go to the site's own log. The bounded
runner discards standard error. A nonzero exit, a timeout (1–30 seconds
per invocation, default 5), more than 32 KiB of stdout or a malformed
response fails the operation.

The programs receive thirteen positional arguments, with no shell
interpretation. Each reply is one line of ASCII fields separated by a
single space. Echo **all thirteen arguments**, in order, followed by the
fields in the table below.

```text
ACTION PHASE NODE MACHINE JOB ATTEMPT UID GENERATION CHALLENGE FILE MAJOR:MINOR UUID CAPACITY
```

- `PHASE` is `enter`, `leave` or `recover`. `MACHINE` is the local
  `/etc/machine-id`. Job, attempt and UID are decimal.
- `GENERATION` is a random 32-digit hexadecimal allocation identity.
  `CHALLENGE` is a fresh 32-digit hexadecimal value for each invocation.
  The echoed tuple checks freshness. Authority comes from locally
  executing the trusted program with its own pipe.
- The first inventory query uses `- 0` for unknown UUID and capacity.
  Later requests supply the bound physical identifier and positive
  capacity in bytes. Identifiers are 1–64 ASCII characters, start with
  a letter or digit and contain only letters, digits, `-`, `_` and `.`.

| Program | Action | Additional reply fields | Required operation |
|---|---|---|---|
| `Verify` | `identify` | `UUID CAPACITY whole 0 0` | Independently identify the whole card, measure capacity and confirm zero foreign or surviving contexts and mappings. |
| `Program` | `erase` | None | Compare every identity against the current device, refuse if busy, erase the full device and synchronize before returning. |
| `Verify` | `verify` | `EXAMINED_BYTES DIRTY_BYTES CLIENTS HOST_MAPPINGS` | Independently read back the same physical card. Require exactly the enrolled byte count, no nonzero bytes, no surviving clients and no host mappings. |

The first successful inventory binds the host, node, policy, device
numbers, UUIDs and capacities in the protected spool. A later inventory
must agree before erase. External commands must also check identities
at the instant of use and serialize against device reconfiguration.
They must fail if access is partial, a device changed, a driver reset
lost the requested generation, or memory is inaccessible to verification.
Every operation must be safe to repeat after an interrupted transaction.

## Recovery and checks

The node syncs a checksummed owner record and cleanup intent before the
first erase using temporary-file `sync_all()` before atomic `rename()`,
followed by an `O_NOFOLLOW | O_DIRECTORY` directory `sync_all()`. Records
are opened with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` and validated via
`fstat` on the open descriptor before reading (avoiding `symlink_metadata`
plus `read` TOCTOU races). Symlinks, FIFOs, hardlinks, wrong ownership,
and group/other-writable modes are rejected.

Enrollment is anchored to the spool `epoch` inode via the
`user.purr.gpu-scrub-enrolled-v1` extended attribute and stored inside
`gpu-scrub-binding-v1` and `gpu-scrub-intent-v1`. Deleting all three
`gpu-scrub-*` files while keeping `epoch` intact therefore fails closed
with `missing GPU enrollment record` rather than re-enrolling fresh.
Existing pre-xattr v1 enrollments lacking both the xattr and embedded
`epoch` field remain readable for backward compatibility until migrated
offline; an anchored v2 enrollment fails closed if its xattr is stripped
or mismatched.

Both site executable paths are checked for ownership and trust, opened
without following a final symlink, metadata-pinned, and SHA-256 hashed
before execution. (Note: `equipment::driver::program` currently spawns
by path rather than `execveat` on the pinned descriptor; closing that
residual path window requires extending `equipment::driver::program`.)
A successful final verification syncs a matching receipt carrying
`devices_cleared`, `examined_bytes`, `dirty_bytes`, `clients`,
`host_mappings`, `erase_elapsed_us`, `verify_elapsed_us`,
`program_sha256`, `verify_sha256`, and an explicit
`attestation_scope: "site_program_verified"` (never claiming hardware
cryptographic attestation) before deleting the intent and syncing the
spool directory. Process-local counters (`successes`, `dirty_readbacks`,
`malformed_replies`, `timeouts`, `busy_lock_hits`, `recoveries`) are
recorded via `ScrubMetrics`.

The node retains an exclusive transaction lock through the job.
A second lock inherited by the site program prevents overlap with an
orphaned helper. These records depend on a root-owned spool that other
users cannot modify. Their SHA-256 checksums detect damage.

On supervisor loss the daemon keeps the allocation fenced until its
cgroup is empty and a separate recovery worker finishes. After a restart
the daemon reconciles the same owner or repeats the outstanding clearance
before admitting work. A changed machine, corrupted record, mismatched
UID or generation, surviving process, missing readback or stale challenge
blocks reuse. A failed cleanup leaves the node drained or down. A manual
`RESUME` cannot clear the in-memory interlock.

If the workload could have executed, failed cleanup is a terminal node
failure. Purr withholds the pool result and will not automatically replay
the job. Only a confirmed admission failure before any task on a single
node starts can use the normal launch-retry policy. A missing enrollment
on a running daemon also blocks admission. Replacing a card while its
binding is missing cannot enroll the replacement as a fresh device.

Keep the device offline while investigating the node log and the
`gpu-scrub-binding-v1`, `gpu-scrub-intent-v1` and `gpu-scrub-receipt-v1`
files. Repair the independent site checks, stop obsolete drivers and
restart the node daemon with its original identity and spool to retry
verified cleanup. Resume the node only after recovery succeeds. Never
delete an outstanding intent to make the host schedulable. Changing a
policy, replacing hardware or retiring the binding requires offline
decommissioning and a separate physical clearance by the administrator.

The [VM suite](../tests/vm/gpu-cleanup.sh) exercises two Unix owners,
private views, forced supervisor loss, interrupted erasure, a live old
driver, failed readbacks, administrator resume, a mismatched machine ID
and replacement of a card at an unchanged device number. The
[node GPU scrub suite](../crates/node/tests/node/gpu_scrub.rs) and unit
fault-injection tests exercise `binding -> intent`, `intent -> enter`,
`verify -> live`, multi-card partial `cleaning -> leave` erasure,
`clear -> receipt`, `receipt -> remove intent`, symlink/FIFO rejection,
deletion of all three scrub files with `epoch` intact, and executable
digest mismatch handling. The
[Lean proof](../proof/PurrProofs/GpuScrub.lean) and
[TLA+ model](../proof/tla/GpuScrub.tla) concern the admission conditions
and recovery order. Physical qualification still requires real-card
fault injection and cross-owner checks for residual data and mappings.
Similarly, the opt-in tmpfs scratch wipe helper (`Temporary::wipe_dir` /
`Temporary::wipe_scratch`) is best-effort overwrite/truncate-before-unmount
only and does **not** guarantee physical RAM erasure against cold-boot
attacks, DMA, rowhammer, swap/zswap, copy-on-write snapshots, kernel
copies, or hardware caches.
