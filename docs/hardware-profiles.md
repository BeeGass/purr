# Allocation-time hardware profiles

An operator can set daily CPU and GPU power limits for a backfill partition
or offer a choice of accelerator layouts and attached memory. The feature is
off by default. All changes happen on the allocated host. Jobs name a site
profile and can never supply an executable or a control path.

## Configure an exclusive partition

In `slurm.conf`, give the partition `OverSubscribe=EXCLUSIVE`. Its members
must be separate physical machines with their own protected node spools.
A profile cannot be used on a spare partition or one that lends resources.
The normal partition access rules apply. Every user allowed on the partition
can request any of its profiles. Use separate access-controlled partitions
for different levels of authorization.

```text
PartitionName=backfill Nodes=n[1-4] OverSubscribe=EXCLUSIVE
PartitionName=large Nodes=m[1-2] OverSubscribe=EXCLUSIVE
```

In `purr.conf`, configure one line per profile. These paths are illustrative.
Check that the selected controls, units, physical devices and sensor numbering
match every target machine before enabling the policy.

```text
HardwareProfile=economy Partition=backfill Default=yes CpuPath=/sys/class/powercap/intel-rapl:0/constraint_0_power_limit_uw GpuPath=/sys/class/hwmon/hwmon3/power1_cap CpuWatts=150 GpuWatts=240 PeakUTC=16:00-21:30 PeakCpuWatts=100 PeakGpuWatts=180
HardwareProfile=wide Partition=large Program=/opt/site/bin/layout Layout=two-slices Slices=2 AttachMiB=65536 TimeoutSeconds=20
```

The native file adapter accepts one `constraint_N_power_limit_uw` CPU file
and one `powerN_cap` GPU file, or either alone. Both use microwatts. The
adapter checks the resolved path under `/sys`, takes nonblocking advisory
file locks, writes a decimal integer and requires exact readback. A platform
that rounds the request or does not permit locking fails the check. Use a
site program for multiple sockets, multiple boards, GPU controls expressed
in other units, remote pools or a different device API.

### Power and time

- `CpuWatts` and `GpuWatts` set off-peak limits in whole watts. Omit either
  to keep the starting value of that control. A configured cap never raises
  a stricter original limit.
- `PeakUTC` is a daily interval in UTC. The start minute is included and the
  end minute is excluded. A window such as `23:00-06:00` crosses midnight.
  At least one of `PeakCpuWatts` or `PeakGpuWatts` must accompany the
  window. The other control keeps its off-peak policy. Caps range from
  1 to 1,000,000 watts and a peak cap cannot exceed its configured base.
- Power policies require one `Default=yes` profile so omitting an option
  cannot bypass them. All profiles within a partition must have identical
  power settings. `Budget` and `--power-watts` remain independent capacity
  reservations. Hardware caps apply per controlled device or site aggregate.
- The job supervisor samples UTC at launch and approximately once per second,
  including during suspension. It issues a change when the desired values
  differ. Controller and node-daemon restarts do not stop a live supervisor.
  A new configuration applies at the next allocation. A running job retains
  its launch policy.
- The polling interval covers ordinary operation. Kernel I/O, supervisor
  scheduling, device reconfiguration, prologs and driver latency can delay a
  transition. Each program call has its own timeout of 1–120 seconds, five
  by default. There is no hard real-time response guarantee. A failed cap
  update ends the attempt as a node failure and triggers restoration after
  its processes exit.

## Submit and inspect

```bash
sbatch -p backfill --time=1:00:00 job.sh
srun -p large --hardware-profile=wide --gpus-per-node=2 ./worker
scontrol show config
scontrol show job 123
```

`salloc`, `purr run` and `purr batch` accept the same profile option. A step
inside an existing allocation cannot reconfigure it. User requests are
single names of at most 64 ASCII letters, digits, periods, underscores and
hyphens, beginning with a letter or digit. An explicit name must be
available in the winning partition. Job detail and JSON show the requested
name. `HardwareProfiles` in the configuration lists partition/name pairs.

Each task gets `PURR_HARDWARE_PROFILE`, `PURR_HARDWARE_LAYOUT`,
`PURR_ATTACHED_MIB`, `PURR_CPU_LIMIT_UW` and `PURR_GPU_LIMIT_UW` for the
settings at task launch. These are snapshots. Later power changes do not
rewrite the environment of a running process. A supplied slice map also
sets GPU visibility by instance UUID.

## Site program contract

The executable must have a trusted absolute path. The node checks ownership
and write permissions on the path and its resolved ancestors. A root node
accepts only root-controlled programs. A private unprivileged daemon also
trusts its own user and group. The program runs with the supervisor's daemon
credentials, `/` as its working directory and only `PATH=/usr/bin:/bin` in its
environment. It receives arguments directly, with no shell interpolation.
Standard input holds an inherited transaction lock. Keep it open through
the operation. Do not fork independent workers or leave background changes.
Exit zero for success. Output must be UTF-8 and at most 32 KiB.

Each state is five whitespace-delimited fields in this order.

```text
OWNER CPU_MICROWATTS GPU_MICROWATTS LAYOUT ATTACHED_MIB
```

`-` is the free owner or the absence of a layout. Zero means an unavailable
power control and is refused if the profile requests a cap on it.
The following operations are required.

| Arguments | Behavior |
|---|---|
| `inspect` | Read the actual device state and write one state to standard output. |
| `cas OLD... NEW...` | Compare the five old fields under the device manager's own lock. If any differs, make no change and fail. Otherwise install the five new fields and return success only when complete. |
| `slices OWNER` | For a layout request, check the owner and return one line per logical GPU slot, each containing `MIG-UUID COMPUTE_FILE CARD_FILE INSTANCE_FILE` in slot order. |

The site program is responsible for physical changes, isolation from other
managers and truthful readback. It must record the new random owner before
its first device change, retain it on a partial failure and release it only
after restoration. A same-owner cap adjustment must preserve the active
layout. The node verifies every resulting state with a fresh `inspect`.
A late restore for an old owner cannot overwrite a different token.

`Layout` names a site-defined slice layout. Its paired `Slices` must equal
the number of logical GPU slots in every member's configuration. The mapping
requires distinct UUIDs and compute files, absolute existing device paths
and an exact match for any preconfigured file. The node discards prior
GPU-locality data and omits per-device daemon accounting that could refer
to a previous layout. The number of schedulable slots stays fixed. Configure
GPU device fencing separately. `AttachMiB` requests a positive amount of
pooled memory from the program. An unbound attachment retains the older
behavior in which the scheduler uses only the node's base memory. Use an
explicit pool to admit additional memory.

## Shared CXL memory

Each `CxlPool` spans one or more exclusive partition/profile pairs.
Use memory selection, `ConstrainRAMSpace=yes` and `AllowedRAMSpace` at
most 100. Keep spare partitions off these nodes. Example declarations in
`purr.conf` for two partitions follow.

```text
HardwareProfile=wide Partition=large Program=/opt/site/bin/cxl AttachMiB=64GiB
HardwareProfile=half Partition=medium Program=/opt/site/bin/cxl AttachMiB=32GiB
CxlPool=shared CapacityMiB=128GiB Profiles=large/wide,medium/half
```

The unified file uses `[[cxl_pools]]` with the same three keys. Request
one of the profiles with `--hardware-profile`. The controller reserves the
entire configured attachment per selected node independently of the requested
memory. For example, one wide node leaves room for two half nodes. Asking
for less job memory does not shrink the physical attachment. A request for
all memory can receive the base plus the attachment subject to partition
limits. An explicit request sets the grant. The job's cgroup limit and
accounting use that grant. The base `RealMemory` value stays unchanged.

For a flexible width, the maximum eligible width also respects the minimum
free backing over the job's whole time window divided by `AttachMiB`. The
actual selected width is charged. Future plans, software licence alternatives,
relicensing and cleanup retain the claim. Reducing pool capacity can leave
existing debt. Renaming or moving a live claim is refused. Admission waits
if a member cannot be reconciled, including after a lost node connection.
The scheduler is the allocation authority for this pool. Physical changes
on multiple hosts are individual fenced operations. A site spanning several
controllers needs its own common hardware authority.

### When backing is released

A terminal report and an operator's node resume do not release the memory.
The controller asks for a separate confirmation for the exact job attempt
from the original node spool epoch. It retains the backing until verification.
A probe arriving during cleanup is retried. Confirmation of the ordinary job
report can remove the job directory without removing the clearance evidence.

The node enrolls its persistent spool before accepting managed launches.
It writes the enrollment as the `user.purr.hardware-enrolled-v1` extended
attribute of the existing `epoch` file and stores the current transaction in
`hardware-clearance-v1` alongside it. Use a trusted local filesystem with
user extended attributes, file locking, atomic rename and durable file and
directory sync. Preserve the epoch inode and its attributes when maintaining
the spool. Quiesce earlier managed jobs and complete their original cleanup
before upgrading to this enrollment scheme.

* An offer is synced before the supervisor can run. The active owner and
  intent are both durable before hardware can change. After restoration,
  the supervisor verifies the original baseline and syncs the attempt and
  owner receipt before removing `hardware-intent-v1`.
* The daemon can withdraw an unactivated offer while holding the same
  lock. For an allocation never delivered, an ordered controller probe
  can seal the attempt only in an intact, idle, same-epoch register with
  no local admission or outstanding launch material. This durable denial
  precedes the reply and prevents a delayed launch from using that grant.
* A missing active intent, a missing or damaged enrolled register, an
  unrelated owner or a populated group cannot establish clearance. A
  failed first connection to the supervisor goes through the same cleanup
  path as a later loss. Failure after execution is a terminal node cleanup
  failure. Recovery does not cause the payload to run again.

The register assumes one controller stream, one outstanding hardware
owner per physical node and ordered admission after the prior memory
release. It keeps the current managed transaction and most recent sealed
non-delivery independently. It is not a history of every past job.
The site must protect the spool and the driver's state from replacement,
rollback or selective loss of both the epoch attribute and the register.
Never clear these files to restore availability. Reconcile missing evidence
with the hardware and the original controller before returning a node.

### Linux block adapter

The [block adapter](../crates/node/src/equipment/cxl.rs) supports a committed
CXL RAM region already surfaced as hotpluggable blocks by the operating
system. Provide a dedicated range that is initially offline, a separate
root-owned mode 0700 persistent directory per range and a trusted wrapper.
Choose actual block IDs from the site's verified region geometry. The
illustrative wrapper below selects 32 blocks from region 2.

```sh
#!/bin/sh
exec /usr/bin/purr cxl-blocks --state /var/lib/purr/cxl2 \
    --region region2 --first 512 --count 32 "$@"
```

Preserve the inherited lock on standard input and pass only the node's
operation arguments through the wrapper. A command copied from another
transaction has no authority to change the range. Use matching builds of
the node and wrapper executable. The adapter checks the protected node
intent, profile, run, boot and launch, including any pooled grant. It
requires a positive memory grant and an enforced memory cgroup with a
positive `AllowedRAMSpace` at most 100. Use a memory-only profile with
this adapter. Recovery of a missing supervisor requires an empty allocation
before any online memory can be removed.

The adapter checks the region resource, capacity, mode, commit flag,
block size, alignment and ownership. Every selected block must lie wholly
inside the region. The adapter requests `online_movable`, checks state and
zone and offlines owned blocks in reverse order. Before each write it
syncs a checksummed `cxl-owner-v1` record with the exact geometry, owner,
run, boot, attachment and the only two allowed prefix lengths before and
after that write. Full activation requires the exact requested prefix.
Size `TimeoutSeconds` for these durable writes and kernel hotplug latency.
An unexpected owner, changed boot, unattempted online block, damaged
record, unsupported mode, unavailable readback or failed removal keeps
the operation closed for reconciliation.

The original four-line owner record remains readable for cleanup against
a matching node intent. Newly written records use the `cxl-bound-v2`
header. Drain and finish cleanup before downgrading. After exact offline
readback the adapter syncs `cxl-retired-v1` before removing the active
record. Preserve the retirement file across jobs and daemon restarts.
Reserve these blocks exclusively for one manager. Keep automatic onlining
and other managers away from the range. This is the operating-system
onlining stage. Decoder programming, DAX binding, dynamic route assignment
and switching physical devices between hosts remain site responsibilities.
See the [Linux CXL hotplug guide](https://docs.kernel.org/driver-api/cxl/linux/memory-hotplug.html)
and [memory block controls](https://docs.kernel.org/admin-guide/mm/memory-hotplug.html).

The [integration check](../tests/vm/cxl.sh) uses a synthetic provider and
checks a real cgroup limit. [File-backed tests](../crates/node/src/equipment/cxl/tests.rs)
interrupt each acquisition and release before and after the block change.
They also check stale generations, a mismatched pool grant, a populated
recovery group, corruption, an unattempted online neighbor and cleanup of
the older record. Neither touches a physical region.

## Failure and recovery

1. The controller enforces partition rights and whole-node allocation.
   The daemon independently rejects a conflicting workload or guest.
2. Before the first write the supervisor syncs a versioned ownership record,
   the original settings and their physical paths to the protected spool.
   It verifies the change before starting user processes.
3. On completion, cancellation, a failed prolog or a failed application,
   it restores the original settings after process cleanup. The daemon
   recovers unfinished transactions for a lost supervisor only when it
   can establish that no user work survives. A live claim without a usable
   containment record stays blocked on uncertain cleanup.
4. Failed restoration leaves `hardware-intent-v1` in the node spool. The
   daemon reports the node unfit and refuses all launches. Correct the
   device manager or control path and restart the daemon to retry recovery.
   Keep the intent and investigate any mismatch with a newer owner. An
   unexpected external power change, a missing owner or damaged state can
   require administrator reconciliation.

Use a single trusted manager and a protected, persistent spool per physical
node. Native file locks are advisory. A noncooperating writer, recycled
physical device paths, a lost spool, or a driver that lies about device
ownership are outside the guarantee. The driver and its inputs are part of
the trusted site configuration.

## Evidence

[File-adapter tests](../crates/node/src/equipment/tests.rs) run against
temporary files with exact micro-unit values and synthetic clock changes.
[Disposable VM tests](../crates/node/tests/node/equipment.rs) use a text-only
device manager to exercise identity changes, attachment, launch failure,
conflicting attempts, cancellation, process death and recovery. [Lean](../proof/PurrProofs/Equipment.lean)
checks cap and window arithmetic. [TLA+](../proof/tla/Equipment.tla) checks
the ordering of two successive owners under bounded failures. These checks
do not qualify real power controls, a vendor driver, CXL hardware, throughput
under caps, or physical isolation between tenants.
