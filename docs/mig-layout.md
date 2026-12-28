# Allocation-time NVIDIA MIG layouts

A Linux site can opt an exclusive node into creating GPU instances (GIs)
and their default compute instances (CIs) for one allocation. A trusted
[hardware profile](hardware-profiles.md) runs `purr mig-layout` on that node.
Users select a profile name. Only the operator chooses a board, placements,
retained devices and executables. No driver runs by default.

## What the operator must provide

* Dedicate the node and an already MIG-enabled physical GPU to one manager.
  Use one protected node spool and one persistent, private, root-owned state
  directory per board. All wrappers for a board must use the same directory.
  Exclude competing services, alternate partitions that bypass the manager,
  other device writers and unscheduled local GPU users. Advisory locks cannot
  prevent an administrator from making concurrent changes.
* Check the model, firmware, driver, CUDA enumeration and mode prerequisites
  in [NVIDIA's MIG guide](https://docs.nvidia.com/datacenter/tesla/mig-user-guide/latest/getting-started-with-mig.html).
  Some workstation boards require a separate display-mode change that can
  disable their local display. This manager never enables or disables MIG,
  switches display modes, changes firmware, resets the GPU or evicts a user.
  Both current and pending MIG modes must already be enabled.
* Provide a trusted `nvidia-smi`, its matching NVML library and the Linux
  driver with **device-file** capability enforcement. Provision the ordinary
  NVIDIA control and UVM nodes and the required GI and CI character devices.
  Arrange for the capability nodes to exist by slice readback. NVIDIA describes
  [the capability files, minor tables and nvidia-modprobe](https://docs.nvidia.com/datacenter/tesla/mig-user-guide/latest/device-nodes-and-capabilities.html).
  The manager checks the kernel major and minor of each path. It never creates
  device nodes, changes permissions or delegates MIG configuration.
* Require cgroup v2 device filtering, a root node service and ordinary
  unprivileged tasks. Do not give tasks host administration privileges.
  All managed logical GPU slots must be allocated together. The device
  policy applies to the allocation and its descendants. It allows only the
  returned GI and CI minors on the NVIDIA capability major, including when
  other minors are created later. It does not isolate unrelated host GPUs
  outside this configuration. Use a dedicated node.
* Start with no instances. The optional `--keep MIG-UUID` can be repeated
  for **every** pre-existing idle CI, with one CI per retained GI. Only use
  this for explicitly identified, site-controlled devices. Their owner
  must have relinquished use of the board for the entire allocation.
  Nothing retained becomes a job slot. A missing or additional UUID, a
  bare pre-existing GI, duplicate identities, multiple CIs per GI, or any
  active compute or graphics process blocks acquisition. The same empty
  process-list requirement applies before restoration.

## Example site configuration

The values below illustrate one logical slot. Replace the sample UUID,
profile ID and placement with data from the selected board. Use
`OverSubscribe=EXCLUSIVE` without spare capacity or lending. Set the
managed profile as the default in this partition so omitting the profile
option does not bypass it.

`slurm.conf` excerpts

```text
GresTypes=gpu
NodeName=m1 CPUs=16 RealMemory=64000 Gres=gpu:1
PartitionName=instances Nodes=m1 OverSubscribe=EXCLUSIVE
```

`cgroup.conf` and `purr.conf`, respectively

```text
ConstrainDevices=yes
```

```text
HardwareProfile=small Partition=instances Default=yes Program=/opt/site/bin/mig-small Layout=tiny Slices=1 TimeoutSeconds=30
```

Root-owned `/opt/site/bin/mig-small` with trusted ancestors

```sh
#!/bin/sh
exec /usr/local/bin/purr mig-layout \
  --state /var/lib/purr/mig/board-a \
  --gpu GPU-00000000-0000-0000-0000-000000000001 \
  --layout tiny --slots 19:0 "$@"
```

Create the state directory with mode 0700, separate from the node spool,
before enabling this profile. Keep stdin intact. The node passes its
locked file as descriptor 0 and supplies the operation arguments.
`--smi /absolute/trusted/path` overrides `/usr/bin/nvidia-smi` if needed.
Place optional `--keep` and `--smi` arguments after `--slots` and before
`"$@"`. Do not accept any of these values from the job.

Each comma-separated `PROFILE:START` is a decimal GPU instance profile
ID and placement start in logical slot order. For example, `19:0,19:1`
would request two placements on a board that supports them. The parser
accepts 1–16 distinct starts in 0–63. The board determines legal shapes,
availability and default CIs. Configure `Slices` and the GPU count to
match. Any explicit GRES file must match the returned CI capability path
exactly. Do not bind a logical slot to the physical card file. Remapping
invalidates pre-existing locality data and suppresses stale per-device
accounting. This program supports layouts alone, without power caps or
memory attachments.

```sh
srun -p instances --hardware-profile=small --gpus-per-node=1 ./worker
```

The job sees `PURR_HARDWARE_LAYOUT=tiny` and receives its CI UUID in
`CUDA_VISIBLE_DEVICES`. Verify runtime support for the selected combination
of devices before offering more than one slice to a process.

## Transaction and failure behavior

The fixed [hardware program contract](hardware-profiles.md#site-program-contract)
uses `inspect`, `cas` and `slices`. The free state is `- 0 0 - 0`, even
with retained instances. A partial transaction reports its owner but no
ready layout. Each change rechecks the node's persisted owner, run, boot
and selected layout. Assignment and slice lookup require the matching
device-fenced launch in preparation. The wrapper and node binary must
agree on the launch format. Use the same build for both.

The manager uses the physical GPU UUID on every
[management command](https://docs.nvidia.com/deploy/nvidia-smi/index.html).
It correlates `mig -lgi` with
[NVML instance handles](https://docs.nvidia.com/deploy/nvml-api/latest/api/group__nvmlMultiInstanceGPU.html)
and [device and process queries](https://docs.nvidia.com/deploy/nvml-api/latest/api/group__nvmlDeviceQueries.html).
The management index and kernel device minor can differ. An unsupported
query, incomplete handle, unfamiliar table or ambiguous output fails the
operation. The parser expects the English placement table and success
messages shown in the MIG guide, or an explicit empty-instance response.

1. Before a mutation the manager syncs a checksummed `mig-owner-v1` in
   its own directory, including the generation, plan and complete initial
   inventory. A monotone sequence and the last owner survive release.
2. It requests one `mig -cgi PROFILE:START -C` at a time. A receipt must
   match the board index, profile, GI and CI identifiers and the observed
   change. Each confirmed entry is synced. Only a completely verified
   layout is published. A confirmed GI with a failed default CI can be
   removed during rollback.
3. After the allocation is empty, removal proceeds in reverse creation
   order. Each operation records its specific target before
   `mig -dci -gi GI -ci CI` or `mig -dgi -gi GI`. There is no command
   to delete all instances. A lost deletion response admits the old
   inventory or exactly the one authorized removal. The manager clears
   its active owner only after exact baseline readback.
4. An unconfirmed creation, unexpected board change, changed boot with
   an outstanding claim, damaged ledger or uncertain workload cleanup
   can require manual reconciliation. The node retains its hardware
   intent on failed restoration. Keep the node drained, preserve both
   records, establish quiescence and compare physical identities with
   the last confirmed inventory. Correct the underlying issue before
   retrying node recovery. Never erase ownership evidence or assume a
   newly discovered GI belongs to the failed job. A workload that already
   exited successfully can retain its exit status even when a restoration
   failure marks the node unfit.

## Evidence and limits

[Unit tests](../crates/node/src/equipment/mig/tests.rs) exercise empty and
retained baselines, malformed receipts, changed inventory, stale generations
and interrupted transitions. The [disposable guest](../tests/vm/mig-layout.sh)
uses [synthetic NVML](../tests/vm/mig-nvml.c), synthetic command output
and guest-only character devices with a real daemon, supervisor and kernel
cgroup filter. It exercises submission, cancellation, stale requests, busy
and pending boards, failed CI creation and lost CI deletion replies.

[Lean](../proof/PurrProofs/MigLayout.lean) proves exact suffix preservation
in a normalized rollback model. [TLA+](../proof/tla/MigLayout.tla) checks
two generations and two pairs per generation, including ambiguous receipts,
with five negative controls. Neither model verifies the vendor driver.
A physical GPU, runtime enumeration, driver-specific output, capability-node
timing and production recovery remain site qualification requirements.
