# Managed GPU pools

A site can dedicate existing MIG instances and MPS-managed cards to
inference, development, evaluation or backfill. No pool is inferred from a
partition name, hardware model, account, QOS or job name. A cluster without
`GpuPacking` lines retains its existing whole-GPU, shard, explicit GRES and
[guest](gpus.md) behavior.

## Submitting jobs

```sh
sbatch --gpus=1 --gpu-sharing=eval evaluate.sh
srun --gpu-sharing=inference --gpus=1 serve
salloc -p jobs-dev --gpu-sharing=dev --gpus=1
purr run --cpus=2 --mem=4G --time=5m --gpus=1 --gpu-sharing=eval -- evaluate
```

Choose exactly one of `inference`, `dev`, `eval` or `backfill`. Specify one
GPU on one nonexclusive node. With no partition argument, the controller
considers all matching managed pools, subject to the authenticated user's
access, scope, reservations, account, hard placement restrictions and
available capacity. A class can have both MIG and MPS candidates. The
ordinary scheduler selects the winning partition. To require a particular
backend or profile, name its partition and request its model.

An explicit workload declaration in a command or batch directive is
required. An environment default or a command plugin cannot opt the job in.
A step cannot renegotiate its allocation's choice. The controller replaces
any proposed owner with the authenticated UID. It rejects missing or
mismatched consent, a raw MPS or shard request on an opted-in cluster,
and multi-node or exclusive requests for a managed pool. An opted-in job
never falls back to an ordinary partition.

Managed sharing is unavailable to heterogeneous groups, supervised
services, tenant jobs and allocation-time hardware profiles. The controller
and the launch path both enforce these restrictions. A pre-existing MPS
service can use the [optional site broker](mps-broker.md) if it provides
the required controls.

`scontrol show partition` shows the backend and class. `scontrol show job`
and job JSON show consent. Tasks get `PURR_GPU_MODE` and
`PURR_GPU_WORKLOAD`. The scheduler counts one logical GPU for task layout,
GPU accounting limits and device binding. On MPS it debits only the approved
units on the physical device. Scope runtime accounting charges that fraction.

### Distributed training

On a site with any managed pool, ordinary distributed GPU requests are
exclusive by default. A request with several nodes, a required node list
longer than one or several tasks that can use several nodes gets whole nodes.
Use `-N1` if the work must be confined to one node. The placement cannot be
a guest and does not lend its GPUs. Distributed training cannot opt in to
these single-node pools. The site remains responsible for which users may
choose each class. Purr does not try to infer the program's intent.

## Provisioning

The administrator provisions the devices and services independently.
Purr does not change the MIG partitioning, launch an MPS server, install
a broker or change the GPU compute mode. Managed nodes must have a
privileged node daemon, a functioning delegated job cgroup and device
fencing. Each managed node must belong to exactly one partition. Do not
combine that partition with whole-node exclusivity, guest lending or
borrowing. A missing device or mismatched inventory fails closed.

For example, the following fragments describe two pre-provisioned pools
and an ordinary training partition. Adapt all device paths and quantities
to the actual inventory before using them. In `slurm.conf` include the
appropriate resource counts.

```ini
GresTypes=gpu,mps
NodeName=train[1-4] CPUs=64 RealMemory=240000 Gres=gpu:4
NodeName=slices CPUs=32 RealMemory=120000 Gres=gpu:2
NodeName=service CPUs=32 RealMemory=120000 Gres=gpu:1,mps:100
PartitionName=training Nodes=train[1-4] Default=YES
PartitionName=eval-slices Nodes=slices
PartitionName=eval-service Nodes=service
```

In `gres.conf`, name existing compute instance files and whole MPS devices.

```ini
NodeName=slices Name=gpu MultipleFiles=/dev/nvidia0,/dev/nvidia-caps/nvidia-cap11,/dev/nvidia-caps/nvidia-cap12
NodeName=slices Name=gpu MultipleFiles=/dev/nvidia0,/dev/nvidia-caps/nvidia-cap21,/dev/nvidia-caps/nvidia-cap22
NodeName=service Name=gpu File=/dev/nvidia0
NodeName=service Name=mps File=/dev/nvidia0 Count=100
```

Set `ConstrainDevices=yes` in `cgroup.conf`. In `purr.conf`, keep all fields
of each pool on its own partition line.

```ini
Partition=eval-slices GpuPacking=mig GpuWorkload=eval
Partition=eval-service GpuPacking=mps GpuWorkload=eval MpsUid=1001 MpsPercent=25 MpsMemory=8G MpsMaxBusy=40 MpsBroker=/run/site/mps.sock MpsPipes=/run/site/pipes
```

### Existing MIG instances

Each configured GPU must match a discovered compute instance. One grant
takes one instance. The supervisor verifies the corresponding character
devices, UUID and distinct GPU instance for every compute instance. It
requires complete inventory and rejects aliases, missing devices and several
compute instances sharing a GPU instance. Device cgroups deny the other
instances. The assigned UUID is used for CUDA visibility. Inherited MPS
settings are removed.

### Managed MPS

MPS is limited to **one trusted nonroot service UID** in a dedicated
partition. It is unsuitable as a boundary between mutually untrusted jobs.
The site must prevent access to unrelated services and direct, unmetered
access to each card. See NVIDIA's [MPS usage guidance](https://docs.nvidia.com/deploy/mps/latest/when-to-use-mps.html)
and [client setup](https://docs.nvidia.com/deploy/mps/latest/appendix-common-tasks.html).
The service endpoint must expose just the selected physical card. The node
sets `CUDA_MPS_PIPE_DIRECTORY` to the configured pipe root followed by
`/MAJOR-MINOR` using decimal device numbers. It sets
`CUDA_MPS_ACTIVE_THREAD_PERCENTAGE` to the granted percentage and removes
a second CUDA device mask for clients of the service. A GPU-free step keeps
an empty mask and gets no service pipe.

Each GPU must have exactly 100 configured MPS units. `MpsPercent` is
1 through 99. `MpsMemory` is a positive per-allocation VRAM limit.
`MpsMaxBusy` is 0 through 99 percent. Placement on a partly occupied card
needs a complete node sample received in the last five seconds, enough
free VRAM, combined measured busy time within the threshold, no thermal
slowdown and enough unreserved units. Daemon loss or reconnect discards
earlier measurements. A controller timer expires them even while idle.
The first placement on an empty card still requires the broker's check.

## Site broker contract

A trusted root-owned broker must independently reserve and enforce the
aggregate allocation limits across all clients of the job cgroup. The
client's environment is a hint and can be changed by the program. If the
site cannot enforce the limits or cannot attribute use reliably, it must
refuse requests. Sites with the required MPS v3 facilities can run the
optional [`purr mps-broker`](mps-broker.md). It needs a pre-provisioned
server and static SM partitions. A site adapter can implement the same
protocol. NVIDIA's standard MPS socket does not speak this wire format.

The shepherd connects once per attempt to `MpsBroker`, an absolute Unix
stream socket with root ownership and root peer credentials. Use a private
trusted directory. The configured pipe root and its parents must likewise
be trusted. The final device pipe directory may belong to the service UID.

Requests and replies are single lines with one ASCII space between fields
and a final newline. The challenge is 32 lowercase hexadecimal digits,
fresh for each exchange. Numeric fields are unsigned decimal integers.
The first request binds the job, attempt, service UID, character device and
job cgroup inode.

```text
purr-mps-v1 CHALLENGE open JOB ATTEMPT UID MAJOR MINOR PERCENT MEMORY_MIB MAX_BUSY CGROUP_INODE
enforced CHALLENGE AGE_MS BUSY FREE_MIB PREVIOUS_PERCENT PERCENT MEMORY_MIB
```

The broker must authenticate the connecting shepherd and resolve its
live cgroup. It must serialize concurrent requests, check the identity,
install the agreed limits and reserve the units **before** replying.
`FREE_MIB` must account for outstanding commitments. A sample older than
1,000 ms, busy above the threshold, free memory below the limit, a
previous percentage plus this grant above 100, or either echoed limit
differing from the requested value fails the launch. The reply is
bounded to 224 bytes including newline, within 350 ms.

The same descriptor is held through cleanup. A new step checks the lease
before starting tasks. The supervisor also renews every 500 ms while
running or suspended.

```text
purr-mps-v1 CHALLENGE renew
enforced CHALLENGE AGE_MS BUSY FREE_MIB CURRENT_PERCENT PERCENT MEMORY_MIB
```

`CURRENT_PERCENT` now includes this job. The response must confirm a
fresh observation, continuing enforcement and unchanged limits. An already
running job may itself consume its budget. The broker must withdraw its
authority on a closed or expired connection and fence any surviving
workload before reuse, including if the shepherd crashes or stalls.
Treat one second without a successful renewal as expiry. The supervisor
terminates work on failure and normally closes its stream once the job
cgroup is empty. A managed launch or lease failure is a node failure and
can drain the node. The operator must resolve the underlying condition
before returning it to service. Existing site policies remain pinned to
the running shepherd. A new run cannot mix a different policy with an
active one on that node.

## Evidence and limits

`bash tests/vm/run-gpu-mode.sh` exercises real private daemons and cgroups
with emulated character devices, a synthetic meter, controlled management
commands and the production broker in
a disposable VM. It never asks physical GPUs to change state. The tests
verify node restart, broker silence and loss, bad limits and samples,
and denial of another compute instance. They do not establish physical
driver correctness, throughput or latency under real MPS load.
The [Lean model](../proof/PurrProofs/GpuMode.lean) checks arithmetic and
consent. The [bounded protocol model](../proof/tla/GpuMode.tla) treats
broker withdrawal as a logical fence. It assumes the site honors that
contract and fair cleanup eventually reaps processes.
