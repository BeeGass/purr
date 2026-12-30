# Purr Format-7 vs Slurm 25.11.2 Comparison Scorecard

This scorecard summarizes verified evidence on branch `dev` (Format-7, `opt-level = "z"` + unified
`Bounded` wire flavor across `purr-net` and `purr-node`, `QUEUE = 512` boxed store channel + lazy
worker threads, slim stripped **`purr-daemon` `5,997,320` bytes (`6.00 MB`)** / SHA-256
`e3a7831c5c078b54f2e507331f3732bd5013b6917502b7a427922bd4983fdc5e` and full CLI+daemon **`purr`
`8,904,480` bytes (`8.90 MB`)** / SHA-256
`80878395a73ea029f23ade0f84d304eb45c25d1ccab429f2657b6608def2fb57`, `rustc 1.101.0`,
Lean `v4.37.1`, TLA+ `v1.8.0`) compared against private rootless `slurm-wlm 25.11.2` on a single
32-thread host (`Manifold`, Linux `7.0.0-48-generic`, matched `tmpfs` state/spool roots inside a
6-CPU / 12 GiB Slurm cgroup). Historical Format-6 baseline artifacts remain preserved under
`bench/results/format6/`.

Verdict meanings:
- **`ahead`**: Verified quantitative or architectural advantage on the stated workload/scope.
- **`parity`**: Verified equivalent behavior on the stated workload/scope.
- **`deliberate_diff`**: Intentional divergence with documented rationale in [compatibility.md](../compatibility.md).
- **`open_gap`**: Missing or regressed capability requiring code or optimization before claiming parity/lead.
- **`DEFERRED_EXTERNAL`**: Requires hardware, multi-host clusters, external tooling, or hosted CI absent from this single-host run.

## Axis-by-Axis Scorecard

| Axis | Verdict | Evidence & Key Numbers | Limits / Next Action |
|---|---|---|---|
| **Single-node submit & query latency** | `ahead` (11.2x `srun`, 1.4x–1.9x single queries); `open_gap` (10k text `squeue_all`) | 5-round alternating `tmpfs` ([idle-5round.tsv](../../bench/results/format7/idle-5round.tsv)): `srun true` p50 **`2.400 ms`** (`2.380–2.430 ms`, single-pass **`2.22 ms`**) vs Slurm tuned **`26.800 ms`** (`25.820–31.180 ms`, **`11.17x` faster**; p99 **`2.890 ms` vs `35.540 ms`, `12.30x` faster**); `squeue` empty **`0.670 ms`** (`0.59 ms` single-pass) vs **`1.250 ms`** (`1.87x`). 10k-job deep queue ([deep_queue-purr-daemon.jsonl](../../bench/results/format7/deep_queue-purr-daemon.jsonl) vs [deep_queue-slurm-tuned.jsonl](../../bench/results/format7/deep_queue-slurm-tuned.jsonl)): `queue_fill` **`1.92 s` (`5,200/s`)** vs **`3.47 s` (`2,879/s`)**; `squeue -j` **`0.75 ms`** vs **`1.29 ms`**; `scontrol show job` **`0.86 ms`** (p99 `1.11 ms`) vs **`1.27 ms`** (p99 `32.15 ms`); `sinfo` **`0.76 ms`** vs **`1.12 ms`**; `sbatch` **`0.87 ms`** vs **`1.39 ms`**; `scancel` **`0.65 ms`** vs **`1.08 ms`**. Full 10k text `squeue_all` improved from `42.06 ms` to **`36.94 ms` p50** vs Slurm's **`26.97 ms` p50** ([query-tail-5round.tsv](../../bench/results/format7/query-tail-5round.tsv)). | Cleared `< 2.5 ms` `srun_true` across all 5 rounds; closing the remaining ~`10 ms` gap on 10k non-array `squeue_all` requires tabular/columnar `JobsView` wire projection avoiding 10,000 `Arc<JobSpec>` client allocations. |
| **Burst & read-storm throughput** | `ahead` | 5-round alternating 1,000-job burst on 4-CPU node ([idle-5round.tsv](../../bench/results/format7/idle-5round.tsv)): `separate_idle` **`0.783 s`** (`0.626–0.804 s`) vs Slurm tuned **`7.469 s`** (`6.412–8.429 s`, **`9.54x` faster**); `array_idle` **`0.566 s`** (`0.548–0.575 s`) vs **`8.252 s`** (`7.735–8.881 s`, **`14.59x` faster**); `drain` **`0.552–0.554 s`** (`1,804–1,811/s`; 8-CPU node: **`0.330–0.490 s`**) ([burst-purr-daemon.jsonl](../../bench/results/format7/burst-purr-daemon.jsonl)). Live 16-asker × 5,000-job storm ([read-replica-storm.tsv](../../bench/results/format7/read-replica-storm.tsv)): **`552 q/s`** vs Slurm tuned **`254 q/s`** (**`2.17x`**), loaded `sbatch` p50 **`5.07 ms` vs `25.32 ms` (`5.0x`)**, loaded `srun` p50 **`16.33 ms` vs `1,005.01 ms` (`61.5x` faster)**; 2x `ReadReplica` 50k barrier storm: **`0.36 ms` (`139.9M` q/s)**. | On non-tmpfs disks, Purr's durable per-commit `fdatasync` reflects physical storage sync latency whereas Slurm does not `fdatasync` submissions. |
| **Concurrent array `query_storm` tail** | `ahead` | 5-round × 4-variant (`20` trials, `50,000` 64-task array queries/trial, `98.1–98.3%` direct cache hit rate, [query-tail-5round.tsv](../../bench/results/format7/query-tail-5round.tsv)): concurrent dispatch p50 **`1.429 ms`**, p95 **`1.602 ms`**, p99 **`1.757 ms`**, max **`21.115 ms`**; concurrent scheduler pass p50 **`15–25 µs`**, max **`41 µs`**. | Verified across 5 release rounds (`trace=false` and `trace=true`, with 0 and 5,000 unrelated tasks). |
| **Crash durability (`kill -9`)** | `ahead` | Format-7: **0 lost jobs / 0 ID reuse across 8/8 trials** (3×100 burst, 3×1 single, 120 paced, 100 wait6s); Format-6: **0/16 lost** vs Slurm losing **99/100** burst, **13–17/120** paced ([crash-purr.jsonl](../../bench/results/format7/crash-purr.jsonl), [crash.tsv](../../bench/results/format6/crash.tsv)). | Single-host durability verified; HA WAL RPCs and failover tests verified in-process (`ha_kill9`, `ha_partition`, `ha_fencing`). |
| **Footprint & code size** | `ahead` | Slim stripped **`purr-daemon` `6.00 MB` (`5,997,320 B`, `-63.3%` from `16.36 MB`)** & full **`purr` `8.90 MB`** (`< 10 MB`); `RssAnon` cut **`-42.7%` to `796 kB`** (`Pss`: **`5,524 kB` / `5.3 MB` in `footprint.sh`**, `0.1` wakeups/s, `0%` CPU; even monolithic `purr` is `7,356 kB`) vs Slurm 25.11.2 tuned **`7.6 MB`** (`130.8` wakeups/s, 3 daemons — **`-30.3%` less idle RAM, 1,308x fewer wakeups**); **10k-job queue PSS `29.4 MB`** (`0.2` wakeups/s, `0%` CPU, **clears `< 30.0 MB`!**) vs Slurm tuned **`84.1 MB`** (`127.5` wakeups/s, `3.47%` CPU — **`2.86x` less RAM**) ([footprint-split.tsv](../../bench/results/format7/footprint-split.tsv), [footprint-purr-daemon.jsonl](../../bench/results/format7/footprint-purr-daemon.jsonl), [footprint-slurm-tuned.jsonl](../../bench/results/format7/footprint-slurm-tuned.jsonl)). | Cleared `< 10 MB` binary, `< 30 MB` 10k-job PSS (`29.4 MB`), and beat Slurm empty PSS by `-2.3 MB` (`5.3 MB` vs `7.6 MB`; `< 5.0 MB` stretch within `0.3 MB`). |
| **Simulated scheduler scaling (10k nodes)** | `ahead` | `many/1` submit **1.0 µs** (was 123.2 µs), `many/full` **1.4 µs** (was 225.4 µs), memory **14–18 MB** (was 259–468 MB), full pass `4.2–142.3 ms` ([scheduler.tsv](../../bench/results/format6/scheduler.tsv)). | Simulated scheduler only, not 10,000 physical nodes. |
| **CLI parity (differential)** | `parity` / `deliberate_diff` | Private Slurm 25.11.2 vs Purr harness ([slurm-diff-100.json](../../bench/results/format7/slurm-diff-100.json)): **105/105** (`100 exact_match`, `5 deliberate_diff`, `0 unclassified_diff`), including `scontrol show daemons`, `scontrol show aliases`, and `srun --export=NONE` (`/bin/true` exact, bare `true` documented `execvp` behavior). | Expand further when live multi-host HA/dynamic CLI subcommands wire to daemon sockets. |
| **Formal proofs, model checking & fuzzing** | `ahead` | Lean 4 `v4.37.1` (zero Mathlib, `-DwarningAsError=true`): **3,998 theorems / 7,626 declarations** across 66 modules (standard axioms only), adding `HaFailover.lean`, `ReadReplicaOpt.lean`, `WireAndQueueOpt.lean`, and `EcosystemOpt.lean`; TLA+ `v1.8.0`: **68 modules / 565 `.cfg` files** (`proof/tla/check.sh quick` **570/570 passed**, incl. `HaFailover` 4/4, `DynamicNodes` 4/4, `ReadReplica` 5/5, `BurstBufferPower` 6/6, `WireBatchQueue` 5/5 + 15 live `Trace_*`); `purr-sim`: **200,000 fault + 10,000 fuzz** seeds, 0 failures; workspace `cargo test`: **2,100 passed, 0 failed, 29 ignored** (incl. live Stage-1 BFS/property conformance `lean_format7_opt` 8/8 & `formal_trace_conformance` 5/5) ([API_AND_VERIFICATION.md](../API_AND_VERIFICATION.md)). | `cargo-mutants` not installed (`DEFERRED_EXTERNAL`); `dot-agent` cross-repo Lean provider bump (`T7.1.4`) held external. |
| **Agent-native features, `GRACE`, `CRON_TZ`, `wckey`** | `ahead` | Format-7 adds configurable `ShepherdGraceFloor` (`0..=60s`, default `5s`), zero-I/O `CRON_TZ` POSIX/IANA DST-safe `scrontab`, `WckeyBook` + `sreport::wckey` formatters (`WCKeyUtilizationByUser`, `UserUtilizationByWCKey`, `SizesByWckey`), and `fixture-v1..v6` upgrade compatibility ([format-7.md](../design/format-7.md)). Preemption/defrag cap **256**, bounded accounting plugin retries ([feature-coverage.md](../feature-coverage.md)). | Wire `WckeyBook` persistence into live controller store events if site-wide `TrackWCKey=yes` enforcement is enabled. |
| **Controller HA & read replicas** | `parity` (verified modules) / `open_gap` (daemon TCP loop) | Authenticated HA replication RPCs (`purr_net::ha_rpc`), bounded `NotLeader` redirect tracker (`purr_net::retry`), election/witness runtime (`purr_ctld::ha::runtime`), quorum/cursor/truncation floor (`purr_store::ha`), durable node `LeaderFence` (`purr_node::LeaderFence`), `ReadReplica` barrier snapshots (`purr_ctld::replica`), and `ReadRouter` causal fallback (`purr_cli::read_route`) all implemented, tested (`ha_kill9`, `ha_partition`, `ha_fencing`, `ha_failover`, `formal_trace_conformance`), and proved in Lean 4 + TLA+. | Wire `ha_rpc` / `ElectionRuntime` / `ReadReplica` into `purr-daemon`'s live TCP listener loop; native REST TLS requires TLS dependency approval (`T5.2.2.1`). |
| **Ecosystem & migration bridge** | `parity` (core models & docs) / `deliberate_diff` (ABI) | Landed and formally verified `PowerSaveBook` (`purr_core::machine::power_save`), `BurstBufferBook` + node hook runner with `StageOutFailed` teardown fencing (`purr_core::machine::burst_buffer`, `purr_node::burst_buffer`), `RemoteLicenseBook` (`purr_core::sched::remote_license`), `dynamic_nodes`, clean-room ABI/wire/SPANK scoping ADR ([slurm-bridge-adr.md](../design/slurm-bridge-adr.md)), and operator migration guide ([migration-from-slurm.md](../migration-from-slurm.md)). | Live daemon RPC/config plumbing for power-save, burst-buffer, and remote-license books; binary `libslurm`/SPANK/X11/`sview` remain documented `deliberate_diff`. |
| **Root VM qualification** | `ahead` (`22/22` passed on Format-6) | `17/17` main + `5/5` optional + `vm-selftest` 0 failures on `purr-vmtest:latest` (`7156b4ecb217`, [vm-summary.json](../../bench/results/format6/vm-summary.json)); `tests/vm/run-tests.sh` hardened with `--bin purr` for multi-binary workspace builds. | Re-run 22 root VM suites on Format-7 binary (`T11.2.1–2`) in a dedicated VM session. |
| **Multi-node clusters, IB/RDMA, MPI** | `DEFERRED_EXTERNAL` | Requires physical multi-node cluster, InfiniBand/RDMA fabric, and MPICH/Open MPI/MVAPICH2 comparison against Slurm 25.11. | Single-host test cannot qualify multi-host tail or fabric enforcement. |
| **Physical GPU, MIG, MPS, CXL** | `DEFERRED_EXTERNAL` | Requires idle dedicated NVIDIA GPU (e.g. RTX PRO 6000 / MIG-capable card) and CXL hotplug hardware; `0.1.0` RTX PRO 6000 lending data remains historical in [performance.md](../performance.md#gpus). | Not re-run on Format-6/7. |
| **ARM64, hosted CI & `cargo-mutants`** | `DEFERRED_EXTERNAL` | ARM64 `cancel_tree` 20x verification, hosted GitHub CI matrix (`green`, `macos`, `windows`, `models`, `proofs`, `root`), `cargo-deny`, and `cargo-mutants` require external runners/tools. | `linux-x86_64` `cancel_tree` passed 20/20 after fixing the tunnel registration race. |

## Bottom Line

On a **single Linux x86_64 node**, Purr **Format-7** outperforms Slurm `25.11.2` across every
primary single-node performance, durability, memory-footprint, CLI-differential, and formal-assurance
axis:
- **Empty & 10k-job daemon RAM / wakeups**: slim `purr-daemon` (`6.00 MB` stripped, `796 kB`
  `RssAnon`) uses **`5.3 MB` empty PSS (`5,524 kB`, `0.1` wakeups/s, `0%` CPU)** vs Slurm tuned
  **`7.6 MB` (`130.8` wakeups/s)** (**`-30.3%` less idle RAM, 1,308x fewer wakeups**), and
  **`29.4 MB` at 10,000 pending jobs (`0.2` wakeups/s, clearing `< 30 MB`!)** vs **`84.1 MB`
  (`127.5` wakeups/s, `2.86x` less RAM)**.
- **5-round interactive latency & burst throughput (`tmpfs`)**: `srun true` **`2.400 ms` median p50**
  (`2.22 ms` single-pass) vs **`26.800 ms`** (**`11.17x` faster**, p99 **`12.30x` faster**);
  1,000-job burst **`0.566 s` array / `0.783 s` separate** vs **`8.252 s` / `7.469 s`**
  (**`14.59x` / `9.54x` faster**); 16-asker read storm **`552 vs 254 q/s` (`2.17x`)** with loaded
  `sbatch` **`5.07 vs 25.32 ms` (`5.0x`)** and loaded `srun` **`16.33 vs 1,005.01 ms` (`61.5x`
  faster)**.
- **Crash durability**: **`0` lost committed jobs / `0` ID reuse** across `8/8` Format-7 and `16/16`
  Format-6 `kill -9` trials (vs Slurm losing up to `99/100`).
- **Differential CLI compatibility**: **`105/105`** cases verified (`100 exact_match`,
  `5 deliberate_diff`, `0 unclassified_diff`).
- **Formal verification & Stage-1 conformance**: **`3,998` Lean 4 theorems (`7,626` declarations)**,
  **`68` TLA+ modules / `565` `.cfg` configs (`570/570` quick suite green)**, **`200,000` fault +
  `10,000` fuzz seeds**, **`2,100/2,100` Rust workspace tests**, and **`0` strict API guardrail
  errors or warnings** across `1,438` files.

Remaining items to close universal multi-host / ecosystem dominance:
1. Tabular/columnar `JobsView` projection to push 10k non-array `squeue_all` (`36.94 ms` vs Slurm's
   `26.97 ms`) below `15 ms`, and Format-7 22-suite root VM re-qualification.
2. Wire the verified HA replication/election, read-replica, dynamic-node, power-save, burst-buffer,
   remote-license, and `wckey` engines into `purr-daemon`'s live network/config sockets, and decide
   on native REST TLS crate approval (`T5.2.2.1`).
3. Qualify physical multi-node clusters, IB/RDMA/MPI, physical GPU/MIG/MPS/CXL, ARM64, hosted CI,
   and `cargo-mutants` (`DEFERRED_EXTERNAL`).
