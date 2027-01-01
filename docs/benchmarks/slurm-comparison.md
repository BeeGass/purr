# Development builds of 0.2 and Slurm 25.11.2

**For the released 0.2.2, see [Performance](../performance.md).** This page is the record of the builds
that led to it, and of what is not measured again for each release: MPI, failover, 64 nodes, GPUs, and
208 commands compared one by one. Most of the short latencies here were taken with the state in
memory (`tmpfs`), so they are lower than on a disk.

Purr returned queue listings, launched short jobs, started the 64-node test cluster
and broadcast a 1 MiB file across 64 nodes sooner in the paired tests below. Slurm
acknowledged a lone NVMe submission in memory sooner (`2.01 ms` versus `2.96 ms`
waiting for `pwritev2(..., RWF_DSYNC)` on physical Btrfs NVMe), while losing `200` of
`200` acknowledged jobs on immediate `SIGKILL` versus `0` of `200` for purr. Choose the
workload and durability policy that match your site.

[Queue traffic](#queue-traffic) ·
[Storage](#storage-and-recovery) · [Clusters and MPI](#clusters-and-mpi) ·
[GPUs](#gpu-sharing) · [CLI compatibility](#cli-compatibility) ·
[Verification](#verification)

## Builds and conditions

The [measurements](../../bench/results/format7) span several Format 7 development
builds on 30 December 2026 through 1 January 2027. The table identifies the commits
that recorded the results and the stripped daemon size in each commit's metadata.
The standalone check has no paired Slurm run.

| Results commit | `purr-daemon` bytes | Measurements first recorded there |
|---|---:|---|
| `56c4283` | 5,997,320 | Five idle rounds, deep queue and 16-reader load |
| `c64547c` | 6,100,360 | Columnar queue listings, 32 readers, memory, initial disk trial and 16 node daemons |
| `4658890` (revision 12) | 6,490,120 | Physical RTX PRO 6000 GPU, MPI, standalone check and root VM results |
| `6704991`+ (revision 13) | 6,573,392 | `RWF_DSYNC` NVMe, 64 node daemons, pipelined K-ary `sbcast`, warm `GpuMeter` / shared GPU energy, event-driven & quorum HA, and updated verification counts |

[Revision 13 metadata](../../bench/results/format7/metadata.json) and the
[revision 13 run record](../../bench/results/format7/verified-all-axes-r13.json)
record the build base (`6704991`), SHA-256 digests, `opt-level = "z"` (with
`opt-level = 3` on crypto/checksum crates), Rust 1.101.0 and the 10,034,120-byte
full `purr` binary. The host was a 32-thread Ryzen 9 9950X3D running x86-64 Linux
7.0.0-48-generic; revision 13 ran inside a 12-CPU, 20 GiB `purr run` cgroup while
other workloads shared the remaining host cores. The physical storage and GPU tests
used Btrfs on NVMe and one NVIDIA RTX PRO 6000 Blackwell.

The [single-node harness](../../bench/README.md) uses private daemons. Its tuned
Slurm profile sets `bf_interval=1,batch_sched_delay=0` and an empty epilog.
The [adapter](../../bench/adapter-slurm.sh) and the conditions record in each
JSON Lines file give the settings for those runs. Host load, CPU sets, storage
and queue sizes vary across experiments. Compare columns within a row. A p50 is
a median, and p95 and p99 mark the upper tail of the observed samples. Small
samples give little information about rare delays.

## Queue traffic

| Workload | purr | Slurm, tuned | Data |
|---|---:|---:|---|
| `srun /bin/true` p50 | 2.40 ms | 26.80 ms | [Idle](../../bench/results/format7/idle-5round.tsv) |
| `srun /bin/true` p99 | 2.89 ms | 35.54 ms | [Idle](../../bench/results/format7/idle-5round.tsv) |
| Empty `squeue` p50 | 0.67 ms | 1.25 ms | [Idle](../../bench/results/format7/idle-5round.tsv) |
| 1,000 separate jobs, elapsed | 0.783 s | 7.469 s | [Idle](../../bench/results/format7/idle-5round.tsv) |
| 1,000 tasks in an array, elapsed | 0.566 s | 8.252 s | [Idle](../../bench/results/format7/idle-5round.tsv) |
| 10,000 pending jobs, `squeue` p50 | 7.19 ms | 32.13 ms | [Columnar](../../bench/results/format7/squeue-columnar-10k.tsv) |
| Same queue, `squeue -l` p50 | 7.83 ms | 32.37 ms | [Columnar](../../bench/results/format7/squeue-columnar-10k.tsv) |
| Same queue, sorted listing p50 | 7.12 ms | 30.70 ms | [Columnar](../../bench/results/format7/squeue-columnar-10k.tsv) |
| 32 clients reading 5,000 jobs | 1,160.1 queries/s | 635.5 queries/s | [Load](../../bench/results/format7/live-replica-scale.tsv) |
| `sbatch` p50 during those reads | 0.96 ms | 161.12 ms | [Load](../../bench/results/format7/live-replica-scale.tsv) |
| `srun` p50 during those reads | 2.30 ms | 416.24 ms | [Load](../../bench/results/format7/live-replica-scale.tsv) |

The idle rows report medians across five alternating rounds on `tmpfs`. The
columnar run used 20 samples over five rounds with non-array jobs. The 32-client
test reports 15 samples. A [16-client run](../../bench/results/format7/read-replica-storm.tsv)
used an earlier build and recorded 552 versus 254 queries/s for live daemons.
The in-process row in that file excludes the cost of a client and transport.

The earlier [purr](../../bench/results/format7/deep_queue-purr-daemon.jsonl)
and [Slurm](../../bench/results/format7/deep_queue-slurm-tuned.jsonl) deep-queue
logs show why the listing format matters. Filling the queue took 1.92 and 3.47 s
respectively. Requesting one job with `squeue -j` took 0.75 and 1.29 ms at p50,
and `scontrol show job` took 0.86 and 1.27 ms. Listing all 10,000 jobs took
**36.94 versus 26.97 ms** in those runs. The later columnar format shares repeated
strings across rows. Both systems' timings changed between runs.

The [array experiment](../../bench/results/format7/query-tail-5round.tsv)
measured a different interval. The [probe](../../crates/ctld/tests/query_storm.rs)
starts before submitting a job and stops when a mock node receives the launch.
Across five rounds and four variants, the recorded dispatch p50 was 1.429 ms,
p99 was 1.757 ms and maximum was 21.115 ms. Direct cache hits accounted for
98.1–98.3% of reads. Starting the user's process falls outside this measurement.

### Memory

| [Paired footprint run](../../bench/results/format7/footprint-sub5mb.tsv) | `purr-daemon` | Slurm, tuned |
|---|---:|---:|
| Empty queue, proportional set size | 2.36 MiB | 7.87 MiB |
| 10,000 jobs, proportional set size | 25.78 MiB | 76.25 MiB |
| Idle wakeups per second | 0.00 | 131.66 |

Proportional set size (PSS) counts each process's share of shared pages.
The table converts the Linux `kB` values to MiB by dividing by 1,024.
The later [revision 12 standalone run](../../bench/results/format7/unconditional-gate.json)
recorded 5,074 KiB of empty PSS (4.96 MiB), 644 KiB of anonymous resident memory,
three idle threads and a 1.636 ms `srun` p50. Its binary differs from the one
used for both the paired footprint and the five idle rounds.

## Storage and recovery

On physical Btrfs NVMe, purr synchronized its write-ahead log in a single
`pwritev2(..., RWF_DSYNC)` syscall (falling back cleanly to `pwrite` + `fdatasync`
where unsupported) before acknowledging submissions. It used pre-zeroed 1 MiB log
segments with copy-on-write disabled (`FS_NOCOW_FL`), recycled batch buffers, and
adaptive burst coalescing (`0 µs` added delay at `QD=1`, bounded `150 µs` window
under active concurrent bursts). Slurm acknowledged submissions in memory in these
tests.

| [Revision 13 NVMe trial](../../bench/results/format7/nvme-qd1-and-burst.tsv) | purr | Slurm |
|---|---:|---:|
| One `sbatch` outstanding, p50 | 2.96 ms | 2.01 ms |
| One `sbatch` outstanding, p95 | 3.07 ms | 2.43 ms |
| 1,000 jobs, submission rate | 3,082.1 jobs/s | 2,731.2 jobs/s |
| 1,000 jobs, time to completion | 8.744 s | 22.492 s |
| Acknowledged jobs lost after immediate `SIGKILL` | 0 of 200 | 200 of 200 |

An [earlier disk trial](../../bench/results/format7/disk-durability-bench.tsv)
recorded the opposite ordering for burst submission rate, at 3,000.8 jobs/s
for purr and 4,408.3 for Slurm. Its crash trial lost 0 of 200 jobs for purr
and 100 of 100 for Slurm. Each trial killed a controller process. Power loss,
disk failure and destruction of the state directory require separate tests (see
`PURR_HA_SYNC_MODE=quorum` below for synchronous standby replication across
primary disk loss).

## Clusters and MPI

The [64-node test](../../bench/results/format7/cluster-64node-vs-slurm.tsv) ran
64 node daemons with a primary and standby controller for purr, and 64 node
daemons and one controller for Slurm. The two setups used Noise over TCP and
Munge authentication respectively. They shared one physical host.

| Workload | purr | Slurm |
|---|---:|---:|
| Cold start until all nodes were idle | 133.0 ms | 172.5 ms |
| Controller and node daemon PSS, reported MB | 46.59 | 107.89 |
| PSS with 65 purr tunnels, same Slurm baseline excluding `munged`, MB | 73.51 | 107.89 |
| `srun -N64 -n64 /bin/true` p50 | 63.16 ms | 1,773.71 ms |
| Same launch, p95 | 68.86 ms | 1,787.01 ms |
| 256 two-node jobs, time to completion | 0.486 s | 0.738 s |
| 1 MiB `sbcast` p50 | 26.16 ms | 39.29 ms |
| 32 concurrent `squeue` clients | 5,919.1 queries/s | 2,061.1 queries/s |

Cold startup included the purr standby and 65 Noise-TCP tunnels (5-round median
`133.0 ms`, range `111.23–170.70 ms`, inside a 12-CPU cgroup); summing PSS across
all 131 daemon and detached tunnel processes measured `73.51 MB` (`46.59 MB` across
the controller and 64 node daemons, matching Slurm's `slurmctld` + 64 `slurmd`
excluding `munged`). The [broadcast](../../crates/purr/tests/sbcast_compress_tree.rs)
pre-compressed the 1 MiB ELF once in parallel LZ4 chunks, fanned out via node-to-node
`Knock::FileRelay` subtrees (`K=16` p50 `26.16 ms` / p95 `32.11 ms`; `K=8` p50
`26.49 ms`), and streamed unprivileged writes directly in-process via
`DirectFileWriter`, matching Slurm's `TreeWidth=16`. Local file delivery cannot
predict performance across physical network links.

With event-driven WAL commit push (`0.63 ms` separate-store catch-up) and fast
socket watchdog polling, the 64-node run recorded a **55.05 ms** primary-to-standby
failover with separate replicated state directories, CLI recovery and 20 of 20 jobs
preserved (down from `180.3 ms` under `25 ms` polling). With opt-in synchronous
quorum replication (`PURR_HA_SYNC_MODE=quorum`), `sbatch` measured `4.56 ms` p50
and preserved **20 of 20** acknowledged jobs across an immediate zero-wait `SIGKILL`
followed by complete removal of the primary's WAL files (`53.66 ms` failover).
The [16-node trial](../../bench/results/format7/multinode-virtual-cluster.tsv)
recorded 6.34 ms for shared-state recovery and zero lost commits. The
[failover tests](../../crates/purr/tests/daemon_cli_ha_e2e.rs) exercise these
configurations. Each timing describes the observed setup.

The [PMI-2 test](../../bench/results/format7/mpi-purr-vs-slurm.tsv) timed
initialization, key exchange, a fence and finalization across 16 ranks on four
logical nodes. Over 15 rounds, p50 was **20.95 versus 139.63 ms** and p95 was
21.79 versus 142.14 ms. Application compute and sustained network throughput
fall outside this interval.

The [MPI compatibility run](../../bench/results/format7/mpi-3distro-real.json)
passed 29 checks on Debian 12, 29 on Ubuntu 26.04 and 34 on Rocky Linux 9.
Those 92 container checks include Open MPI, MPICH, the `libpmi2.so` shim and
cleanup after cancellation. The Rocky Linux MVAPICH2 cases cover abort and
cleanup without InfiniBand. See [MPI](../mpi.md) for setup and limits.

## GPU sharing

The [CUDA timing run](../../bench/results/format7/gpu-purr-vs-slurm.tsv) used
one RTX PRO 6000. A step allocated memory, ran a kernel and synchronized.
The single-step percentiles cover 15 rounds.

| Workload | purr | Slurm |
|---|---:|---:|
| Single CUDA step, p50 | 305.31 ms | 307.54 ms |
| Single CUDA step, p95 | 404.09 ms | 334.18 ms |
| Four 1 GiB jobs, `shard:16` on both | 1.667 s | 2.005 s |
| Same purr run compared with whole-card Slurm jobs | 1.667 s | 10.006 s |

Purr enforced a per-job VRAM limit for the shard test. The Slurm shard run
used no VRAM enforcement. Whole-card reservations serialized the four jobs.

The [revision 12 hardware checks](../../bench/results/format7/physical-gpu-rtx6000.json)
record a VRAM overrun ending in `OUT_OF_MEMORY` and an idle job timing out
after a warning. With guests frozen the owner retained 99.33% of its solo
kernel rate. The recorded time to make room for a newcomer was 211.87 ms.
In revision 12, the NVML meter advanced by 821.88 J while unrelated processes
were present and the exclusive fence recorded **0 J**, while per-step meter
respawns (`nvmlInit_v2()`) added a `+98.78 ms` p95 spike (`404.09 ms`). Revision
13 keeps `purr meter` warm across back-to-back GPU steps (`3 s` idle keepalive,
**0 respawns** across 15 sequential `--gres=shard:16` steps, `10.17 ms` p50 /
`11.97 ms` p95 with a simulated `115 ms`-cold-init `GpuMeter`) and adds
conservation-bounded, stranger-discounted proportional shard energy attribution
([`Tenants::shared_deltas`](../../crates/node/src/tenants/accounting.rs),
attributing `1,500 J` and `1,200 J` across two concurrent shard jobs alongside
an external stranger process in
[revision 13](../../bench/results/format7/verified-all-axes-r13.json)). Physical
RTX PRO 6000 CUDA kernel timings above remain at revision 12 (`4658890`) pending
a host reboot to align the loaded `nvidia.ko` `595.112.07` kernel module with
upgraded userspace `libnvidia-ml` `595.112.13`. See [GPU lending](../gpus.md)
for the policy and the limits of sampling.

## CLI compatibility

The [208-case report](../../bench/results/format7/slurm-diff-175.json) covers
13 commands. The [runner](../../tests/slurm-diff/run.py) evaluates each case
according to its [comparison settings](../../tests/slurm-diff/cases).

| Compared fields | Matches | Documented differences | Total |
|---|---:|---:|---:|
| Exit status only | 98 | 17 | 115 |
| Exit status and normalized standard output | 87 | 6 | 93 |
| **Total** | **185** | **23** | **208** |

No case requested comparison of standard error. The run left zero unclassified
differences. A match can include two commands rejecting the same input.
[Compatibility](../compatibility.md) explains differences and partial support.

Separate integration tests cover behavior beyond the fields compared above.

| Area | What the tests exercise |
|---|---|
| Job placement | [Heterogeneous jobs and resizing](../../crates/purr/tests/hetjob_and_resize.rs), [core reservations, partition updates and simulated RAPL readings](../../crates/purr/tests/reservations_partitions_energy.rs) |
| Steps and policy | [X11 forwarding to a mock server](../../crates/purr/tests/srun_x11_live_e2e.rs), [out-of-process SPANK hooks](../../crates/purr/tests/spank_live_daemon_e2e.rs), [workload keys and burst buffers across restart](../../crates/purr/tests/ecosystem_live_daemon_e2e.rs) |
| Programmatic access | [TLS, client certificates, YAML and accounting writes](../../crates/purr/tests/rest_enterprise_tls_yaml.rs), [Rust client over a Unix socket](../../crates/purr/tests/sdk_interop.rs) and [Python client](../../sdk/python) |

## Verification

The [revision 12](../../bench/results/format7/unconditional-gate.json) and
[revision 13](../../bench/results/format7/verified-all-axes-r13.json) records
capture the verification commands and outcomes. The
[correctness guide](../correctness.md) describes the models and their limits.

| Check | Recorded result |
|---|---|
| Rust workspace | 2,404 tests passed, 0 failed, 29 ignored. The PMI shim and Python SDK ran separately. |
| [Lean](../../proof/README.md) | 5,298 theorems among 10,363 declarations. The audit reported only `propext`, `Classical.choice` and `Quot.sound`. |
| [TLA+](../../proof/tla/README.md) | 615 checks in the quick and trace run, 0 mismatches against expected outcomes, including negative cases. |
| Simulator | 50,000 fault seeds and 5,000 fuzz seeds completed. |
| [API checks](../API_AND_VERIFICATION.md) | 1,554 source files scanned with 0 errors and 0 warnings. |
| Root VM | [17 main](../../bench/results/format7/vm-main-r12.json) and [5 optional](../../bench/results/format7/vm-optional-r12.json) suites passed. |

The virtual machines cover kernel integration, restart, device isolation and
recovery. Physical multi-host racks, InfiniBand fabrics, partitioned MIG
hardware, CXL hotplug devices and ARM64 performance remain outside these
measurements. The [feature register](../feature-coverage.md) separates
implemented behavior from deployment evidence.
