# Purr vs. Slurm 25.11 — Concrete v3 Claims Matrix (Revision 8)

- **Ledger:** `.agents/drafts/purr-ahead-of-slurm.v3.draft.jsonl` (revision 8, `0` open tasks)
- **Policy:** `.agents/verification/policy.toml` (`168` requirements, `168` projections)
- **Totals:** `235` contracts (`76` parents, `159` leaf tasks, `168` concrete v3 claims)
- **Dev status note:** `23` leaves have verified code/tests landed on `dev` (`b8edc79`); formal `trace` receipts are minted only via the ledger runner.

## Claims by evaluator

| Evaluator | Claim count |
| --- | ---: |
| `ArtifactCheck` | 21 |
| `AuthorizedReview` | 17 |
| `MetricComparison` | 26 |
| `ProofCheck` | 7 |
| `RuntimeTrace` | 27 |
| `StructuralCheck` | 17 |
| `TestAccounting` | 53 |

## Full claim table

| Task | Claim ID | Evaluator | Predicate | Cell(s) | Dev status (b8edc79) | Subject |
| --- | --- | --- | --- | --- | --- | --- |
| `T1.1.1` | `c-t1-1-1` | `AuthorizedReview` | `root_cause_documented` | `linux-x86_64` | pending | `crates/purr/tests/cancel_tree.rs` |
| `T1.1.2` | `c-t1-1-2` | `StructuralCheck` | `clean` | `linux-x86_64` | pending | `crates/purr/tests/cancel_tree.rs` |
| `T1.1.3` | `c-t1-1-3` | `TestAccounting` | `case_passed` | `linux-arm64, linux-x86_64` | pending | `crates/purr/tests/cancel_tree.rs` |
| `T1.2.1` | `c-t1-2-1` | `AuthorizedReview` | `root_cause_documented` | `linux-x86_64` | pending | `crates/node/tests/node/batch.rs` |
| `T1.2.2` | `c-t1-2-2` | `StructuralCheck` | `clean` | `linux-x86_64` | pending | `crates/node/tests/node/batch.rs` |
| `T1.2.3` | `c-t1-2-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/node/tests/node/batch.rs` |
| `T1.3.1` | `c-t1-3-1-clippy` | `StructuralCheck` | `clean` | `linux-x86_64` | pending | `Cargo.toml` |
| `T1.3.1` | `c-t1-3-1-fmt` | `StructuralCheck` | `formatted` | `linux-x86_64` | pending | `Cargo.toml` |
| `T1.3.1` | `c-t1-3-1-tests` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `Cargo.toml` |
| `T1.3.2` | `c-t1-3-2-selftest` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `scripts/test_guardrails_non_vacuous.py` |
| `T1.3.2` | `c-t1-3-2-strict` | `StructuralCheck` | `strict_guardrails_clean` | `linux-x86_64` | pending | `scripts/check_api_guardrails.py` |
| `T1.3.3` | `c-t1-3-3-faults` | `RuntimeTrace` | `simulation_clean` | `linux-x86_64` | pending | `crates/sim/Cargo.toml` |
| `T1.3.3` | `c-t1-3-3-fuzz` | `RuntimeTrace` | `simulation_clean` | `linux-x86_64` | pending | `crates/sim/Cargo.toml` |
| `T1.3.3` | `c-t1-3-3-regressions` | `RuntimeTrace` | `simulation_clean` | `linux-x86_64` | pending | `crates/sim/Cargo.toml` |
| `T1.3.4` | `c-t1-3-4-hosted-ci` | `AuthorizedReview` | `hosted_ci_green` | `linux-arm64, linux-x86_64` | pending | `.github/workflows/ci.yml` |
| `T1.3.4` | `c-t1-3-4-main-clean` | `ArtifactCheck` | `case_passed` | `linux-arm64, linux-x86_64` | pending | `CONTRIBUTING.md` |
| `T1.4.1.1` | `c-t1-4-1-1` | `StructuralCheck` | `yaml_branches_configured` | `linux-x86_64` | pending | `.github/workflows/ci.yml` |
| `T1.4.1.2` | `c-t1-4-1-2` | `StructuralCheck` | `yaml_branches_configured` | `linux-x86_64` | pending | `.github/workflows/title.yml` |
| `T1.4.1.3` | `c-t1-4-1-3` | `StructuralCheck` | `yaml_schedule_manual_only` | `linux-x86_64` | pending | `.github/workflows/models.yml` |
| `T1.4.2.1` | `c-t1-4-2-1` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | pending | `scripts/check_no_harness.sh` |
| `T1.4.2.2` | `c-t1-4-2-2` | `StructuralCheck` | `yaml_branches_configured` | `linux-x86_64` | pending | `.github/workflows/no-harness-on-main.yml` |
| `T1.4.3` | `c-t1-4-3` | `AuthorizedReview` | `doc_policy_complete` | `linux-x86_64` | pending | `CONTRIBUTING.md` |
| `T2.1.1.1` | `c-t2-1-1-1` | `MetricComparison` | `matched_latency_compared` | `slurm-25-11` | pending | `bench/results/format6/srun_true.tsv` |
| `T2.1.1.2` | `c-t2-1-1-2` | `MetricComparison` | `matched_latency_compared` | `slurm-25-11` | pending | `bench/results/format6/sbatch_submit.tsv` |
| `T2.1.1.3` | `c-t2-1-1-3` | `MetricComparison` | `matched_latency_compared` | `slurm-25-11` | pending | `bench/results/format6/deep_queue.tsv` |
| `T2.1.1.4` | `c-t2-1-1-4` | `MetricComparison` | `matched_latency_compared` | `slurm-25-11` | pending | `bench/results/format6/backfill_latency.tsv` |
| `T2.1.2.1` | `c-t2-1-2-1` | `MetricComparison` | `matched_throughput_compared` | `slurm-25-11` | pending | `bench/results/format6/burst.tsv` |
| `T2.1.2.2` | `c-t2-1-2-2` | `MetricComparison` | `matched_throughput_compared` | `slurm-25-11` | pending | `bench/results/format6/storm.tsv` |
| `T2.1.3.1` | `c-t2-1-3-1` | `MetricComparison` | `crash_durability_compared` | `slurm-25-11` | pending | `bench/results/format6/crash.tsv` |
| `T2.1.3.2` | `c-t2-1-3-2` | `MetricComparison` | `footprint_compared` | `slurm-25-11` | pending | `bench/results/format6/footprint.tsv` |
| `T2.1.3.3` | `c-t2-1-3-3` | `ArtifactCheck` | `case_passed` | `slurm-25-11` | pending | `bench/results/format6/metadata.json` |
| `T2.2.1` | `c-t2-2-1` | `StructuralCheck` | `clean` | `linux-x86_64` | pending | `crates/ctld/tests/query_storm.rs` |
| `T2.2.2` | `c-t2-2-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/ctld/tests/query_storm.rs` |
| `T2.2.3` | `c-t2-2-3` | `MetricComparison` | `dispatch_tail_bounded` | `linux-x86_64` | pending | `bench/results/format6/query-storm-analysis.md` |
| `T2.3.1` | `c-t2-3-1` | `MetricComparison` | `scheduler_scaling_measured` | `linux-x86_64` | pending | `bench/results/format6/scheduler.tsv` |
| `T2.3.2` | `c-t2-3-2` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | pending | `bench/results/format6/checks.tsv` |
| `T2.3.3` | `c-t2-3-3` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | pending | `docs/performance.md` |
| `T3.1.1` | `c-t3-1-1` | `ArtifactCheck` | `case_passed` | `multi-node-slurm` | pending | `bench/results/cluster/multinode-config.json` |
| `T3.1.2` | `c-t3-1-2` | `MetricComparison` | `multinode_workload_compared` | `multi-node-slurm` | pending | `bench/results/cluster/multinode.tsv` |
| `T3.1.3` | `c-t3-1-3` | `RuntimeTrace` | `multinode_recovery_verified` | `multi-node-slurm` | pending | `bench/results/cluster/multinode-recovery.tsv` |
| `T3.2.1` | `c-t3-2-1` | `RuntimeTrace` | `physical_mpi_qualified` | `multi-node-ib` | pending | `bench/results/cluster/mpi.tsv` |
| `T3.2.2` | `c-t3-2-2` | `RuntimeTrace` | `physical_mpi_qualified` | `multi-node-ib` | pending | `bench/results/cluster/mpi.tsv` |
| `T3.2.3` | `c-t3-2-3` | `MetricComparison` | `mpi_latency_compared` | `multi-node-ib` | pending | `bench/results/cluster/mpi-latency.tsv` |
| `T3.3.1` | `c-t3-3-1` | `ArtifactCheck` | `case_passed` | `multi-node-linux` | pending | `bench/cluster/agents` |
| `T3.3.2` | `c-t3-3-2` | `MetricComparison` | `agent_scale_verified` | `multi-node-linux` | pending | `bench/results/cluster/agents.tsv` |
| `T3.4.1` | `c-t3-4-1` | `TestAccounting` | `case_passed` | `multi-node-linux` | pending | `crates/purr/tests/cluster/upgrades.rs` |
| `T3.4.2` | `c-t3-4-2` | `RuntimeTrace` | `rolling_upgrade_qualified` | `multi-node-linux` | pending | `bench/results/cluster/upgrade-drill.json` |
| `T4.1.1` | `c-t4-1-1` | `RuntimeTrace` | `gpu_lending_qualified` | `nvidia-gpu` | pending | `bench/results/hw/gpu-spare.tsv` |
| `T4.1.2` | `c-t4-1-2` | `TestAccounting` | `case_passed` | `nvidia-gpu` | pending | `crates/purr/tests/cluster/service_lending.rs` |
| `T4.1.3.1` | `c-t4-1-3-1` | `MetricComparison` | `gpu_pairing_measured` | `nvidia-gpu` | pending | `bench/results/hw/gpu-pairing.tsv` |
| `T4.1.3.2` | `c-t4-1-3-2` | `MetricComparison` | `warm_pool_latency_measured` | `nvidia-gpu` | pending | `bench/results/hw/gpu-warm-pool.tsv` |
| `T4.2.1` | `c-t4-2-1` | `RuntimeTrace` | `mig_layout_qualified` | `nvidia-mig-mps` | pending | `bench/results/hw/mig.json` |
| `T4.2.2` | `c-t4-2-2` | `RuntimeTrace` | `mps_broker_qualified` | `nvidia-mig-mps` | pending | `bench/results/hw/mps.json` |
| `T4.2.3` | `c-t4-2-3` | `RuntimeTrace` | `gpu_scrub_qualified` | `nvidia-mig-mps` | pending | `bench/results/hw/mig-mps-scrub.json` |
| `T4.3.1` | `c-t4-3-1` | `RuntimeTrace` | `cxl_memory_qualified` | `cxl-rdma` | pending | `bench/results/hw/cxl.json` |
| `T4.3.2.1` | `c-t4-3-2-1` | `RuntimeTrace` | `fabric_locality_qualified` | `cxl-rdma` | pending | `bench/results/hw/fabric-locality.tsv` |
| `T4.3.2.2` | `c-t4-3-2-2` | `RuntimeTrace` | `storage_rails_qualified` | `cxl-rdma` | pending | `bench/results/hw/storage-rails.tsv` |
| `T4.3.3` | `c-t4-3-3` | `RuntimeTrace` | `power_caps_qualified` | `cxl-rdma` | pending | `bench/results/hw/cxl-fabric-power.json` |
| `T4.4.1` | `c-t4-4-1` | `TestAccounting` | `case_passed` | `multi-node-ib` | pending | `crates/node/src/tenant_fabric.rs` |
| `T4.4.2` | `c-t4-4-2` | `RuntimeTrace` | `tenant_revocation_qualified` | `multi-node-ib` | pending | `bench/results/hw/ib-tenant.json` |
| `T4.5.1` | `c-t4-5-1` | `RuntimeTrace` | `soak_qualified` | `multi-node-linux` | pending | `bench/results/hw/soak.json` |
| `T4.5.2` | `c-t4-5-2` | `RuntimeTrace` | `defrag_spares_qualified` | `multi-node-linux` | pending | `bench/results/hw/defrag-spares.json` |
| `T4.5.3` | `c-t4-5-3` | `RuntimeTrace` | `image_staging_qualified` | `multi-node-linux` | pending | `bench/results/hw/soak-defrag-image.json` |
| `T5.1.1` | `c-t5-1-1` | `AuthorizedReview` | `adr_accepted` | `linux-x86_64` | pending | `.agents/adr/0001-controller-ha.md` |
| `T5.1.2.1` | `c-t5-1-2-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | purr_store::ha CRC-32C envelope/cursor + tests (55a1915) | `crates/store/src/ha.rs` |
| `T5.1.2.2` | `c-t5-1-2-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | purr_store::ha QuorumTracker unit model (live writer integration pending in T5.1.2.4) | `crates/store/src/writer.rs` |
| `T5.1.2.3` | `c-t5-1-2-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | purr_store::ha truncation_floor unit model (live journal integration pending in T5.1.2.4) | `crates/store/src/journal.rs` |
| `T5.1.2.4` | `c-t5-1-2-4` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/net/src/ha_rpc.rs` |
| `T5.1.3.1` | `c-t5-1-3-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | purr_ctld::ha ElectionState/witness/leases + tests (live runtime pending in T5.1.3.4) | `crates/ctld/src/ha.rs` |
| `T5.1.3.2` | `c-t5-1-3-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | purr_node::daemon::epoch LeaderFence loaded & checked at Welcome (55a1915) | `crates/node/src/daemon/epoch.rs` |
| `T5.1.3.3` | `c-t5-1-3-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/ctld/src/server/flow.rs` |
| `T5.1.3.4` | `c-t5-1-3-4` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/ctld/src/ha/runtime.rs` |
| `T5.1.3.5` | `c-t5-1-3-5` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/net/src/retry.rs` |
| `T5.1.4.1` | `c-t5-1-4-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/ha_kill9.rs` |
| `T5.1.4.2` | `c-t5-1-4-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/ha_partition.rs` |
| `T5.1.4.3` | `c-t5-1-4-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/ha_fencing.rs` |
| `T5.2.1` | `c-t5-2-1` | `AuthorizedReview` | `adr_accepted` | `linux-x86_64` | pending | `.agents/adr/0002-grpc-contract.md` |
| `T5.2.2.1` | `c-t5-2-2-1` | `AuthorizedReview` | `dependency_approved` | `linux-x86_64` | pending | `deny.toml` |
| `T5.2.2.2` | `c-t5-2-2-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/cli/src/rest/serve/listen.rs` |
| `T5.2.2.3` | `c-t5-2-2-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/rest_tls.rs` |
| `T5.2.3` | `c-t5-2-3-rest` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/rest.rs` |
| `T5.2.3` | `c-t5-2-3-rest-tls` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/rest_tls.rs` |
| `T5.3.1` | `c-t5-3-1` | `AuthorizedReview` | `design_aligned_with_proof` | `linux-x86_64` | pending | `crates/ctld/src/reader.rs` |
| `T5.3.2.1` | `c-t5-3-2-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/ctld/src/replica.rs` |
| `T5.3.2.2` | `c-t5-3-2-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/cli/src/read_route.rs` |
| `T5.3.2.3` | `c-t5-3-2-3` | `MetricComparison` | `replica_storm_beats_slurm` | `slurm-25-11` | pending | `bench/results/format7/read-replica-storm.tsv` |
| `T5.4.1` | `c-t5-4-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | ShepherdGraceFloor (0..=60s, default 5s) + tests (55a1915) | `crates/node/src/shepherd/end.rs` |
| `T5.4.2` | `c-t5-4-2` | `MetricComparison` | `cancel_slo_measured` | `linux-x86_64` | pending | `bench/results/format6/race-cancel-slo.tsv` |
| `T6.1.1` | `c-t6-1-1` | `AuthorizedReview` | `adr_accepted` | `linux-x86_64` | pending | `.agents/adr/0003-slurm-wire-and-spank.md` |
| `T6.1.2` | `c-t6-1-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/plugin/src/lib.rs` |
| `T6.1.3` | `c-t6-1-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/plugins.rs` |
| `T6.2.1.1` | `c-t6-2-1-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | purr_core::dynamic_nodes + State/Event Format-7 persistence (55a1915) | `crates/core/src/machine/nodes.rs` |
| `T6.2.1.2` | `c-t6-2-1-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/cluster/nodes.rs` |
| `T6.2.2.1` | `c-t6-2-2-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/core/src/machine/power.rs` |
| `T6.2.2.2` | `c-t6-2-2-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/tests/cluster/power_save.rs` |
| `T6.2.3.1` | `c-t6-2-3-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/core/src/machine/burst_buffer.rs` |
| `T6.2.3.2` | `c-t6-2-3-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/node/src/burst_buffer.rs` |
| `T6.2.4.1` | `c-t6-2-4-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/core/src/sched/license.rs` |
| `T6.2.4.2` | `c-t6-2-4-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/ctld/src/sites.rs` |
| `T6.3.1` | `c-t6-3-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/cli/src/sreport.rs` |
| `T6.3.2` | `c-t6-3-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | CRON_TZ zero-I/O DST-safe scrontab + tests (55a1915) | `crates/core/src/machine/scron.rs` |
| `T6.3.3` | `c-t6-3-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/core/src/preemption.rs` |
| `T6.3.4.1` | `c-t6-3-4-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/node/src/mpi.rs` |
| `T6.3.4.2` | `c-t6-3-4-2` | `AuthorizedReview` | `adr_accepted` | `linux-x86_64` | pending | `.agents/adr/0004-x11-and-sview.md` |
| `T6.4.1` | `c-t6-4-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/node/src/oci` |
| `T6.4.2` | `c-t6-4-2` | `RuntimeTrace` | `vm_oci_qualified` | `root-vm` | pending | `tests/vm/oci.sh` |
| `T6.5.1` | `c-t6-5-1` | `ArtifactCheck` | `case_passed` | `slurm-25-11` | pending | `tests/slurm-diff/run.py` |
| `T6.5.2.1` | `c-t6-5-2-1` | `ArtifactCheck` | `case_passed` | `slurm-25-11` | pending | `tests/slurm-diff/cases/submit-control` |
| `T6.5.2.2` | `c-t6-5-2-2` | `ArtifactCheck` | `case_passed` | `slurm-25-11` | pending | `tests/slurm-diff/cases/query-accounting` |
| `T6.5.2.3` | `c-t6-5-2-3` | `ArtifactCheck` | `case_passed` | `slurm-25-11` | pending | `tests/slurm-diff/report.json` |
| `T6.5.2.4` | `c-t6-5-2-4` | `MetricComparison` | `zero_unclassified_cli_diffs` | `slurm-25-11` | tests/slurm-diff expanded to 64 cases: 60 exact, 4 deliberate, 0 unclassified (272437d) | `tests/slurm-diff/cases/expanded` |
| `T7.1.1` | `c-t7-1-1` | `ProofCheck` | `theorems_checked` | `linux-x86_64` | pending | `proof/PurrProofs/Hospitality.lean` |
| `T7.1.2` | `c-t7-1-2` | `ProofCheck` | `theorems_checked` | `linux-x86_64` | pending | `proof/PurrProofs/Reservations.lean` |
| `T7.1.3.1` | `c-t7-1-3-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | live crates/core/tests/lean_hospitality.rs + chosen.reverse (272437d) | `crates/core/tests/lean_hospitality.rs` |
| `T7.1.3.2` | `c-t7-1-3-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | live crates/core/tests/lean_reservations.rs (272437d) | `crates/core/tests/lean_reservations.rs` |
| `T7.1.3.3` | `c-t7-1-3-3` | `ProofCheck` | `theorems_checked` | `linux-x86_64` | proof/check.sh 2,880 theorems / 5,154 decls, standard axioms only (272437d) | `proof/README.md` |
| `T7.1.4` | `c-t7-1-4` | `AuthorizedReview` | `provider_pinned` | `linux-x86_64` | pending | `.agents/verification/policy.toml` |
| `T7.2.1` | `c-t7-2-1` | `ProofCheck` | `tlc_safe_and_mutants_killed` | `linux-x86_64` | pending | `proof/tla/HaFailover.tla` |
| `T7.2.2` | `c-t7-2-2` | `ProofCheck` | `tlc_safe_and_mutants_killed` | `linux-x86_64` | pending | `proof/tla/DynamicNodes.tla` |
| `T7.2.3` | `c-t7-2-3` | `ProofCheck` | `tlc_safe_and_mutants_killed` | `linux-x86_64` | pending | `proof/tla/Purr_3node.cfg` |
| `T7.2.4` | `c-t7-2-4` | `ProofCheck` | `tlc_safe_and_mutants_killed` | `linux-x86_64` | pending | `proof/tla/README.md` |
| `T7.3.1` | `c-t7-3-1` | `StructuralCheck` | `yaml_workflow_valid` | `linux-x86_64` | pending | `.github/workflows/nightly-assurance.yml` |
| `T7.3.2` | `c-t7-3-2` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | pending | `crates/core/src/sched/tests` |
| `T7.3.3` | `c-t7-3-3-selftest` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `scripts/test_guardrails_non_vacuous.py` |
| `T7.3.3` | `c-t7-3-3-strict` | `StructuralCheck` | `strict_guardrails_clean` | `linux-x86_64` | pending | `docs/API_AND_VERIFICATION.md` |
| `T8.1.1.1` | `c-t8-1-1-1` | `RuntimeTrace` | `vm_suites_passed` | `root-vm` | pending | `bench/results/vm-core-a.json` |
| `T8.1.1.2` | `c-t8-1-1-2` | `RuntimeTrace` | `vm_suites_passed` | `root-vm` | pending | `bench/results/vm-core-b.json` |
| `T8.1.2.1` | `c-t8-1-2-1` | `RuntimeTrace` | `vm_suites_passed` | `root-vm` | pending | `bench/results/vm-hw-a.json` |
| `T8.1.2.2` | `c-t8-1-2-2` | `RuntimeTrace` | `vm_suites_passed` | `root-vm` | pending | `bench/results/vm-hw-b.json` |
| `T8.1.3.1` | `c-t8-1-3-1` | `RuntimeTrace` | `vm_suites_passed` | `root-vm` | pending | `bench/results/vm-optional.json` |
| `T8.1.3.2` | `c-t8-1-3-2` | `ArtifactCheck` | `case_passed` | `root-vm` | pending | `bench/results/vm-summary.json` |
| `T8.2.1` | `c-t8-2-1` | `AuthorizedReview` | `dossier_verified` | `linux-x86_64` | pending | `docs/benchmarks/slurm-comparison.md` |
| `T8.2.2` | `c-t8-2-2` | `AuthorizedReview` | `docs_consistent` | `linux-x86_64` | pending | `README.md` |
| `T8.2.3` | `c-t8-2-3` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | pending | `docs/benchmarks/link-check.json` |
| `T8.3.1.1` | `c-t8-3-1-1-clippy` | `StructuralCheck` | `clean` | `linux-x86_64` | pending | `Cargo.toml` |
| `T8.3.1.1` | `c-t8-3-1-1-fmt` | `StructuralCheck` | `formatted` | `linux-x86_64` | pending | `Cargo.toml` |
| `T8.3.1.2` | `c-t8-3-1-2` | `StructuralCheck` | `license_and_advisory_clean` | `linux-x86_64` | pending | `deny.toml` |
| `T8.3.1.3` | `c-t8-3-1-3` | `AuthorizedReview` | `changelog_complete` | `linux-x86_64` | pending | `CHANGELOG.md` |
| `T8.3.2` | `c-t8-3-2` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | pending | `.github/workflows/release.yml` |
| `T8.3.3` | `c-t8-3-3` | `AuthorizedReview` | `promotion_pr_green` | `linux-x86_64` | pending | `docs/benchmarks/release-receipt.json` |
| `T9.1.1` | `c-t9-1-1` | `MetricComparison` | `idle_baseline_captured` | `slurm-25-11` | bench/results/format6/idle-baseline.tsv (b8edc79) | `bench/results/format6/idle-baseline.tsv` |
| `T9.1.2` | `c-t9-1-2` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | bench/results/format6/profile-baseline.md (b8edc79) | `bench/results/format6/profile-baseline.md` |
| `T9.2.1.1` | `c-t9-2-1-1` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | bench/results/format6/rss-audit.md smaps_rollup breakdown (b8edc79) | `bench/results/format6/rss-audit.md` |
| `T9.2.1.2.1` | `c-t9-2-1-2-1` | `StructuralCheck` | `clean` | `linux-x86_64` | pending | `crates/purr/src/bin/purr-daemon.rs` |
| `T9.2.1.2.2` | `c-t9-2-1-2-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/node/src/proto.rs` |
| `T9.2.1.2.3` | `c-t9-2-1-2-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/purr/src/daemons` |
| `T9.2.1.2.4` | `c-t9-2-1-2-4` | `MetricComparison` | `footprint_target_met` | `slurm-25-11` | pending | `bench/results/format7/footprint-split.tsv` |
| `T9.2.1.3` | `c-t9-2-1-3` | `MetricComparison` | `footprint_target_met` | `slurm-25-11` | pending | `bench/results/format6/footprint-opt.tsv` |
| `T9.2.2.1` | `c-t9-2-2-1` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | bench/results/format6/binary-bloat.tsv + binary-symbols-top80.tsv (b8edc79) | `bench/results/format6/binary-bloat.tsv` |
| `T9.2.2.2` | `c-t9-2-2-2` | `StructuralCheck` | `clean` | `linux-x86_64` | Cargo.toml opt-level="z" + wire.rs single Bounded flavor (b8edc79) | `Cargo.toml` |
| `T9.2.2.3` | `c-t9-2-2-3` | `MetricComparison` | `binary_size_target_met` | `linux-x86_64` | stripped binary 8,913,248 B (< 10 MB) recorded in bench/results/format7/metadata.json (b8edc79) | `bench/results/format6/binary-size.tsv` |
| `T9.3.1` | `c-t9-3-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | srun_true p50 2.38 ms (1.68 ms direct) vs Slurm 26.66 ms in format7 (b8edc79) | `crates/node/src/shepherd/start.rs` |
| `T9.3.2` | `c-t9-3-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | burst 1,000 jobs 0.330-0.490 s vs Slurm 3.708-4.548 s + 8/8 crash 0 lost (b8edc79) | `crates/ctld/src/admit.rs` |
| `T9.3.3` | `c-t9-3-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/ctld/src/query.rs` |
| `T9.3.4` | `c-t9-3-4` | `MetricComparison` | `single_node_targets_met` | `slurm-25-11` | pending | `bench/results/format6/latency-opt.tsv` |
| `T10.1` | `c-t10-1` | `AuthorizedReview` | `design_spec_complete` | `linux-x86_64` | docs/design/format-7.md committed (55a1915) | `docs/design/format-7.md` |
| `T10.2` | `c-t10-2` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | crates/store/tests/store/fixture-v6 captured on VERSION=6 writer (55a1915) | `crates/store/tests/store/fixture-v6` |
| `T10.3` | `c-t10-3` | `TestAccounting` | `case_passed` | `linux-x86_64` | VERSION=7 + since_7/before_7 + fixture-v1..v6 recovery 29/29 (55a1915) | `crates/store/tests/store/upgrade.rs` |
| `T11.1.1` | `c-t11-1-1` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/core/src/acct/wckey.rs` |
| `T11.1.2` | `c-t11-1-2` | `TestAccounting` | `case_passed` | `linux-x86_64` | pending | `crates/cli/src/sreport/wckey.rs` |
| `T11.2.1` | `c-t11-2-1` | `RuntimeTrace` | `vm_suite_passed` | `root-vm` | pending | `bench/results/format7/vm-main.json` |
| `T11.2.2` | `c-t11-2-2` | `RuntimeTrace` | `vm_suite_passed` | `root-vm` | pending | `bench/results/format7/vm-optional.json` |
| `T11.3.1` | `c-t11-3-1` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | pending | `tests/slurm-diff/cases/ecosystem/cases.json` |
| `T11.3.2` | `c-t11-3-2` | `MetricComparison` | `zero_unclassified_cli_diffs` | `slurm-25-11` | pending | `bench/results/format7/slurm-diff-100.json` |
| `T11.4.1` | `c-t11-4-1` | `AuthorizedReview` | `design_spec_complete` | `linux-x86_64` | pending | `docs/design/slurm-bridge-adr.md` |
| `T11.4.2` | `c-t11-4-2` | `ArtifactCheck` | `case_passed` | `linux-x86_64` | pending | `docs/migration-from-slurm.md` |
| `T11.5.1` | `c-t11-5-1` | `MetricComparison` | `idle_5round_captured` | `slurm-25-11` | pending | `bench/results/format7/idle-5round.tsv` |
| `T11.5.2` | `c-t11-5-2` | `MetricComparison` | `query_tail_targets_met` | `slurm-25-11` | pending | `bench/results/format7/query-tail-5round.tsv` |
