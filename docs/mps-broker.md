# Site broker for an existing MPS v3 pool

`purr mps-broker` is an **optional root service on one Linux compute node**.
It implements the [managed GPU lease protocol](gpu-pools.md#site-broker-contract).
It admits a single trusted service UID. Keep ordinary interactive users,
untrusted workloads, unrelated MPS clients and other automation away from
these devices. The broker is separate from the node daemon and starts only
when a site operator runs it.

## What a site must already have

* The [NVIDIA MPS v3 interface](https://docs.nvidia.com/deploy/mps/latest/mpsv3-interface.html),
  with an R620 or newer driver, a dedicated ready named server for the
  configured UID and exactly one non-MIG GPU visible to that server.
  The card must already be in exclusive process mode.
* The main MPS v3 socket at `MpsPipes/MAJOR-MINOR/control`, using the
  decimal character-device numbers. The root-owned daemon must resolve
  the same host PIDs and cgroups as the broker. The worker uses
  [cgroup routing](https://docs.nvidia.com/deploy/mps/latest/mpsv3-namespaces.html).
  Prevent clients from selecting other server or namespace sockets directly.
* Static SM partitions covering the entire GPU. Do not allow lending,
  borrowing, unassigned chunks or additional partitions. Each named slot
  must fit within the allowed fraction of the device's SMs. A 25 percent
  rule normally uses four slots. The sum of the declared percentages
  cannot exceed 100.
* A dedicated cgroup v2 hierarchy under `/sys/fs/cgroup` with the same
  `shepherds`, `job_N` and `job_N.ATTEMPT` naming as the node. The site
  needs driver support for [cgroup GPU memory limits](https://docs.nvidia.com/deploy/mps/latest/mpsv3-memory-partitioning.html),
  including CUDA 13.4 or newer. Configure the system so the job is the GPU
  memory boundary and its steps inherit that boundary. Do not delegate a
  separate dmem controller to descendants.
* A dedicated [pool](gpu-pools.md#provisioning) with `ConstrainDevices=yes`.
  Reserve the broker's socket directory for root. Clients must be able to
  traverse the separate pipe directory. The broker requires both directories
  to be root-owned without group or other write access.

The broker leaves the control daemon, servers, compute mode, SM layout and
driver settings under site management. It never starts MPS or creates,
destroys or resizes a physical partition. It **does** create and delete
per-attempt namespaces and set GPU memory limits on job cgroups.

## Start and stop

Drain competing work while provisioning. Start the node daemon first so
the exact parent of its `shepherds` and job cgroups exists. Keep the
managed partition out of service until the broker has passed its checks.
Use the same purr executable for the broker and the node's shepherds.

For the 25 percent, 8 GiB service example in [managed pools](gpu-pools.md),
substitute the actual GPU UUID, named server, SM partition names, cgroup
root and paths. Run the following command in the foreground under site
supervision.

```sh
purr mps-broker \
  --socket /run/site/mps.sock --pipes /run/site/pipes \
  --cgroups /sys/fs/cgroup/purr \
  --uid 1001 --percent 25 --memory-mib 8192 --max-busy 40 \
  --card /dev/nvidia0,GPU-12345678-abcd-ef12-3456-789abcdef012,service,q0,q1,q2,q3
```

Each `--card` argument has a device path, a lowercase hexadecimal GPU UUID,
the server and one or more static slot names, separated by commas. Up to
16 cards are allowed with disjoint devices and unique UUIDs. Each card
requires its own applicable MPS control directory. Do not use this mode
on a configuration that cannot provide those endpoints. Server and slot
names accept lowercase ASCII letters, digits and underscores, up to 64
characters. Give option values as separate arguments. The broker rejects
unknown or duplicate single-value options and relative or traversing paths.

The default programs are `/usr/bin/nvidia-smi` and
`/usr/bin/nvidia-cuda-mps-control`. The operator may override them using
`--smi` and `--control` with absolute, trusted executable paths. The worker
uses fixed argument lists, no shell, no input script and a cleared environment
with a fixed locale. The control command also gets the protocol version
and site pipe directory. The shepherd supplies only numeric request fields
and a nonce. No program name, arbitrary path or device-management command
comes from the job.

At startup the broker checks the server, its UID and device, the static
slot allocation and current measurements. It refuses a server with existing
clients or custom assignments. The socket is created only after preflight,
with mode 0600. A successful preflight alone does not establish that the
driver can enforce limits on a particular job cgroup. That check occurs
before granting the lease.

For planned maintenance stop new work first, then let active jobs finish.
**SIGTERM or SIGINT stops admission and fences any remaining leased jobs.**
A graceful stop removes the broker's own listener and interlocks only
after cleanup is confirmed. Restart the broker when the MPS server process
or node delegation changes. The broker never calls a daemon-wide quit,
a server-wide shutdown or a forced namespace delete.

## What the broker verifies

1. Authenticate the root Unix peer, matching executable, shepherd cgroup,
   job and attempt in the shepherd's launch arguments. Open and pin the
   matching empty job cgroup by directory descriptor and inode. Reject
   duplicate cgroup claims, mismatched UID, device or site limits.
2. Reserve one unused static slot under a shared lock. Query the device by
   GPU UUID using the [management utility](https://docs.nvidia.com/deploy/nvidia-smi/).
   Check its minor number, compute mode, MIG status, GPU utilization and free
   framebuffer memory. Deduct earlier hard memory commitments from reported
   free memory. This is conservative when a job already occupies some of
   its reservation. Report sample age from the start of the query. The
   driver's underlying utilization counter may itself be a rolling average.
3. Create a unique job namespace on the named server, routing the job cgroup
   and its descendants. Assign the selected SM partition, the declared
   active-thread percentage and the pinned-device memory limit. Use
   `nvidia-smi memory-limits` to apply a hard cgroup limit in MiB with a
   zero soft reservation. Refuse an existing nonzero soft reservation or
   a tighter existing hard limit. No direct writes to dmem settings are used.
4. Read the routing, partition, per-client limits and cgroup limit back.
   Check visible clients against the broker's own namespace and cgroup
   records. Only then return an affirmative, challenge-bound reply. The
   namespace's static SM assignment and the cgroup memory controller bound
   the job collectively. A client environment setting alone cannot do that.
5. Renew on the same authenticated connection. Recheck server generation,
   slot configuration, namespace, limits, device metrics and client placement.
   A request has 315 ms of management time inside the shepherd's 350 ms
   deadline. Output per management command is limited to 128 KiB. Unsupported
   response layouts, missing values, blocked commands and conflicting
   observations fail closed. A slow driver can therefore prevent admission.
6. On EOF, denial after setup, shutdown or a one-second lease expiry,
   fence any remaining processes via the pinned cgroup and confirm it is
   empty or removed. Delete only the matching namespace and verify absence.
   The hard memory limit lives with the disposable cgroup. The broker
   never widens it while tearing down an attempt.

The parser requires the v3 CSV fields for the server, device, namespace
and full SM partition list, including `shareable=false` and
`max-chunks=0`. An older tool omitting either field is unsuitable. The
meter expects one GPU XML record. Memory readback must identify the requested
cgroup and show its soft and hard limits.

## Uncertain cleanup

There is one exclusive `/run/purr-mps-GPU-UUID.lease` file per device,
using its actual UUID. An abnormal broker exit or unconfirmed setup,
fencing or namespace deletion leaves the interlock in place. A cleanly
running broker also holds it. A stale listener path is never removed on
startup. A replacement process refuses to serve while the interlock exists.

If recovery is needed, keep the node out of service. Verify the former
broker and all its shepherds have stopped, all affected job cgroups are
empty or gone, no clients remain, and no temporary `purr_` namespace
still references a static partition or old job cgroup. Reconcile these
facts with the site tools and the controller's attempt history before
removing a confirmed stale marker or socket. Investigate a changed server
generation or a missing response field before trying again. A broker
crash also closes the shepherd's channel, which independently terminates
work on lease loss. This design assumes the trusted host, driver and at
least one enforcer are making progress.

## Qualification boundary

Use `bash tests/vm/run-gpu-mode.sh` to exercise the real broker,
shepherds and cgroup fencing against synthetic Rust management programs
in a disposable VM. The tests cover concurrent claims, overbooking, a
stopped shepherd, driver rejection, stale or unavailable measurements,
changed memory limits, an unexpected client, shutdown and failed cleanup.
The [bounded protocol model](../proof/tla/MpsBroker.tla) checks slot
ownership and ordering. It assumes valid readbacks and fair cleanup.

These checks do not qualify a physical NVIDIA installation, driver
format or latency. A site must verify that its driver routes all clients
to the correct cgroup namespace, honors the configured aggregate caps and
meets the deadlines under load. CUDA managed and UVM allocations have
[additional limitations](https://docs.nvidia.com/deploy/mps/latest/mpsv3-memory-partitioning.html#known-limitations).
Keep incompatible workloads off this pool. The service is for mutually
trusted clients of one UID. Polling and cgroup routing cannot establish
a security boundary between malicious programs sharing an account.
