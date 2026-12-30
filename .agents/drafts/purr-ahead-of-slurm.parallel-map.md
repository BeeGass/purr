# Purr vs. Slurm 25.11 — Parallel Execution & Dependency Map (Revision 8)

- **Ledger:** `.agents/drafts/purr-ahead-of-slurm.v3.draft.jsonl` (revision 8, **0 open tasks**)
- **Totals:** `235` contracts (`76` organizational parents, `159` concrete claim leaves; depth 1: 11, depth 2: 42, depth 3: 110, depth 4: 68, depth 5: 4)
- **Verified `parallel` groups:** `43` (zero `may_change`/`files` prefix overlap, zero ancestor/descendant overlap, zero `depends_on` edges)
- **Root disjointness:** `30/36` pairs strictly disjoint
- **Foundation gates:** `T1` (repo baseline) and `T10` (Format-7 evolution, landed on `dev` at `55a1915`)
- **Closure task:** `T8.3.3` (filtered harness-free `dev -> main` PR passes hosted CI)
- **`main` exclusion rule:** `AGENTS.md`, `CLAUDE.md`, `.agents/`, `.agent/`, `.codex/`, `.grok/`, `.muse/`, and `.claude/` must **never** enter `main`.

## Verified `parallel` token sets

| Token | Parent | Level | Tasks that can run simultaneously | Cell(s) |
| --- | --- | --- | --- | --- |
| `t1-3-gates` | `T1.3` | leaf | `T1.3.1`, `T1.3.2`, `T1.3.3` | `linux-x86_64` |
| `t1-4-1-workflows` | `T1.4.1` | leaf | `T1.4.1.1`, `T1.4.1.2`, `T1.4.1.3` | `linux-x86_64` |
| `t1-4-slices` | `T1.4` | mixed | `T1.4.1`, `T1.4.2`, `T1.4.3` | `linux-x86_64` |
| `t1-root-tracks` | `T1` | parent | `T1.1`, `T1.2`, `T1.4` | `linux-arm64`, `linux-x86_64` |
| `t11-2-slices` | `T11.2` | leaf | `T11.2.1`, `T11.2.2` | `root-vm` |
| `t11-4-slices` | `T11.4` | leaf | `T11.4.1`, `T11.4.2` | `linux-x86_64` |
| `t11-5-slices` | `T11.5` | leaf | `T11.5.1`, `T11.5.2` | `slurm-25-11` |
| `t11-tracks` | `T11` | parent | `T11.1`, `T11.2`, `T11.3`, `T11.4`, `T11.5` | `linux-x86_64`, `root-vm`, `slurm-25-11` |
| `t2-1-2-slices` | `T2.1.2` | leaf | `T2.1.2.1`, `T2.1.2.2` | `slurm-25-11` |
| `t2-1-3-slices` | `T2.1.3` | leaf | `T2.1.3.1`, `T2.1.3.2`, `T2.1.3.3` | `slurm-25-11` |
| `t2-1-groups` | `T2.1` | parent | `T2.1.1`, `T2.1.2`, `T2.1.3` | `slurm-25-11` |
| `t2-1-latency-slices` | `T2.1.1` | leaf | `T2.1.1.1`, `T2.1.1.2`, `T2.1.1.3`, `T2.1.1.4` | `slurm-25-11` |
| `t2-3-inputs` | `T2.3` | leaf | `T2.3.1`, `T2.3.2` | `linux-x86_64` |
| `t3-cluster-tracks` | `T3` | parent | `T3.1`, `T3.2`, `T3.3`, `T3.4` | `multi-node-ib`, `multi-node-linux`, `multi-node-slurm` |
| `t4-1-3-slices` | `T4.1.3` | leaf | `T4.1.3.1`, `T4.1.3.2` | `nvidia-gpu` |
| `t4-3-2-slices` | `T4.3.2` | leaf | `T4.3.2.1`, `T4.3.2.2` | `cxl-rdma` |
| `t4-5-slices` | `T4.5` | leaf | `T4.5.1`, `T4.5.2`, `T4.5.3` | `multi-node-linux` |
| `t4-hardware-labs` | `T4` | parent | `T4.1`, `T4.2`, `T4.3`, `T4.4`, `T4.5` | `cxl-rdma`, `multi-node-ib`, `multi-node-linux`, `nvidia-gpu`, `nvidia-mig-mps` |
| `t5-1-2-slices` | `T5.1.2` | leaf | `T5.1.2.1`, `T5.1.2.2`, `T5.1.2.3`, `T5.1.2.4` | `linux-x86_64` |
| `t5-1-3-slices` | `T5.1.3` | leaf | `T5.1.3.1`, `T5.1.3.2`, `T5.1.3.3`, `T5.1.3.4`, `T5.1.3.5` | `linux-x86_64` |
| `t5-1-4-slices` | `T5.1.4` | leaf | `T5.1.4.1`, `T5.1.4.2`, `T5.1.4.3` | `linux-x86_64` |
| `t5-2-inputs` | `T5.2` | mixed | `T5.2.1`, `T5.2.2` | `linux-x86_64` |
| `t5-3-2-slices` | `T5.3.2` | leaf | `T5.3.2.1`, `T5.3.2.2` | `linux-x86_64` |
| `t5-tracks` | `T5` | parent | `T5.1`, `T5.2`, `T5.3`, `T5.4` | `linux-x86_64`, `slurm-25-11` |
| `t6-2-lifecycle-slices` | `T6.2` | parent | `T6.2.2`, `T6.2.3`, `T6.2.4` | `linux-x86_64` |
| `t6-3-4-slices` | `T6.3.4` | leaf | `T6.3.4.1`, `T6.3.4.2` | `linux-x86_64` |
| `t6-3-cli-slices` | `T6.3` | mixed | `T6.3.1`, `T6.3.2`, `T6.3.3`, `T6.3.4` | `linux-x86_64` |
| `t6-5-2-corpora` | `T6.5.2` | leaf | `T6.5.2.1`, `T6.5.2.2` | `slurm-25-11` |
| `t6-tracks` | `T6` | parent | `T6.1`, `T6.2`, `T6.3`, `T6.4`, `T6.5` | `linux-x86_64`, `root-vm`, `slurm-25-11` |
| `t7-1-3-slices` | `T7.1.3` | leaf | `T7.1.3.1`, `T7.1.3.2` | `linux-x86_64` |
| `t7-1-lean-files` | `T7.1` | leaf | `T7.1.1`, `T7.1.2` | `linux-x86_64` |
| `t7-2-tla-files` | `T7.2` | leaf | `T7.2.1`, `T7.2.2`, `T7.2.3` | `linux-x86_64` |
| `t7-3-slices` | `T7.3` | leaf | `T7.3.1`, `T7.3.2`, `T7.3.3` | `linux-x86_64` |
| `t7-tracks` | `T7` | parent | `T7.1`, `T7.2`, `T7.3` | `linux-x86_64` |
| `t8-1-1-slices` | `T8.1.1` | leaf | `T8.1.1.1`, `T8.1.1.2` | `root-vm` |
| `t8-1-2-slices` | `T8.1.2` | leaf | `T8.1.2.1`, `T8.1.2.2` | `root-vm` |
| `t8-1-groups` | `T8.1` | parent | `T8.1.1`, `T8.1.2` | `root-vm` |
| `t8-3-1-slices` | `T8.3.1` | leaf | `T8.3.1.1`, `T8.3.1.2`, `T8.3.1.3` | `linux-x86_64` |
| `t9-1-slices` | `T9.1` | leaf | `T9.1.1`, `T9.1.2` | `linux-x86_64`, `slurm-25-11` |
| `t9-2-1-2-slices` | `T9.2.1.2` | leaf | `T9.2.1.2.1`, `T9.2.1.2.2`, `T9.2.1.2.3` | `linux-x86_64` |
| `t9-2-tracks` | `T9.2` | parent | `T9.2.1`, `T9.2.2` | `linux-x86_64`, `slurm-25-11` |
| `t9-3-slices` | `T9.3` | leaf | `T9.3.1`, `T9.3.2`, `T9.3.3` | `linux-x86_64` |
| `t9-opt-tracks` | `T9` | parent | `T9.2`, `T9.3` | `linux-x86_64`, `slurm-25-11` |

## Root-level `may_change` disjointness matrix (after `T1`, before `T8`)

| Pair | Status | Overlapping paths (if any) |
| --- | --- | --- |
| `T2` vs `T3` | **DISJOINT** | none |
| `T2` vs `T4` | **DISJOINT** | none |
| `T2` vs `T5` | shared path(s) | `crates/ctld/src/reader.rs` |
| `T2` vs `T6` | **DISJOINT** | none |
| `T2` vs `T7` | **DISJOINT** | none |
| `T2` vs `T9` | **DISJOINT** | none |
| `T2` vs `T10` | **DISJOINT** | none |
| `T2` vs `T11` | **DISJOINT** | none |
| `T3` vs `T4` | **DISJOINT** | none |
| `T3` vs `T5` | **DISJOINT** | none |
| `T3` vs `T6` | shared path(s) | `docs/mpi.md` |
| `T3` vs `T7` | **DISJOINT** | none |
| `T3` vs `T9` | **DISJOINT** | none |
| `T3` vs `T10` | **DISJOINT** | none |
| `T3` vs `T11` | **DISJOINT** | none |
| `T4` vs `T5` | **DISJOINT** | none |
| `T4` vs `T6` | shared path(s) | `docs/preemption.md` |
| `T4` vs `T7` | **DISJOINT** | none |
| `T4` vs `T9` | **DISJOINT** | none |
| `T4` vs `T10` | **DISJOINT** | none |
| `T4` vs `T11` | **DISJOINT** | none |
| `T5` vs `T6` | **DISJOINT** | none |
| `T5` vs `T7` | **DISJOINT** | none |
| `T5` vs `T9` | shared path(s) | `Cargo.toml`, `crates/store/src/writer.rs` |
| `T5` vs `T10` | **DISJOINT** | none |
| `T5` vs `T11` | **DISJOINT** | none |
| `T6` vs `T7` | **DISJOINT** | none |
| `T6` vs `T9` | shared path(s) | `crates/store/src/format.rs` |
| `T6` vs `T10` | **DISJOINT** | none |
| `T6` vs `T11` | **DISJOINT** | none |
| `T7` vs `T9` | **DISJOINT** | none |
| `T7` vs `T10` | **DISJOINT** | none |
| `T7` vs `T11` | shared path(s) | `crates/core/src/acct` |
| `T9` vs `T10` | **DISJOINT** | none |
| `T9` vs `T11` | **DISJOINT** | none |
| `T10` vs `T11` | **DISJOINT** | none |
