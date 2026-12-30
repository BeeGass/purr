# Purr vs. Slurm 25.11 — Parallel Execution & Dependency Map (Revision 12)

- **Ledger:** `.agents/drafts/purr-ahead-of-slurm.v3.draft.jsonl` (revision 12, **0 open tasks**)
- **Totals:** `391` contracts (`131` organizational parents, `260` concrete claim leaves; depth 1: 20, depth 2: 76, depth 3: 189, depth 4: 102, depth 5: 4)
- **Verified `parallel` groups:** `77` (zero `may_change`/`files` prefix overlap, zero ancestor/descendant overlap, zero `depends_on` edges)
- **Root disjointness:** `120/153` pairs strictly disjoint
- **Foundation gates:** `T1` (repo baseline) and `T10` (Format-7 evolution)
- **Unconditional end-to-end dominance roots (`T16`–`T20`):**
  - `T16`: Live production `purr-daemon` HA/ReadReplica boot & transparent CLI `Controller::connect` failover, end-to-end `srun --x11` step-protocol multiplexing, live `plugstack.conf` 5-phase SPANK hooks in CLI & shepherd, WAL-durable `EcosystemCoordinator` (`--wckey`, `--bb`/`--bbf`, `PowerSave`, `RemoteLicenses`), and up-front pre-zeroed `FS_NOCOW_FL` WAL segments optimizing `qd=1` NVMe commits.
  - `T17`: Standard Slurm `HetJob` (`:` & `#SBATCH hetjob`) syntax + live `NumNodes` job resize, clean-room `libpmi.so` & `libpmi2.so` C shared-library shim, pure-safe-Rust LZ4 `sbcast --compress` & K-ary `--treewidth` fan-out, enterprise TLS 1.3 (`AES-256-GCM`, `RSA-PSS`, mTLS) + YAML + `slurmdb` write routes on `purr rest`, `CoreCnt`/`Accounts`/`--reservation=a,b` reservations, live `scontrol update PartitionName=...` overrides, `PriorityWeightTRES` licenses, and real RAPL/NVML `ConsumedEnergy` accounting.
  - `T18`: Physical `NVIDIA RTX PRO 6000 Blackwell (96 GiB)` GPU qualification & head-to-head Slurm `25.11.2` benchmark, 3-distro (`debian:12`, `ubuntu:26.04`, `rockylinux:9`) real 4-node Docker MPI (`Open MPI` PMIx, `MPICH` PMI-2, `MVAPICH2`, `libpmi.so`) + head-to-head MPI startup benchmark, and `64`-node live multi-daemon Noise-TCP cluster + CLI HA failover benchmark vs `64`-node Slurm `25.11.2`.
  - `T19`: Lean 4 `v4.37.1` deductive proofs (`4,450+` theorems), TLA+ `v1.8.0` model checking (`74` modules, `600/600` checks), and live Stage-1 Rust conformance across every `T16`–`T17` subsystem.
  - `T20`: `175+` Slurm `25.11.2` differential CLI cases (`0` unclassified diffs), `22/22` Format-7 root VM re-qualification, full workspace regression gate, and updated public comparison scorecards.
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
| `t12-1-4-slices` | `T12.1.4` | leaf | `T12.1.4.1`, `T12.1.4.2` | `linux-x86_64`, `slurm-25-11` |
| `t12-1-ctld-cli` | `T12.1` | parent | `T12.1.2`, `T12.1.3` | `linux-x86_64` |
| `t12-tracks` | `T12` | parent | `T12.1`, `T12.2`, `T12.3` | `linux-x86_64`, `slurm-25-11` |
| `t13-1-1-slices` | `T13.1.1` | leaf | `T13.1.1.1`, `T13.1.1.2` | `linux-x86_64` |
| `t13-1-2-slices` | `T13.1.2` | leaf | `T13.1.2.1`, `T13.1.2.2` | `linux-x86_64` |
| `t13-1-3-slices` | `T13.1.3` | leaf | `T13.1.3.1`, `T13.1.3.2` | `linux-x86_64`, `slurm-25-11` |
| `t13-2-1-slices` | `T13.2.1` | leaf | `T13.2.1.1`, `T13.2.1.2` | `linux-x86_64` |
| `t13-2-2-slices` | `T13.2.2` | leaf | `T13.2.2.1`, `T13.2.2.2` | `linux-x86_64` |
| `t13-tracks` | `T13` | parent | `T13.1`, `T13.2`, `T13.3` | `linux-x86_64`, `slurm-25-11` |
| `t14-1-slices` | `T14.1` | leaf | `T14.1.1`, `T14.1.2` | `linux-x86_64` |
| `t14-3-slices` | `T14.3` | leaf | `T14.3.1`, `T14.3.2` | `linux-x86_64` |
| `t14-tracks` | `T14` | parent | `T14.1`, `T14.2`, `T14.3`, `T14.4` | `linux-x86_64` |
| `t15-1-1-lean` | `T15.1.1` | leaf | `T15.1.1.1`, `T15.1.1.2`, `T15.1.1.3` | `linux-x86_64` |
| `t15-1-2-tla` | `T15.1.2` | leaf | `T15.1.2.1`, `T15.1.2.2`, `T15.1.2.3` | `linux-x86_64` |
| `t15-1-tracks` | `T15.1` | mixed | `T15.1.1`, `T15.1.2`, `T15.1.3` | `linux-x86_64` |
| `t15-2-slices` | `T15.2` | leaf | `T15.2.1`, `T15.2.2` | `root-vm` |
| `t15-3-slices` | `T15.3` | leaf | `T15.3.1`, `T15.3.2` | `slurm-25-11` |
| `t15-tracks` | `T15` | parent | `T15.1`, `T15.2`, `T15.3` | `linux-x86_64`, `root-vm`, `slurm-25-11` |
| `t16-1-ha-slices` | `T16.1` | leaf | `T16.1.1`, `T16.1.2` | `linux-x86_64` |
| `t16-2-mux-slices` | `T16.2` | leaf | `T16.2.2`, `T16.2.3` | `linux-x86_64` |
| `t16-3-spank-slices` | `T16.3` | leaf | `T16.3.1`, `T16.3.2` | `linux-x86_64` |
| `t16-4-2-slices` | `T16.4.2` | leaf | `T16.4.2.1`, `T16.4.2.2` | `linux-x86_64` |
| `t16-tracks` | `T16` | parent | `T16.1`, `T16.2`, `T16.3`, `T16.4`, `T16.5` | `linux-x86_64`, `slurm-25-11` |
| `t17-1-slices` | `T17.1` | leaf | `T17.1.1`, `T17.1.2` | `linux-x86_64` |
| `t17-4-slices` | `T17.4` | leaf | `T17.4.1`, `T17.4.2` | `linux-x86_64` |
| `t17-5-slices` | `T17.5` | leaf | `T17.5.1`, `T17.5.2`, `T17.5.3` | `linux-x86_64` |
| `t17-tracks` | `T17` | parent | `T17.1`, `T17.2`, `T17.3`, `T17.4` | `linux-x86_64` |
| `t18-2-mpi-slices` | `T18.2` | leaf | `T18.2.1`, `T18.2.2` | `linux-x86_64`, `slurm-25-11` |
| `t18-tracks` | `T18` | parent | `T18.1`, `T18.2`, `T18.3` | `linux-x86_64`, `nvidia-gpu`, `slurm-25-11` |
| `t19-1-lean` | `T19.1` | leaf | `T19.1.1`, `T19.1.2`, `T19.1.3` | `linux-x86_64` |
| `t19-2-tla` | `T19.2` | leaf | `T19.2.1`, `T19.2.2`, `T19.2.3` | `linux-x86_64` |
| `t19-tracks` | `T19` | parent | `T19.1`, `T19.2`, `T19.3` | `linux-x86_64` |
| `t2-1-2-slices` | `T2.1.2` | leaf | `T2.1.2.1`, `T2.1.2.2` | `slurm-25-11` |
| `t2-1-3-slices` | `T2.1.3` | leaf | `T2.1.3.1`, `T2.1.3.2`, `T2.1.3.3` | `slurm-25-11` |
| `t2-1-groups` | `T2.1` | parent | `T2.1.1`, `T2.1.2`, `T2.1.3` | `slurm-25-11` |
| `t2-1-latency-slices` | `T2.1.1` | leaf | `T2.1.1.1`, `T2.1.1.2`, `T2.1.1.3`, `T2.1.1.4` | `slurm-25-11` |
| `t2-3-inputs` | `T2.3` | leaf | `T2.3.1`, `T2.3.2` | `linux-x86_64` |
| `t20-2-vm-slices` | `T20.2` | leaf | `T20.2.1`, `T20.2.2` | `root-vm` |
| `t20-pre-gates` | `T20` | mixed | `T20.1`, `T20.2` | `root-vm`, `slurm-25-11` |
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
| `T2` vs `T12` | shared path(s) | `crates/ctld/src/reader.rs` |
| `T2` vs `T13` | **DISJOINT** | none |
| `T2` vs `T14` | **DISJOINT** | none |
| `T2` vs `T15` | **DISJOINT** | none |
| `T2` vs `T16` | **DISJOINT** | none |
| `T2` vs `T17` | **DISJOINT** | none |
| `T2` vs `T18` | **DISJOINT** | none |
| `T2` vs `T19` | **DISJOINT** | none |
| `T2` vs `T20` | **DISJOINT** | none |
| `T3` vs `T4` | **DISJOINT** | none |
| `T3` vs `T5` | **DISJOINT** | none |
| `T3` vs `T6` | shared path(s) | `docs/mpi.md` |
| `T3` vs `T7` | **DISJOINT** | none |
| `T3` vs `T9` | **DISJOINT** | none |
| `T3` vs `T10` | **DISJOINT** | none |
| `T3` vs `T11` | **DISJOINT** | none |
| `T3` vs `T12` | **DISJOINT** | none |
| `T3` vs `T13` | **DISJOINT** | none |
| `T3` vs `T14` | **DISJOINT** | none |
| `T3` vs `T15` | **DISJOINT** | none |
| `T3` vs `T16` | **DISJOINT** | none |
| `T3` vs `T17` | **DISJOINT** | none |
| `T3` vs `T18` | **DISJOINT** | none |
| `T3` vs `T19` | **DISJOINT** | none |
| `T3` vs `T20` | **DISJOINT** | none |
| `T4` vs `T5` | **DISJOINT** | none |
| `T4` vs `T6` | shared path(s) | `docs/preemption.md` |
| `T4` vs `T7` | **DISJOINT** | none |
| `T4` vs `T9` | **DISJOINT** | none |
| `T4` vs `T10` | **DISJOINT** | none |
| `T4` vs `T11` | **DISJOINT** | none |
| `T4` vs `T12` | **DISJOINT** | none |
| `T4` vs `T13` | **DISJOINT** | none |
| `T4` vs `T14` | **DISJOINT** | none |
| `T4` vs `T15` | **DISJOINT** | none |
| `T4` vs `T16` | **DISJOINT** | none |
| `T4` vs `T17` | **DISJOINT** | none |
| `T4` vs `T18` | **DISJOINT** | none |
| `T4` vs `T19` | **DISJOINT** | none |
| `T4` vs `T20` | **DISJOINT** | none |
| `T5` vs `T6` | **DISJOINT** | none |
| `T5` vs `T7` | **DISJOINT** | none |
| `T5` vs `T9` | shared path(s) | `Cargo.toml`, `crates/store/src/writer.rs` |
| `T5` vs `T10` | **DISJOINT** | none |
| `T5` vs `T11` | **DISJOINT** | none |
| `T5` vs `T12` | shared path(s) | `crates/ctld/src/reader.rs`, `crates/store/src/writer.rs` |
| `T5` vs `T13` | shared path(s) | `Cargo.toml`, `crates/cli/src/read_route.rs`, `crates/cli/src/rest`, `crates/conf/src/settings.rs`, `crates/ctld/src/ha.rs`, `crates/purr/tests/rest_tls.rs` |
| `T5` vs `T14` | shared path(s) | `crates/net/src/retry.rs` |
| `T5` vs `T15` | **DISJOINT** | none |
| `T5` vs `T16` | shared path(s) | `crates/node/src/shepherd/end.rs`, `crates/store/src/writer.rs` |
| `T5` vs `T17` | shared path(s) | `crates/cli/src/rest`, `crates/core/src/cluster.rs` |
| `T5` vs `T18` | **DISJOINT** | none |
| `T5` vs `T19` | **DISJOINT** | none |
| `T5` vs `T20` | **DISJOINT** | none |
| `T6` vs `T7` | **DISJOINT** | none |
| `T6` vs `T9` | shared path(s) | `crates/store/src/format.rs` |
| `T6` vs `T10` | **DISJOINT** | none |
| `T6` vs `T11` | **DISJOINT** | none |
| `T6` vs `T12` | shared path(s) | `crates/store/src/format.rs`, `crates/sys/src` |
| `T6` vs `T13` | **DISJOINT** | none |
| `T6` vs `T14` | shared path(s) | `crates/plugin/src` |
| `T6` vs `T15` | shared path(s) | `docs/compatibility.md` |
| `T6` vs `T16` | shared path(s) | `crates/core/src/step.rs`, `crates/store/src/format.rs` |
| `T6` vs `T17` | **DISJOINT** | none |
| `T6` vs `T18` | **DISJOINT** | none |
| `T6` vs `T19` | **DISJOINT** | none |
| `T6` vs `T20` | shared path(s) | `docs/compatibility.md`, `tests/slurm-diff/report.json` |
| `T7` vs `T9` | **DISJOINT** | none |
| `T7` vs `T10` | **DISJOINT** | none |
| `T7` vs `T11` | shared path(s) | `crates/core/src/acct` |
| `T7` vs `T12` | **DISJOINT** | none |
| `T7` vs `T13` | **DISJOINT** | none |
| `T7` vs `T14` | **DISJOINT** | none |
| `T7` vs `T15` | shared path(s) | `docs/API_AND_VERIFICATION.md`, `proof/README.md`, `proof/tla/README.md` |
| `T7` vs `T16` | **DISJOINT** | none |
| `T7` vs `T17` | shared path(s) | `crates/core/src/acct` |
| `T7` vs `T18` | **DISJOINT** | none |
| `T7` vs `T19` | shared path(s) | `proof/README.md`, `proof/tla/README.md` |
| `T7` vs `T20` | shared path(s) | `docs/API_AND_VERIFICATION.md` |
| `T9` vs `T10` | **DISJOINT** | none |
| `T9` vs `T11` | **DISJOINT** | none |
| `T9` vs `T12` | shared path(s) | `crates/cli/src/squeue`, `crates/ctld/src/query.rs`, `crates/purr/src/bin/purr-daemon.rs`, `crates/purr/src/daemons`, `crates/store/src/format.rs`, `crates/store/src/writer.rs` |
| `T9` vs `T13` | shared path(s) | `Cargo.toml` |
| `T9` vs `T14` | shared path(s) | `crates/cli/src/srun` |
| `T9` vs `T15` | **DISJOINT** | none |
| `T9` vs `T16` | shared path(s) | `crates/cli/src/srun`, `crates/ctld/src/query.rs`, `crates/ctld/src/server.rs`, `crates/node/src/shepherd/start.rs`, `crates/purr/src/daemons`, `crates/store/src/format.rs`, `crates/store/src/writer.rs` |
| `T9` vs `T17` | shared path(s) | `crates/cli/src/srun` |
| `T9` vs `T18` | **DISJOINT** | none |
| `T9` vs `T19` | **DISJOINT** | none |
| `T9` vs `T20` | **DISJOINT** | none |
| `T10` vs `T11` | **DISJOINT** | none |
| `T10` vs `T12` | **DISJOINT** | none |
| `T10` vs `T13` | **DISJOINT** | none |
| `T10` vs `T14` | **DISJOINT** | none |
| `T10` vs `T15` | **DISJOINT** | none |
| `T10` vs `T16` | **DISJOINT** | none |
| `T10` vs `T17` | **DISJOINT** | none |
| `T10` vs `T18` | **DISJOINT** | none |
| `T10` vs `T19` | **DISJOINT** | none |
| `T10` vs `T20` | **DISJOINT** | none |
| `T11` vs `T12` | **DISJOINT** | none |
| `T11` vs `T13` | **DISJOINT** | none |
| `T11` vs `T14` | **DISJOINT** | none |
| `T11` vs `T15` | **DISJOINT** | none |
| `T11` vs `T16` | shared path(s) | `crates/cli/src/sreport/wckey.rs` |
| `T11` vs `T17` | **DISJOINT** | none |
| `T11` vs `T18` | **DISJOINT** | none |
| `T11` vs `T19` | **DISJOINT** | none |
| `T11` vs `T20` | **DISJOINT** | none |
| `T12` vs `T13` | **DISJOINT** | none |
| `T12` vs `T14` | **DISJOINT** | none |
| `T12` vs `T15` | **DISJOINT** | none |
| `T12` vs `T16` | shared path(s) | `crates/cli/src/ctl.rs`, `crates/core/src/view.rs`, `crates/ctld/src/query.rs`, `crates/ctld/src/requests.rs`, `crates/purr/src/daemons/roles.rs`, `crates/store/src/format.rs`, `crates/store/src/writer.rs` |
| `T12` vs `T17` | **DISJOINT** | none |
| `T12` vs `T18` | **DISJOINT** | none |
| `T12` vs `T19` | **DISJOINT** | none |
| `T12` vs `T20` | **DISJOINT** | none |
| `T13` vs `T14` | **DISJOINT** | none |
| `T13` vs `T15` | **DISJOINT** | none |
| `T13` vs `T16` | shared path(s) | `crates/cli/src/scontrol/query.rs` |
| `T13` vs `T17` | shared path(s) | `crates/cli/src/rest/options.rs`, `crates/cli/src/rest/route.rs`, `crates/cli/src/rest/serve.rs`, `crates/net/src/lib.rs`, `crates/net/src/tls13/handshake.rs`, `crates/net/src/tls13/mod.rs`, `crates/net/src/tls13/record.rs`, `crates/net/src/tls13/schedule.rs` |
| `T13` vs `T18` | **DISJOINT** | none |
| `T13` vs `T19` | **DISJOINT** | none |
| `T13` vs `T20` | **DISJOINT** | none |
| `T14` vs `T15` | **DISJOINT** | none |
| `T14` vs `T16` | shared path(s) | `crates/cli/src/srun.rs`, `crates/cli/src/srun/x11_forward.rs` |
| `T14` vs `T17` | **DISJOINT** | none |
| `T14` vs `T18` | **DISJOINT** | none |
| `T14` vs `T19` | **DISJOINT** | none |
| `T14` vs `T20` | **DISJOINT** | none |
| `T15` vs `T16` | **DISJOINT** | none |
| `T15` vs `T17` | **DISJOINT** | none |
| `T15` vs `T18` | **DISJOINT** | none |
| `T15` vs `T19` | shared path(s) | `proof/AuditRunner.lean`, `proof/README.md`, `proof/tla/README.md` |
| `T15` vs `T20` | shared path(s) | `CHANGELOG.md`, `bench/results/format7/metadata.json`, `docs/API_AND_VERIFICATION.md`, `docs/benchmarks/link-check.json`, `docs/benchmarks/slurm-comparison.md`, `docs/compatibility.md` |
| `T16` vs `T17` | **DISJOINT** | none |
| `T16` vs `T18` | **DISJOINT** | none |
| `T16` vs `T19` | **DISJOINT** | none |
| `T16` vs `T20` | **DISJOINT** | none |
| `T17` vs `T18` | **DISJOINT** | none |
| `T17` vs `T19` | **DISJOINT** | none |
| `T17` vs `T20` | **DISJOINT** | none |
| `T18` vs `T19` | **DISJOINT** | none |
| `T18` vs `T20` | **DISJOINT** | none |
| `T19` vs `T20` | **DISJOINT** | none |
