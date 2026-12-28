# Pairing complementary GPU workloads

A job that keeps the compute units busy may leave memory bandwidth free. When
two cards can run a new job, purr can use measurements from earlier attempts to
choose the card where the two workloads compete less.

On a partition already configured for [GPU shares](gpus.md#share-a-card),
add this line to `purr.conf` and reconfigure.

```text
Partition=evaluation GpuPairing=yes
```

`scontrol show partition evaluation` shows the setting. It is off by default.
When every partition has pairing off, the daemon sends no profile messages
and the controller records no learned profiles.

Use stable job names and scripts for comparable work.

```bash
sbatch -p evaluation -J score --gres=shard:4 score.sh
```

Pairing changes the ranking of shared devices and nodes for a single-node
request. It does not enable sharing, increase any shard limit, start MPS,
repartition a GPU, or change the rules for whole devices or exclusive jobs.
A job must already fit its chosen partition and the card. The scheduler
keeps node weight, thermal status, borrowing and topology ahead of the
pairing preference. It avoids a slowed card before comparing profiles.

## What is measured

The node maps each meter PID to a current run by cgroup membership or
shepherd ancestry. NVIDIA process samples supply compute and device-memory
activity. The kernel meter can supply kernel duty and resident memory.
Additional counters can come from a site `GpuMeter`. A sample might contain
these lines.

```text
gpu /dev/nvidia0 memory 80000 used 20000
use /dev/nvidia0 pid 12345 used 20000 busy 40 sm 72 hbm 15 tensor 85 pcie 9 nvlink 20
end
```

`used` and `memory` are MiB. All other numbers on the `use` line after
`used` are activity percentages from 0 to 100. `sm` supplies compute
activity when known, with `busy` as the fallback. `hbm` means device-memory
activity. `tensor`, `pcie` and `nvlink` describe tensor units, the host link
and GPU links. The meter should omit unavailable readings. Link rates
describe measured device traffic. They do not reserve a fabric route.

The controller accepts a reading only from the node's current connection
for an active attempt holding the reported device on that node. It ignores
duplicate rows, invalid percentages and stopped or ending jobs. Each device
has one aggregate of the current measurements, capped at 100 per counter.
Live readings expire after five seconds and are discarded on disconnect,
reconnect, device release or restart.

The controller learns from successful attempts with at least two device
samples on a contributing node. It records a moving average with at most
seven old samples of weight per new observation. The history is indexed by
user ID, job name and script identity or program path. A different user or
script starts without that prediction. The controller keeps up to 4,096
keys in the current table and snapshots. Earlier observations can remain
in the event log until compaction. Profiles expire for placement
after seven days. Changing applications under the same key can make
predictions inaccurate until new observations replace them.

For each of compute activity, resident memory fraction, device-memory
activity, tensor use, PCIe and NVLink, multiply the predicted percentage
by the live percentage and add the six products. Lower scores win.
Missing historical counters have weight zero. Missing live counters
contribute a neutral 50 percent. With no prediction or no distinction in
live pressure, the usual packing and locality rules break the tie.

## Matched simulation

The [comparison](../crates/core/src/machine/tests/pairing.rs) uses real
controller and placement code with two simulated cards. Each incumbent
holds six of ten shares and each incoming job needs four. It covers all
six pairs of compute, memory, PCIe and NVLink bottlenecks, in both arrival
orders, at 80, 85, 90 and 95 percent intensity. Each other engine uses
100 minus that intensity. Both policies see the same workloads and devices.

An independent service model gives each card 100 units per engine per tick.
One pair takes 1,000 ms or ten times the largest sum on any engine, whichever
is greater. Useful utilization divides the work over those four engines by
the corresponding capacity during the modeled service time. Tensor activity
is already represented in compute work.

| Placement | Pairs | Simulated useful utilization | Simulated p95 service time |
|---|---:|---:|---:|
| Standard packing | 96 | 45.455% | 1,900 ms |
| Pairing enabled | 96 | 62.500% | 1,000 ms |

Reproduce the comparison with `cargo test -p purr-core --lib matched_two_card -- --nocapture`.
The [private daemon test](../crates/purr/tests/pairing.rs) also sends scripted
measurements through a real node and controller, restarts the controller and
checks the device index given to the next job. These tests do not establish
an improvement on physical GPUs. Measure actual throughput and p95 latency
at the intended site, including a fallback to standard packing if workloads
change phases faster than the meter observes them.
