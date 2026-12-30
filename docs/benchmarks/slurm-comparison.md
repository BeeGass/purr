# Purr Format-6 vs Slurm 25.11.2 Comparison Scorecard

This scorecard summarizes verified evidence on branch `dev` (Format-6, base `0008cef`,
release `purr` SHA-256 `b70c0caf0e591c4f1efa763f7d704217e7bbb2ac321a8d9d49ebdfeab3f57798`,
`rustc 1.101.0`, Lean `v4.37.1`, TLA+ `v1.8.0`) compared against private rootless
`slurm-wlm 25.11.2` on a single 32-thread host (`Manifold`, Linux `7.0.0-48-generic`).

Verdict meanings:
- **`ahead`**: Verified quantitative or architectural advantage on the stated workload/scope.
- **`parity`**: Verified equivalent behavior on the stated workload/scope.
- **`deliberate_diff`**: Intentional divergence with documented rationale in [compatibility.md](../compatibility.md).
- **`open_gap`**: Missing or regressed capability requiring code or optimization before claiming parity/lead.
- **`DEFERRED_EXTERNAL`**: Requires hardware, multi-host clusters, external tooling, or hosted CI absent from this single-host run.

## Axis-by-Axis Scorecard

| Axis | Verdict | Evidence & Key Numbers | Limits / Next Action |
|---|---|---|---|
| **Single-node submit & query latency** | `ahead` | `sbatch` held **0.78–0.85 ms** vs 1.45–1.53 ms; `squeue -j` **0.63–0.67 ms** vs 1.27–1.68 ms; `srun true` **5.05–5.25 ms** vs 25.10–25.27 ms tuned / 14.81–15.21 ms default; backfill behind blocked job **15.4 ms** vs 398–664 ms tuned / 9.7–16.2 s default ([commands.tsv](../../bench/results/format6/commands.tsv)). | `srun true` rose from 1.9 ms in `0.1.0` under host load (`8.8–18.3`); re-measure on an idle pinned machine. |
| **Burst & read-storm throughput** | `ahead` | 1,000-job burst: **505–529 jobs/s** vs 318–431 tuned / 5.6–6.1 default ([burst.tsv](../../bench/results/format6/burst.tsv)); 16×5,000-job storm: **1,243 vs 489 q/s** (2.54x), `storm_sbatch` **1.55 vs 28.73 ms** (18.5x), `storm_srun` **11.05 vs 1,005.79 ms** (91x) ([queries.tsv](../../bench/results/format6/queries.tsv)). | Single-round storm on loaded host; `burst` slowed vs `0.1.0` (1.89–1.98 s vs 0.32–0.42 s). |
| **Concurrent array `query_storm` tail** | `ahead` | 50,000 64-task array queries in **855–865 ms** (98.3–98.5% direct cache hit rate), loaded dispatch max **1.41–3.69 ms**, scheduler pass **3 µs p50 / 5 µs max** ([query-storm-analysis.md](../../bench/results/format6/query-storm-analysis.md)). | Single 64-probe sequence; multi-round pinned tail bound remains future work. |
| **Crash durability (`kill -9`)** | `ahead` | **0 lost jobs / 0 ID reuse across all 16 trials** (burst 100, single 1, paced 120, wait6s 100) vs Slurm losing **99/100** burst, **13–17/120** paced, and reusing job IDs ([crash.tsv](../../bench/results/format6/crash.tsv)). | Single-host durability only; multi-host HA failover is separate (`open_gap`). |
| **Footprint & code size** | `mixed` (`ahead` at 10k & wakeups, `open_gap` empty RSS/binary) | 10k queue: **34.0–34.3 vs 83.5–84.3 MB** (2.45x less), **0.1 vs 129–239 wakeups/s**, **0.00% vs 3.27–3.60% CPU**, **1 vs 5 daemons**, **142,484 vs 521,727 LOC**. Empty queue RSS: **9.3–9.6 MB** vs Slurm 7.5–7.7 MB (`0.1.0`: 2.4 MB); release binary **16.3 MB** (`0.1.0`: 5.9 MB) ([footprint.tsv](../../bench/results/format6/footprint.tsv), [size.tsv](../../bench/results/format6/size.tsv)). | Profile idle RSS and binary size growth since `0.1.0`. |
| **Simulated scheduler scaling (10k nodes)** | `ahead` | `many/1` submit **1.0 µs** (was 123.2 µs), `many/full` **1.4 µs** (was 225.4 µs), memory **14–18 MB** (was 259–468 MB), full pass `4.2–142.3 ms` ([scheduler.tsv](../../bench/results/format6/scheduler.tsv)). | Simulated scheduler only, not 10,000 physical nodes. |
| **CLI parity (differential)** | `parity` / `deliberate_diff` | Private Slurm 25.11.2 vs Purr harness ([report.json](../../tests/slurm-diff/report.json)): **16/16** (`12 exact_match`, `4 deliberate_diff`, `0 unclassified_diff`). | Expand corpus beyond 16 baseline commands over time. |
| **Formal proofs, model checking & fuzzing** | `ahead` | Lean 4 `v4.37.1` (zero Mathlib): **2,880 theorems / 5,153 declarations**, standard axioms only, `lean_conformance` 53/53; TLA+ `v1.8.0`: 65 modules / 549 cfgs (incl. `HaFailover` 4/4, `DynamicNodes` 4/4); `purr-sim`: **200,000 fault + 10,000 fuzz** seeds, 0 failures; strict guardrails 40/40 non-vacuous ([API_AND_VERIFICATION.md](../API_AND_VERIFICATION.md)). | `Hospitality.lean` and `Reservations.lean` are not yet in `Conform/Main.lean`; `cargo-mutants` not installed (`DEFERRED_EXTERNAL`). |
| **Agent-native features & preemption** | `ahead` | Scopes, `--key` idempotency, `--bundle`, `--race-group`, outcome dependencies, verified artifacts, `purr why`/`fit`/`undo`/`stacks`, CPU-only `SUSPEND`/`GANG`, preemption/defrag cap raised **64 -> 256**, bounded single-retry accounting plugin counters ([feature-coverage.md](../feature-coverage.md), [preemption.md](../preemption.md), [plugins.md](../plugins.md)). | Configurable shepherd `GRACE` floor below 5s requires a Format-7 `NodeParams` field. |
| **Controller HA failover** | `open_gap` | `HaFailover.tla` verified (4/4); active/standby WAL shipping and `ctld` election code not yet implemented. | ADR drafted internally; implement after Format-6 baseline settles. |
| **Native REST TLS & read replicas** | `open_gap` | `slurmrestd` serves v0.0.41–v0.0.46 without native TLS (`Cargo.lock` has no TLS crate) and without standalone read-replica server. | Adding a TLS dependency requires explicit approval. |
| **Ecosystem & dynamic cluster parity** | `open_gap` / `deliberate_diff` | Dynamic nodes (`DynamicNodes.tla` 4/4), power-save suspend/resume, burst buffers, multi-cluster remote licenses, timezone-aware `scrontab`, `sreport` wckeys, Slurm wire/`libslurm`/SPANK/X11/`sview`, and MPI dynamic spawn (explicit fail-closed refusals documented in [mpi.md](../mpi.md)). | See [compatibility.md](../compatibility.md#not-supported). |
| **Root VM qualification** | `ahead` (`22/22` passed, `0` failures) | `17/17` main (`node.sh` 177/177, `system.sh` 47/47, `ssh.sh` 20/20, `service.sh` 19/19, `hosts.sh` 34/34, `pool`, `usage`, `rank-shell`, `nic-affinity`, `hybrid`, `cxl`, `tenant-fabric`, `delegated`, `reboot`, `gpu-cleanup`, `mig-layout`, `mail`) + `5/5` optional (`run-oci`, `run-gpu-mode` 9/9, `run-sockets`, `run-specialization`, `run-policy` 1+4) + `vm-selftest` 0 failures ([vm-summary.json](../../bench/results/format6/vm-summary.json)). | Rebuilt `purr-vmtest:latest` (`7156b4ecb217`) closed `ssh.sh`, `hosts.sh`, `run-sockets.sh`, and `run-policy.sh`. |
| **Multi-node clusters, IB/RDMA, MPI** | `DEFERRED_EXTERNAL` | Requires physical multi-node cluster, InfiniBand/RDMA fabric, and MPICH/Open MPI/MVAPICH2 comparison against Slurm 25.11. | Single-host test cannot qualify multi-host tail or fabric enforcement. |
| **Physical GPU, MIG, MPS, CXL** | `DEFERRED_EXTERNAL` | Requires idle dedicated NVIDIA GPU (e.g. RTX PRO 6000 / MIG-capable card) and CXL hotplug hardware; `0.1.0` RTX PRO 6000 lending data remains historical in [performance.md](../performance.md#gpus). | Not re-run on Format-6. |
| **ARM64, hosted CI & `cargo-mutants`** | `DEFERRED_EXTERNAL` | ARM64 `cancel_tree` 20x verification, hosted GitHub CI matrix (`green`, `macos`, `windows`, `models`, `proofs`, `root`), and `cargo-mutants` require external runners/tools. | `linux-x86_64` `cancel_tree` passed 20/20 after fixing the tunnel registration race. |

## Bottom Line

On a **single Linux x86_64 node**, Purr Format-6 is already **measurably ahead of Slurm 25.11.2**
on admission/query/backfill latency, read-storm concurrency (`2.54x` query throughput, `18.5x`
loaded `sbatch`, `91x` loaded `srun`), 1,000-job burst throughput, crash durability (`0` lost vs
`99/100`), 10k-job memory/wakeups/CPU, daemon simplicity (`1` vs `5`), code size (`3.7x` smaller),
and formal verification depth (`2,880` Lean theorems, `549` TLA+ configs, `200k` fault histories).

Purr **cannot yet be declared strictly ahead of Slurm across all axes** because:
1. Empty-queue RSS (`9.3–9.6 MB` vs `7.5–7.7 MB`), binary size (`16.3 MB`), and `srun true`/`burst`
   deltas vs `0.1.0` need profiling on an idle pinned host.
2. Controller HA failover code, native REST TLS, read replicas, dynamic nodes/power-save/burst
   buffers/remote licenses, and Slurm ABI/wire/SPANK gaps remain open.
3. Multi-node clusters, physical IB/RDMA/MPI, physical GPU/MIG/MPS/CXL, ARM64, and hosted CI remain
   externally gated (`DEFERRED_EXTERNAL`).
