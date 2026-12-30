# Purr vs. Slurm 25.11 — Parallel Execution & Dependency Map

- **Ledger:** `.agents/drafts/purr-ahead-of-slurm.v3.draft.jsonl` (revision 4, **settled-ready concrete v3 claims (0 open tasks)**)
- **Totals:** `164` contracts (`53` organizational parents, `111` concrete claim leaves; depth 1: 8, depth 2: 31, depth 3: 91, depth 4: 34)
- **Verified `parallel` groups:** `29` (every group checked for zero `may_change`/`files` prefix overlap, zero ancestor/descendant overlap, and zero `depends_on` edges)
- **Foundation gate:** `T1` (must complete before `T2`-`T8` start)
- **Closure task:** `T8.3.3` (filtered harness-free `dev -> main` PR passes hosted CI)
- **`main` exclusion rule:** `AGENTS.md`, `CLAUDE.md`, `.agents/`, `.agent/`, `.codex/`, `.grok/`, `.muse/`, and `.claude/` must **never** enter `main`.

## Verified `parallel` token sets (same-parent disjoint groups)

| Token | Parent | Level | Tasks that can run simultaneously | Cell(s) |
| --- | --- | --- | --- | --- |
| `t1-3-gates` | `T1.3` | leaf | `T1.3.1`, `T1.3.2`, `T1.3.3` | `linux-x86_64` |
| `t1-4-1-workflows` | `T1.4.1` | leaf | `T1.4.1.1`, `T1.4.1.2`, `T1.4.1.3` | `linux-x86_64` |
| `t1-4-slices` | `T1.4` | mixed | `T1.4.1`, `T1.4.2`, `T1.4.3` | `linux-x86_64` |
| `t1-root-tracks` | `T1` | subtask | `T1.1`, `T1.2`, `T1.4` | `linux-arm64`, `linux-x86_64` |
| `t2-1-2-slices` | `T2.1.2` | leaf | `T2.1.2.1`, `T2.1.2.2` | `slurm-25-11` |
| `t2-1-3-slices` | `T2.1.3` | leaf | `T2.1.3.1`, `T2.1.3.2`, `T2.1.3.3` | `slurm-25-11` |
| `t2-1-groups` | `T2.1` | subtask | `T2.1.1`, `T2.1.2`, `T2.1.3` | `slurm-25-11` |
| `t2-1-latency-slices` | `T2.1.1` | leaf | `T2.1.1.1`, `T2.1.1.2`, `T2.1.1.3`, `T2.1.1.4` | `slurm-25-11` |
| `t2-3-inputs` | `T2.3` | leaf | `T2.3.1`, `T2.3.2` | `linux-x86_64` |
| `t3-cluster-tracks` | `T3` | subtask | `T3.1`, `T3.2`, `T3.3`, `T3.4` | `multi-node-ib`, `multi-node-linux`, `multi-node-slurm` |
| `t4-1-3-slices` | `T4.1.3` | leaf | `T4.1.3.1`, `T4.1.3.2` | `nvidia-gpu` |
| `t4-3-2-slices` | `T4.3.2` | leaf | `T4.3.2.1`, `T4.3.2.2` | `cxl-rdma` |
| `t4-5-slices` | `T4.5` | leaf | `T4.5.1`, `T4.5.2`, `T4.5.3` | `multi-node-linux` |
| `t4-hardware-labs` | `T4` | subtask | `T4.1`, `T4.2`, `T4.3`, `T4.4`, `T4.5` | `cxl-rdma`, `multi-node-ib`, `multi-node-linux`, `nvidia-gpu`, `nvidia-mig-mps` |
| `t5-2-inputs` | `T5.2` | leaf | `T5.2.1`, `T5.2.2` | `linux-x86_64` |
| `t5-tracks` | `T5` | subtask | `T5.1`, `T5.2`, `T5.3`, `T5.4` | `linux-x86_64` |
| `t6-2-lifecycle-slices` | `T6.2` | leaf | `T6.2.2`, `T6.2.3`, `T6.2.4` | `linux-x86_64` |
| `t6-3-4-slices` | `T6.3.4` | leaf | `T6.3.4.1`, `T6.3.4.2` | `linux-x86_64` |
| `t6-3-cli-slices` | `T6.3` | mixed | `T6.3.1`, `T6.3.2`, `T6.3.3`, `T6.3.4` | `linux-x86_64` |
| `t6-5-2-corpora` | `T6.5.2` | leaf | `T6.5.2.1`, `T6.5.2.2` | `slurm-25-11` |
| `t6-tracks` | `T6` | subtask | `T6.1`, `T6.2`, `T6.3`, `T6.4`, `T6.5` | `linux-x86_64`, `root-vm`, `slurm-25-11` |
| `t7-1-lean-files` | `T7.1` | leaf | `T7.1.1`, `T7.1.2` | `linux-x86_64` |
| `t7-2-tla-files` | `T7.2` | leaf | `T7.2.1`, `T7.2.2`, `T7.2.3` | `linux-x86_64` |
| `t7-3-slices` | `T7.3` | leaf | `T7.3.1`, `T7.3.2`, `T7.3.3` | `linux-x86_64` |
| `t7-tracks` | `T7` | subtask | `T7.1`, `T7.2`, `T7.3` | `linux-x86_64` |
| `t8-1-1-slices` | `T8.1.1` | leaf | `T8.1.1.1`, `T8.1.1.2` | `root-vm` |
| `t8-1-2-slices` | `T8.1.2` | leaf | `T8.1.2.1`, `T8.1.2.2` | `root-vm` |
| `t8-1-groups` | `T8.1` | subtask | `T8.1.1`, `T8.1.2` | `root-vm` |
| `t8-3-1-slices` | `T8.3.1` | leaf | `T8.3.1.1`, `T8.3.1.2`, `T8.3.1.3` | `linux-x86_64` |

## Root-level `may_change` disjointness matrix (after `T1`, before `T8`)

Derived strictly from each root's minimal union of descendant `boundaries.may_change` paths (no coarse directory over-approximation):

| Pair | Status | Overlapping paths (if any) |
| --- | --- | --- |
| `T2` vs `T3` | **DISJOINT** | none |
| `T2` vs `T4` | **DISJOINT** | none |
| `T2` vs `T5` | shared path(s) | `crates/ctld/src/reader.rs` |
| `T2` vs `T6` | **DISJOINT** | none |
| `T2` vs `T7` | **DISJOINT** | none |
| `T3` vs `T4` | **DISJOINT** | none |
| `T3` vs `T5` | **DISJOINT** | none |
| `T3` vs `T6` | shared path(s) | `docs/mpi.md` |
| `T3` vs `T7` | **DISJOINT** | none |
| `T4` vs `T5` | **DISJOINT** | none |
| `T4` vs `T6` | shared path(s) | `docs/preemption.md` |
| `T4` vs `T7` | **DISJOINT** | none |
| `T5` vs `T6` | **DISJOINT** | none |
| `T5` vs `T7` | **DISJOINT** | none |
| `T6` vs `T7` | **DISJOINT** | none |

## Macro Wave Diagram

```mermaid
flowchart TD
  T1_1["T1.1 Fix ARM cancel_tree"] --> T1_3["T1.3 Full dev CI + sim + hosted"]
  T1_2["T1.2 Fix batch freeze race"] --> T1_3
  T1_4["T1.4 dev CI + no-harness main gate"] --> T1_3
  T1_3 --> T2["T2 Format-6 vs Slurm single-node"]
  T1_3 --> T3["T3 Multi-node cluster, MPI, agents, upgrades"]
  T1_3 --> T4["T4 Physical GPU, MIG/MPS/scrub, CXL/IB, soak"]
  T1_3 --> T5["T5 HA, REST TLS/gRPC, read replicas, cancel SLO"]
  T1_3 --> T6["T6 Plugins/SPANK, lifecycle, CLI, OCI, diff"]
  T1_3 --> T7["T7 Lean proofs, TLA+ models, nightly fuzz/mutants"]
  T5 --> T8_1["T8.1 Full 22-suite root VM qualification"]
  T6 --> T8_1
  T2 --> T8_2["T8.2 Comparative proof dossier"]
  T3 --> T8_2
  T4 --> T8_2
  T5 --> T8_2
  T6 --> T8_2
  T7 --> T8_2
  T8_1 --> T8_2
  T8_2 --> T8_3["T8.3 Filtered harness-free dev->main PR"]
```

## Ready Waves & Cross-Root Parallel Lanes

- **Wave 0 (immediate, disjoint):** `T1.1.1` (ARM `cancel_tree` diagnosis), `T1.2.1` (`batch.rs` freeze diagnosis), and `T1.4` (`T1.4.1.1`, `T1.4.1.2`, `T1.4.1.3`, `T1.4.2.1`, and `T1.4.3` all simultaneously; then `T1.4.2.2`).
- **Wave 1 (after `T1.1`, `T1.2`, `T1.4`):** `T1.3.1` (`just ci`), `T1.3.2` (guardrails + self-tests), and `T1.3.3` (200k fault + 10k fuzz sweep) in parallel, then `T1.3.4` (hosted CI + `origin/main` harness-free check).
- **Wave 2+ (after `T1` closes):** run disjoint lanes concurrently by host capability:

| Lane | Host / Cell | Tasks | Primary Owned Paths |
| --- | --- | --- | --- |
| A. Single-node Format-6 latency | `slurm-25-11` | `T2.1.1.1`-`T2.1.1.4` | `bench/results/format6/{srun_true,sbatch_submit,deep_queue,backfill_latency}.tsv` |
| B. Single-node burst & storm | `slurm-25-11` | `T2.1.2.1`, `T2.1.2.2` | `bench/results/format6/{burst,storm}.tsv` |
| C. Crash, footprint & metadata | `slurm-25-11` | `T2.1.3.1`-`T2.1.3.3` | `bench/results/format6/{crash.tsv,footprint.tsv,metadata.json}` |
| D. Query-storm tails | `linux-x86_64` | `T2.2.1` -> `T2.2.2` -> `T2.2.3` | `crates/ctld/tests/query_storm.rs`, `crates/ctld/src/reader.rs` |
| E. Scaling & LOC counts | `linux-x86_64` | `T2.3.1`, `T2.3.2` | `bench/results/format6/{scheduler,size,checks}.tsv` |
| F. Physical multi-node cluster | `multi-node-slurm` | `T3.1.1` -> `T3.1.3` | `bench/cluster/multinode/`, `bench/results/cluster/multinode*.{tsv,json}` |
| G. Physical IB/RDMA MPI | `multi-node-ib` | `T3.2.1` -> `T3.2.3` | `tests/mpi/`, `bench/results/cluster/mpi*.tsv`, `docs/mpi.md` |
| H. 1,000+ Agent storm | `multi-node-linux` | `T3.3.1` -> `T3.3.2` | `bench/cluster/agents/`, `bench/results/cluster/agents.tsv` |
| I. Live upgrade drill | `multi-node-linux` | `T3.4.1` -> `T3.4.2` | `crates/purr/tests/cluster/upgrades.rs`, `upgrade-drill.json` |
| J. Physical NVIDIA lending/pairing/warm | `nvidia-gpu` | `T4.1.1` -> `T4.1.2` -> `T4.1.3.1`, `T4.1.3.2` | `tests/gpu/`, `service_lending.rs`, `bench/results/hw/gpu*.{json,tsv}` |
| K. Physical MIG/MPS/scrub | `nvidia-mig-mps` | `T4.2.1` -> `T4.2.3` | `equipment/mig.rs`, `mps_broker/`, `gpu_scrub/` |
| L. Physical CXL/locality/rails/power | `cxl-rdma` | `T4.3.1` -> `T4.3.2.1`, `T4.3.2.2` -> `T4.3.3` | `equipment/cxl/`, `docs/hardware-profiles.md`, `docs/placement.md` |
| M. Physical IB PKeys + revocation | `multi-node-ib` | `T4.4.1` -> `T4.4.2` | `tenant_fabric.rs`, `tenant.rs`, `docs/tenant-isolation.md` |
| N. Physical soak/defrag/images | `multi-node-linux` | `T4.5.1`, `T4.5.2`, `T4.5.3` | `docs/{soak,preemption,image-staging}.md`, `bench/results/hw/` |
| O. HA consensus/failover | `linux-x86_64` | `T5.1.1` -> `T5.1.4` | `.agents/adr/0001-*`, `store/src/{writer,journal,ha}.rs`, `ctld/src/ha.rs` |
| P. REST TLS + gRPC ADR | `linux-x86_64` | `T5.2.1`, `T5.2.2` -> `T5.2.3` | `.agents/adr/0002-*`, `crates/cli/src/rest/`, `crates/net/src/http/` |
| Q. Read replicas | `linux-x86_64` | `T5.3.1` -> `T5.3.2` | `ctld/src/{reader,replica}.rs`, `store/src/snapshot.rs` |
| R. Urgent-lane cancel SLO | `linux-x86_64` | `T5.4.1` -> `T5.4.2` | `shepherd/end.rs`, `conf/src/settings.rs`, `race_cancel_slo.rs` |
| S. Plugins/SPANK ADR | `linux-x86_64` | `T6.1.1` -> `T6.1.3` | `.agents/adr/0003-*`, `crates/plugin/src/`, `policy/src/`, `ctld/src/plugins*` |
| T. Dynamic/power/BB/remote-lic | `linux-x86_64` | `T6.2.1.1` -> `T6.2.1.2` -> `T6.2.2`, `T6.2.3`, `T6.2.4` | `machine/{nodes,power,burst_buffer}.rs`, `server/nodes.rs`, `sched/license.rs`, `sites*` |
| U. CLI/sreport/scron/preempt/MPI/ADR | `linux-x86_64` | `T6.3.1`, `T6.3.2`, `T6.3.3`, `T6.3.4.1`, `T6.3.4.2` | `sreport.rs`, `scrontab.rs`/`scron.rs`, `preemption.rs`, `mpi.rs`, `.agents/adr/0004-*` |
| V. OCI exact debug + VM | `linux-x86_64` -> `root-vm` | `T6.4.1` -> `T6.4.2` | `crates/node/src/oci/`, `step.rs`, `tests/vm/oci.sh` |
| W. Slurm 25.11 diff harness | `slurm-25-11` | `T6.5.1` -> `T6.5.2.1`, `T6.5.2.2` -> `T6.5.2.3` | `tests/slurm-diff/` |
| X. Lean proofs | `linux-x86_64` | `T7.1.1`, `T7.1.2` -> `T7.1.3` | `proof/PurrProofs/`, `proof/Conform/`, `lean_conformance.rs` |
| Y. TLA+ specs & tracegen | `linux-x86_64` | `T7.2.1`, `T7.2.2`, `T7.2.3` -> `T7.2.4` | `proof/tla/` |
| Z. Nightly fuzz & mutants | `linux-x86_64` | `T7.3.1`, `T7.3.2`, `T7.3.3` | `nightly-assurance.yml`, `sched/tests`, `acct`, `scripts/` |

Note: Minor doc overlaps exist where `T6.3.3` updates `docs/preemption.md` (`T4.5.2`), `T6.3.4.1` updates `docs/mpi.md` (`T3.2.3`), and `T5.3.1` reads/writes `crates/ctld/src/reader.rs` (`T2.2.3`) — serialize only those file edits, not the whole tracks. Queue all builds, tests, sims, proofs, and benchmarks through `lease run`.
