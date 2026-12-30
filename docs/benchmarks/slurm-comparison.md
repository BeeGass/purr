# Purr Format-7 vs Slurm 25.11.2 Comparison Scorecard

This scorecard summarizes verified evidence on branch `dev` (Format-7, `opt-level = "z"` + unified
`Bounded` wire flavor, stripped release `purr` **`8,913,248` bytes** / SHA-256
`55a1559dfee56cdd4bd0639361e0afdeb0b527db2260fe174f8890bf15a63858`, `rustc 1.101.0`,
Lean `v4.37.1`, TLA+ `v1.8.0`) compared against private rootless `slurm-wlm 25.11.2` on a single
32-thread host (`Manifold`, Linux `7.0.0-48-generic`, 20 GiB cgroup for Format-7 head-to-head).
Historical Format-6 baseline artifacts remain preserved under `bench/results/format6/`.

Verdict meanings:
- **`ahead`**: Verified quantitative or architectural advantage on the stated workload/scope.
- **`parity`**: Verified equivalent behavior on the stated workload/scope.
- **`deliberate_diff`**: Intentional divergence with documented rationale in [compatibility.md](../compatibility.md).
- **`open_gap`**: Missing or regressed capability requiring code or optimization before claiming parity/lead.
- **`DEFERRED_EXTERNAL`**: Requires hardware, multi-host clusters, external tooling, or hosted CI absent from this single-host run.

## Axis-by-Axis Scorecard

| Axis | Verdict | Evidence & Key Numbers | Limits / Next Action |
|---|---|---|---|
| **Single-node submit & query latency** | `ahead` | Format-7 (`loadavg 10–17`): `srun true` **2.38 ms** p50 (p90 `3.21 ms`, max `4.24 ms`, `0` failures; **1.68 ms** direct) vs Slurm tuned **26.66 ms** (**11.2x faster**); `squeue` empty **0.64 ms** p50 vs **1.27–1.31 ms** (Format-6 `sbatch` held **0.78–0.85 ms** vs 1.45–1.53 ms; backfill **15.4 ms** vs 398–664 ms tuned) ([srun_true-purr.jsonl](../../bench/results/format7/srun_true-purr.jsonl), [commands.tsv](../../bench/results/format6/commands.tsv)). | Cleared `< 2.5 ms` `srun_true` target (`T9.3.1`). |
| **Burst & read-storm throughput** | `ahead` | Format-7 1,000-job burst: `separate_idle` **0.490 s** (`2,042.5/s`) vs Slurm tuned **4.540 s** (`220.3/s`, **9.3x**), `array_idle` **0.330 s** (`3,032.7/s`) vs **4.548 s** (`219.9/s`, **13.8x**), `separate_drain` **0.334 s** (`2,992.3/s`) vs **3.771 s** (`265.2/s`, **11.3x**), `array_drain` **0.446 s** (`2,244.0/s`) vs **3.708 s** (`269.7/s`, **8.3x**) ([burst-purr.jsonl](../../bench/results/format7/burst-purr.jsonl), [burst-slurm-tuned.jsonl](../../bench/results/format7/burst-slurm-tuned.jsonl)). Format-6 16×5,000-job storm: **1,243 vs 489 q/s** ([queries.tsv](../../bench/results/format6/queries.tsv)). | Cleared `< 0.6 s` `burst` target (`T9.3.2`). Multi-round idle storm remains future work. |
| **Concurrent array `query_storm` tail** | `ahead` | 50,000 64-task array queries in **855–865 ms** (98.3–98.5% direct cache hit rate), loaded dispatch max **1.41–3.69 ms**, scheduler pass **3 µs p50 / 5 µs max** ([query-storm-analysis.md](../../bench/results/format6/query-storm-analysis.md)). | Single 64-probe sequence; multi-round pinned tail bound remains future work. |
| **Crash durability (`kill -9`)** | `ahead` | Format-7: **0 lost jobs / 0 ID reuse across 8/8 trials** (3×100 burst, 3×1 single, 120 paced, 100 wait6s); Format-6: **0/16 lost** vs Slurm losing **99/100** burst, **13–17/120** paced ([crash.tsv](../../bench/results/format6/crash.tsv)). | Single-host durability only; live multi-host HA replication wiring is separate (`open_gap`). |
| **Footprint & code size** | `ahead` (10k/wakeups/binary), `parity`/`open_gap` (empty RSS `< 5 MB` stretch) | Stripped release binary **`8.91 MB`** (down from `16.36 MB`, **-45.5%**, clears `< 10 MB`); 10k queue **`31.1 MB`** (`0.1` wakeups/s, `0%` CPU) vs Slurm tuned **`84.1 MB`** (`127.5` wakeups/s, `3.47%` CPU — **2.7x less RAM, 1,275x fewer wakeups**); empty queue PSS **`7.9 MB`** (`0.1` wakeups/s, 1 combined process) vs Slurm tuned **`7.6 MB`** (`130.8` wakeups/s, 3 processes) ([footprint-purr.jsonl](../../bench/results/format7/footprint-purr.jsonl), [footprint-slurm-tuned.jsonl](../../bench/results/format7/footprint-slurm-tuned.jsonl), [rss-audit.md](../../bench/results/format6/rss-audit.md)). | Monolithic binary maps CLI+daemons together; reaching `< 5.0 MB` empty PSS requires further `.text` trimming or splitting CLI/daemon binaries. |
| **Simulated scheduler scaling (10k nodes)** | `ahead` | `many/1` submit **1.0 µs** (was 123.2 µs), `many/full` **1.4 µs** (was 225.4 µs), memory **14–18 MB** (was 259–468 MB), full pass `4.2–142.3 ms` ([scheduler.tsv](../../bench/results/format6/scheduler.tsv)). | Simulated scheduler only, not 10,000 physical nodes. |
| **CLI parity (differential)** | `parity` / `deliberate_diff` | Private Slurm 25.11.2 vs Purr harness ([report.json](../../tests/slurm-diff/report.json)): **64/64** (`60 exact_match`, `4 deliberate_diff`, `0 unclassified_diff`). | Expand further as new dynamic/HA RPCs land. |
| **Formal proofs, model checking & fuzzing** | `ahead` | Lean 4 `v4.37.1` (zero Mathlib): **2,880 theorems / 5,154 declarations**, standard axioms only, `lean_conformance` 53/53 + live `lean_hospitality` & `lean_reservations`; TLA+ `v1.8.0`: 65 modules / 549 cfgs (incl. `HaFailover` 4/4, `DynamicNodes` 4/4); `purr-sim`: **200,000 fault + 10,000 fuzz** seeds, 0 failures; workspace `cargo test`: **2,065 passed, 0 failed, 29 ignored** ([API_AND_VERIFICATION.md](../API_AND_VERIFICATION.md)). | `cargo-mutants` not installed (`DEFERRED_EXTERNAL`). |
| **Agent-native features, `GRACE`, `CRON_TZ`** | `ahead` | Format-7 adds configurable `ShepherdGraceFloor` (`0..=60s`, default `5s`), zero-I/O `CRON_TZ` POSIX/IANA DST-safe `scrontab`, and `fixture-v1..v6` upgrade compatibility ([format-7.md](../design/format-7.md)). Preemption/defrag cap **256**, bounded accounting plugin retries ([feature-coverage.md](../feature-coverage.md), [preemption.md](../preemption.md), [plugins.md](../plugins.md)). | Live multi-cluster remote licenses, power-save, and burst buffers remain `open_gap`. |
| **Controller HA failover** | `open_gap` (primitives landed) | `HaFailover.tla` verified (4/4); Format-7 core primitives added (`crates/store/src/ha.rs` CRC-32C envelope/quorum/truncation floor, `crates/ctld/src/ha.rs` election/witness/leases, `crates/node/src/daemon/epoch.rs` durable `LeaderFence` enforced at `Welcome`). | Wire networked WAL shipping, standby redirects, and multi-process `kill -9` failover tests. |
| **Native REST TLS & read replicas** | `open_gap` | `slurmrestd` serves v0.0.41–v0.0.46 without native TLS (`Cargo.lock` has no TLS crate) and without standalone read-replica server. | Adding a TLS dependency requires explicit approval. |
| **Ecosystem & dynamic cluster parity** | `open_gap` / `deliberate_diff` | Format-7 dynamic-node lifecycle core model landed (`crates/core/src/dynamic_nodes.rs`, `State::dynamic_nodes`, `Event::DynamicNode`, `DynamicNodes.tla` 4/4). Power-save, burst buffers, remote licenses, `sreport` wckeys, Slurm wire/`libslurm`/SPANK/X11/`sview`, and MPI dynamic spawn remain open/`deliberate_diff`. | Wire dynamic-node RPCs; see [compatibility.md](../compatibility.md#not-supported). |
| **Root VM qualification** | `ahead` (`22/22` passed, `0` failures) | `17/17` main + `5/5` optional + `vm-selftest` 0 failures on Format-6 (`purr-vmtest:latest` `7156b4ecb217`, [vm-summary.json](../../bench/results/format6/vm-summary.json)). | Re-run root VM suite after networked HA/dynamic-node RPC wiring. |
| **Multi-node clusters, IB/RDMA, MPI** | `DEFERRED_EXTERNAL` | Requires physical multi-node cluster, InfiniBand/RDMA fabric, and MPICH/Open MPI/MVAPICH2 comparison against Slurm 25.11. | Single-host test cannot qualify multi-host tail or fabric enforcement. |
| **Physical GPU, MIG, MPS, CXL** | `DEFERRED_EXTERNAL` | Requires idle dedicated NVIDIA GPU (e.g. RTX PRO 6000 / MIG-capable card) and CXL hotplug hardware; `0.1.0` RTX PRO 6000 lending data remains historical in [performance.md](../performance.md#gpus). | Not re-run on Format-6/7. |
| **ARM64, hosted CI & `cargo-mutants`** | `DEFERRED_EXTERNAL` | ARM64 `cancel_tree` 20x verification, hosted GitHub CI matrix (`green`, `macos`, `windows`, `models`, `proofs`, `root`), and `cargo-mutants` require external runners/tools. | `linux-x86_64` `cancel_tree` passed 20/20 after fixing the tunnel registration race. |

## Bottom Line

On a **single Linux x86_64 node**, Purr **Format-7** (`8.91 MB` stripped binary) is **decisively ahead
of Slurm 25.11.2** on interactive latency (`srun true` **2.38 ms vs 26.66 ms**, **11.2x**), burst
throughput (**0.330–0.490 s vs 3.708–4.548 s**, **8.3x–13.8x**), query latency (`squeue` **0.64 ms**
vs 1.27–1.31 ms), read storms (`2.54x` q/s, `18.5x` loaded `sbatch`, `91x` loaded `srun`), crash
durability (`0` lost across 8/8 Format-7 and 16/16 Format-6 trials vs Slurm losing `99/100`),
10k-job RAM/wakeups/CPU (**31.1 MB vs 84.1 MB**, **0.1 vs 127.5 wakeups/s**), code size, CLI
differential parity (**60/64 exact, 4 deliberate, 0 unclassified**), and formal verification
(**2,880 Lean theorems**, live hospitality/reservations conformance, **549 TLA+ cfgs**, **200k fault
seeds**, **2,065/2,065 workspace tests**).

Remaining items before declaring Purr ahead of Slurm across **all** axes:
1. Empty-queue PSS (`7.9 MB` vs Slurm's `7.6 MB`; `< 5.0 MB` stretch goal requires further `.text`
   reduction or splitting CLI from daemons).
2. Networked HA WAL shipping/election wiring, native REST TLS (requires TLS crate approval), read
   replicas, dynamic-node RPC wiring, power-save, burst buffers, remote licenses, and Slurm
   ABI/wire/SPANK gaps.
3. Multi-node clusters, physical IB/RDMA/MPI, physical GPU/MIG/MPS/CXL, ARM64, `cargo-mutants`, and
   hosted CI (`DEFERRED_EXTERNAL`).
