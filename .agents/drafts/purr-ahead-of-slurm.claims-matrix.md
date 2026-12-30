# Purr vs. Slurm 25.11 — Concrete v3 Claims Matrix (Revision 7)

- **Ledger:** `.agents/drafts/purr-ahead-of-slurm.v3.draft.jsonl` (revision 7, `0` open tasks)
- **Policy:** `.agents/verification/policy.toml` (`149` requirements, `149` projections)
- **Totals:** `206` contracts (`67` parents, `139` leaf tasks, `149` concrete v3 claims)

## Claims by evaluator

| Evaluator | Claim count |
| --- | ---: |
| `ArtifactCheck` | 19 |
| `AuthorizedReview` | 16 |
| `MetricComparison` | 22 |
| `ProofCheck` | 7 |
| `RuntimeTrace` | 25 |
| `StructuralCheck` | 16 |
| `TestAccounting` | 44 |

## Full claim table

| Task | Claim ID | Evaluator | Predicate | Assurance | Cell(s) | Subject |
| --- | --- | --- | --- | --- | --- | --- |
| `T1.1.1` | `c-t1-1-1` | `AuthorizedReview` | `root_cause_documented` | `reviewed` | `linux-x86_64` | `crates/purr/tests/cancel_tree.rs` |
| `T1.1.2` | `c-t1-1-2` | `StructuralCheck` | `clean` | `compiler_observed` | `linux-x86_64` | `crates/purr/tests/cancel_tree.rs` |
| `T1.1.3` | `c-t1-1-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-arm64, linux-x86_64` | `crates/purr/tests/cancel_tree.rs` |
| `T1.2.1` | `c-t1-2-1` | `AuthorizedReview` | `root_cause_documented` | `reviewed` | `linux-x86_64` | `crates/node/tests/node/batch.rs` |
| `T1.2.2` | `c-t1-2-2` | `StructuralCheck` | `clean` | `compiler_observed` | `linux-x86_64` | `crates/node/tests/node/batch.rs` |
| `T1.2.3` | `c-t1-2-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/node/tests/node/batch.rs` |
| `T1.3.1` | `c-t1-3-1-clippy` | `StructuralCheck` | `clean` | `compiler_observed` | `linux-x86_64` | `Cargo.toml` |
| `T1.3.1` | `c-t1-3-1-fmt` | `StructuralCheck` | `formatted` | `format_observed` | `linux-x86_64` | `Cargo.toml` |
| `T1.3.1` | `c-t1-3-1-tests` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `Cargo.toml` |
| `T1.3.2` | `c-t1-3-2-selftest` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `scripts/test_guardrails_non_vacuous.py` |
| `T1.3.2` | `c-t1-3-2-strict` | `StructuralCheck` | `strict_guardrails_clean` | `structural` | `linux-x86_64` | `scripts/check_api_guardrails.py` |
| `T1.3.3` | `c-t1-3-3-faults` | `RuntimeTrace` | `simulation_clean` | `accounted` | `linux-x86_64` | `crates/sim/Cargo.toml` |
| `T1.3.3` | `c-t1-3-3-fuzz` | `RuntimeTrace` | `simulation_clean` | `accounted` | `linux-x86_64` | `crates/sim/Cargo.toml` |
| `T1.3.3` | `c-t1-3-3-regressions` | `RuntimeTrace` | `simulation_clean` | `accounted` | `linux-x86_64` | `crates/sim/Cargo.toml` |
| `T1.3.4` | `c-t1-3-4-hosted-ci` | `AuthorizedReview` | `hosted_ci_green` | `reviewed` | `linux-arm64, linux-x86_64` | `.github/workflows/ci.yml` |
| `T1.3.4` | `c-t1-3-4-main-clean` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-arm64, linux-x86_64` | `CONTRIBUTING.md` |
| `T1.4.1.1` | `c-t1-4-1-1` | `StructuralCheck` | `yaml_branches_configured` | `structural` | `linux-x86_64` | `.github/workflows/ci.yml` |
| `T1.4.1.2` | `c-t1-4-1-2` | `StructuralCheck` | `yaml_branches_configured` | `structural` | `linux-x86_64` | `.github/workflows/title.yml` |
| `T1.4.1.3` | `c-t1-4-1-3` | `StructuralCheck` | `yaml_schedule_manual_only` | `structural` | `linux-x86_64` | `.github/workflows/models.yml` |
| `T1.4.2.1` | `c-t1-4-2-1` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `scripts/check_no_harness.sh` |
| `T1.4.2.2` | `c-t1-4-2-2` | `StructuralCheck` | `yaml_branches_configured` | `structural` | `linux-x86_64` | `.github/workflows/no-harness-on-main.yml` |
| `T1.4.3` | `c-t1-4-3` | `AuthorizedReview` | `doc_policy_complete` | `reviewed` | `linux-x86_64` | `CONTRIBUTING.md` |
| `T2.1.1.1` | `c-t2-1-1-1` | `MetricComparison` | `matched_latency_compared` | `measured` | `slurm-25-11` | `bench/results/format6/srun_true.tsv` |
| `T2.1.1.2` | `c-t2-1-1-2` | `MetricComparison` | `matched_latency_compared` | `measured` | `slurm-25-11` | `bench/results/format6/sbatch_submit.tsv` |
| `T2.1.1.3` | `c-t2-1-1-3` | `MetricComparison` | `matched_latency_compared` | `measured` | `slurm-25-11` | `bench/results/format6/deep_queue.tsv` |
| `T2.1.1.4` | `c-t2-1-1-4` | `MetricComparison` | `matched_latency_compared` | `measured` | `slurm-25-11` | `bench/results/format6/backfill_latency.tsv` |
| `T2.1.2.1` | `c-t2-1-2-1` | `MetricComparison` | `matched_throughput_compared` | `measured` | `slurm-25-11` | `bench/results/format6/burst.tsv` |
| `T2.1.2.2` | `c-t2-1-2-2` | `MetricComparison` | `matched_throughput_compared` | `measured` | `slurm-25-11` | `bench/results/format6/storm.tsv` |
| `T2.1.3.1` | `c-t2-1-3-1` | `MetricComparison` | `crash_durability_compared` | `measured` | `slurm-25-11` | `bench/results/format6/crash.tsv` |
| `T2.1.3.2` | `c-t2-1-3-2` | `MetricComparison` | `footprint_compared` | `measured` | `slurm-25-11` | `bench/results/format6/footprint.tsv` |
| `T2.1.3.3` | `c-t2-1-3-3` | `ArtifactCheck` | `case_passed` | `accounted` | `slurm-25-11` | `bench/results/format6/metadata.json` |
| `T2.2.1` | `c-t2-2-1` | `StructuralCheck` | `clean` | `compiler_observed` | `linux-x86_64` | `crates/ctld/tests/query_storm.rs` |
| `T2.2.2` | `c-t2-2-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/ctld/tests/query_storm.rs` |
| `T2.2.3` | `c-t2-2-3` | `MetricComparison` | `dispatch_tail_bounded` | `measured` | `linux-x86_64` | `bench/results/format6/query-storm-analysis.md` |
| `T2.3.1` | `c-t2-3-1` | `MetricComparison` | `scheduler_scaling_measured` | `measured` | `linux-x86_64` | `bench/results/format6/scheduler.tsv` |
| `T2.3.2` | `c-t2-3-2` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `bench/results/format6/checks.tsv` |
| `T2.3.3` | `c-t2-3-3` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `docs/performance.md` |
| `T3.1.1` | `c-t3-1-1` | `ArtifactCheck` | `case_passed` | `accounted` | `multi-node-slurm` | `bench/results/cluster/multinode-config.json` |
| `T3.1.2` | `c-t3-1-2` | `MetricComparison` | `multinode_workload_compared` | `measured` | `multi-node-slurm` | `bench/results/cluster/multinode.tsv` |
| `T3.1.3` | `c-t3-1-3` | `RuntimeTrace` | `multinode_recovery_verified` | `hardware_verified` | `multi-node-slurm` | `bench/results/cluster/multinode-recovery.tsv` |
| `T3.2.1` | `c-t3-2-1` | `RuntimeTrace` | `physical_mpi_qualified` | `hardware_verified` | `multi-node-ib` | `bench/results/cluster/mpi.tsv` |
| `T3.2.2` | `c-t3-2-2` | `RuntimeTrace` | `physical_mpi_qualified` | `hardware_verified` | `multi-node-ib` | `bench/results/cluster/mpi.tsv` |
| `T3.2.3` | `c-t3-2-3` | `MetricComparison` | `mpi_latency_compared` | `measured` | `multi-node-ib` | `bench/results/cluster/mpi-latency.tsv` |
| `T3.3.1` | `c-t3-3-1` | `ArtifactCheck` | `case_passed` | `accounted` | `multi-node-linux` | `bench/cluster/agents` |
| `T3.3.2` | `c-t3-3-2` | `MetricComparison` | `agent_scale_verified` | `measured` | `multi-node-linux` | `bench/results/cluster/agents.tsv` |
| `T3.4.1` | `c-t3-4-1` | `TestAccounting` | `case_passed` | `accounted` | `multi-node-linux` | `crates/purr/tests/cluster/upgrades.rs` |
| `T3.4.2` | `c-t3-4-2` | `RuntimeTrace` | `rolling_upgrade_qualified` | `hardware_verified` | `multi-node-linux` | `bench/results/cluster/upgrade-drill.json` |
| `T4.1.1` | `c-t4-1-1` | `RuntimeTrace` | `gpu_lending_qualified` | `hardware_verified` | `nvidia-gpu` | `bench/results/hw/gpu-spare.tsv` |
| `T4.1.2` | `c-t4-1-2` | `TestAccounting` | `case_passed` | `hardware_verified` | `nvidia-gpu` | `crates/purr/tests/cluster/service_lending.rs` |
| `T4.1.3.1` | `c-t4-1-3-1` | `MetricComparison` | `gpu_pairing_measured` | `measured` | `nvidia-gpu` | `bench/results/hw/gpu-pairing.tsv` |
| `T4.1.3.2` | `c-t4-1-3-2` | `MetricComparison` | `warm_pool_latency_measured` | `measured` | `nvidia-gpu` | `bench/results/hw/gpu-warm-pool.tsv` |
| `T4.2.1` | `c-t4-2-1` | `RuntimeTrace` | `mig_layout_qualified` | `hardware_verified` | `nvidia-mig-mps` | `bench/results/hw/mig.json` |
| `T4.2.2` | `c-t4-2-2` | `RuntimeTrace` | `mps_broker_qualified` | `hardware_verified` | `nvidia-mig-mps` | `bench/results/hw/mps.json` |
| `T4.2.3` | `c-t4-2-3` | `RuntimeTrace` | `gpu_scrub_qualified` | `hardware_verified` | `nvidia-mig-mps` | `bench/results/hw/mig-mps-scrub.json` |
| `T4.3.1` | `c-t4-3-1` | `RuntimeTrace` | `cxl_memory_qualified` | `hardware_verified` | `cxl-rdma` | `bench/results/hw/cxl.json` |
| `T4.3.2.1` | `c-t4-3-2-1` | `RuntimeTrace` | `fabric_locality_qualified` | `hardware_verified` | `cxl-rdma` | `bench/results/hw/fabric-locality.tsv` |
| `T4.3.2.2` | `c-t4-3-2-2` | `RuntimeTrace` | `storage_rails_qualified` | `hardware_verified` | `cxl-rdma` | `bench/results/hw/storage-rails.tsv` |
| `T4.3.3` | `c-t4-3-3` | `RuntimeTrace` | `power_caps_qualified` | `hardware_verified` | `cxl-rdma` | `bench/results/hw/cxl-fabric-power.json` |
| `T4.4.1` | `c-t4-4-1` | `TestAccounting` | `case_passed` | `hardware_verified` | `multi-node-ib` | `crates/node/src/tenant_fabric.rs` |
| `T4.4.2` | `c-t4-4-2` | `RuntimeTrace` | `tenant_revocation_qualified` | `hardware_verified` | `multi-node-ib` | `bench/results/hw/ib-tenant.json` |
| `T4.5.1` | `c-t4-5-1` | `RuntimeTrace` | `soak_qualified` | `hardware_verified` | `multi-node-linux` | `bench/results/hw/soak.json` |
| `T4.5.2` | `c-t4-5-2` | `RuntimeTrace` | `defrag_spares_qualified` | `hardware_verified` | `multi-node-linux` | `bench/results/hw/defrag-spares.json` |
| `T4.5.3` | `c-t4-5-3` | `RuntimeTrace` | `image_staging_qualified` | `hardware_verified` | `multi-node-linux` | `bench/results/hw/soak-defrag-image.json` |
| `T5.1.1` | `c-t5-1-1` | `AuthorizedReview` | `adr_accepted` | `reviewed` | `linux-x86_64` | `.agents/adr/0001-controller-ha.md` |
| `T5.1.2.1` | `c-t5-1-2-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/store/src/ha.rs` |
| `T5.1.2.2` | `c-t5-1-2-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/store/src/writer.rs` |
| `T5.1.2.3` | `c-t5-1-2-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/store/src/journal.rs` |
| `T5.1.3.1` | `c-t5-1-3-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/ctld/src/ha.rs` |
| `T5.1.3.2` | `c-t5-1-3-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/node/src/daemon/epoch.rs` |
| `T5.1.3.3` | `c-t5-1-3-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/ctld/src/server/flow.rs` |
| `T5.1.4` | `c-t5-1-4` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/tests/cluster/ha_failover.rs` |
| `T5.2.1` | `c-t5-2-1` | `AuthorizedReview` | `adr_accepted` | `reviewed` | `linux-x86_64` | `.agents/adr/0002-grpc-contract.md` |
| `T5.2.2.1` | `c-t5-2-2-1` | `AuthorizedReview` | `dependency_approved` | `reviewed` | `linux-x86_64` | `deny.toml` |
| `T5.2.2.2` | `c-t5-2-2-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/cli/src/rest/serve/listen.rs` |
| `T5.2.2.3` | `c-t5-2-2-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/tests/rest_tls.rs` |
| `T5.2.3` | `c-t5-2-3-rest` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/tests/rest.rs` |
| `T5.2.3` | `c-t5-2-3-rest-tls` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/tests/rest_tls.rs` |
| `T5.3.1` | `c-t5-3-1` | `AuthorizedReview` | `design_aligned_with_proof` | `reviewed` | `linux-x86_64` | `crates/ctld/src/reader.rs` |
| `T5.3.2` | `c-t5-3-2-storm` | `MetricComparison` | `dispatch_tail_bounded` | `measured` | `linux-x86_64` | `bench/results/format6/read-replica-storm.tsv` |
| `T5.3.2` | `c-t5-3-2-tests` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/tests/cluster/read_replica.rs` |
| `T5.4.1` | `c-t5-4-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/node/src/shepherd/end.rs` |
| `T5.4.2` | `c-t5-4-2` | `MetricComparison` | `cancel_slo_measured` | `measured` | `linux-x86_64` | `bench/results/format6/race-cancel-slo.tsv` |
| `T6.1.1` | `c-t6-1-1` | `AuthorizedReview` | `adr_accepted` | `reviewed` | `linux-x86_64` | `.agents/adr/0003-slurm-wire-and-spank.md` |
| `T6.1.2` | `c-t6-1-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/plugin/src/lib.rs` |
| `T6.1.3` | `c-t6-1-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/tests/plugins.rs` |
| `T6.2.1.1` | `c-t6-2-1-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/src/machine/nodes.rs` |
| `T6.2.1.2` | `c-t6-2-1-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/tests/cluster/nodes.rs` |
| `T6.2.2.1` | `c-t6-2-2-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/src/machine/power.rs` |
| `T6.2.2.2` | `c-t6-2-2-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/tests/cluster/power_save.rs` |
| `T6.2.3.1` | `c-t6-2-3-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/src/machine/burst_buffer.rs` |
| `T6.2.3.2` | `c-t6-2-3-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/node/src/burst_buffer.rs` |
| `T6.2.4.1` | `c-t6-2-4-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/src/sched/license.rs` |
| `T6.2.4.2` | `c-t6-2-4-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/ctld/src/sites.rs` |
| `T6.3.1` | `c-t6-3-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/cli/src/sreport.rs` |
| `T6.3.2` | `c-t6-3-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/src/machine/scron.rs` |
| `T6.3.3` | `c-t6-3-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/src/preemption.rs` |
| `T6.3.4.1` | `c-t6-3-4-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/node/src/mpi.rs` |
| `T6.3.4.2` | `c-t6-3-4-2` | `AuthorizedReview` | `adr_accepted` | `reviewed` | `linux-x86_64` | `.agents/adr/0004-x11-and-sview.md` |
| `T6.4.1` | `c-t6-4-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/node/src/oci` |
| `T6.4.2` | `c-t6-4-2` | `RuntimeTrace` | `vm_oci_qualified` | `hardware_verified` | `root-vm` | `tests/vm/oci.sh` |
| `T6.5.1` | `c-t6-5-1` | `ArtifactCheck` | `case_passed` | `accounted` | `slurm-25-11` | `tests/slurm-diff/run.py` |
| `T6.5.2.1` | `c-t6-5-2-1` | `ArtifactCheck` | `case_passed` | `accounted` | `slurm-25-11` | `tests/slurm-diff/cases/submit-control` |
| `T6.5.2.2` | `c-t6-5-2-2` | `ArtifactCheck` | `case_passed` | `accounted` | `slurm-25-11` | `tests/slurm-diff/cases/query-accounting` |
| `T6.5.2.3` | `c-t6-5-2-3` | `ArtifactCheck` | `case_passed` | `accounted` | `slurm-25-11` | `tests/slurm-diff/report.json` |
| `T6.5.2.4` | `c-t6-5-2-4` | `MetricComparison` | `zero_unclassified_cli_diffs` | `measured` | `slurm-25-11` | `tests/slurm-diff/cases/expanded` |
| `T7.1.1` | `c-t7-1-1` | `ProofCheck` | `theorems_checked` | `formal` | `linux-x86_64` | `proof/PurrProofs/Hospitality.lean` |
| `T7.1.2` | `c-t7-1-2` | `ProofCheck` | `theorems_checked` | `formal` | `linux-x86_64` | `proof/PurrProofs/Reservations.lean` |
| `T7.1.3.1` | `c-t7-1-3-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/tests/lean_hospitality.rs` |
| `T7.1.3.2` | `c-t7-1-3-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/tests/lean_reservations.rs` |
| `T7.1.3.3` | `c-t7-1-3-3` | `ProofCheck` | `theorems_checked` | `formal` | `linux-x86_64` | `proof/README.md` |
| `T7.1.4` | `c-t7-1-4` | `AuthorizedReview` | `provider_pinned` | `reviewed` | `linux-x86_64` | `.agents/verification/policy.toml` |
| `T7.2.1` | `c-t7-2-1` | `ProofCheck` | `tlc_safe_and_mutants_killed` | `formal` | `linux-x86_64` | `proof/tla/HaFailover.tla` |
| `T7.2.2` | `c-t7-2-2` | `ProofCheck` | `tlc_safe_and_mutants_killed` | `formal` | `linux-x86_64` | `proof/tla/DynamicNodes.tla` |
| `T7.2.3` | `c-t7-2-3` | `ProofCheck` | `tlc_safe_and_mutants_killed` | `formal` | `linux-x86_64` | `proof/tla/Purr_3node.cfg` |
| `T7.2.4` | `c-t7-2-4` | `ProofCheck` | `tlc_safe_and_mutants_killed` | `formal` | `linux-x86_64` | `proof/tla/README.md` |
| `T7.3.1` | `c-t7-3-1` | `StructuralCheck` | `yaml_workflow_valid` | `structural` | `linux-x86_64` | `.github/workflows/nightly-assurance.yml` |
| `T7.3.2` | `c-t7-3-2` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `crates/core/src/sched/tests` |
| `T7.3.3` | `c-t7-3-3-selftest` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `scripts/test_guardrails_non_vacuous.py` |
| `T7.3.3` | `c-t7-3-3-strict` | `StructuralCheck` | `strict_guardrails_clean` | `structural` | `linux-x86_64` | `docs/API_AND_VERIFICATION.md` |
| `T8.1.1.1` | `c-t8-1-1-1` | `RuntimeTrace` | `vm_suites_passed` | `hardware_verified` | `root-vm` | `bench/results/vm-core-a.json` |
| `T8.1.1.2` | `c-t8-1-1-2` | `RuntimeTrace` | `vm_suites_passed` | `hardware_verified` | `root-vm` | `bench/results/vm-core-b.json` |
| `T8.1.2.1` | `c-t8-1-2-1` | `RuntimeTrace` | `vm_suites_passed` | `hardware_verified` | `root-vm` | `bench/results/vm-hw-a.json` |
| `T8.1.2.2` | `c-t8-1-2-2` | `RuntimeTrace` | `vm_suites_passed` | `hardware_verified` | `root-vm` | `bench/results/vm-hw-b.json` |
| `T8.1.3.1` | `c-t8-1-3-1` | `RuntimeTrace` | `vm_suites_passed` | `hardware_verified` | `root-vm` | `bench/results/vm-optional.json` |
| `T8.1.3.2` | `c-t8-1-3-2` | `ArtifactCheck` | `case_passed` | `accounted` | `root-vm` | `bench/results/vm-summary.json` |
| `T8.2.1` | `c-t8-2-1` | `AuthorizedReview` | `dossier_verified` | `reviewed` | `linux-x86_64` | `docs/benchmarks/slurm-comparison.md` |
| `T8.2.2` | `c-t8-2-2` | `AuthorizedReview` | `docs_consistent` | `reviewed` | `linux-x86_64` | `README.md` |
| `T8.2.3` | `c-t8-2-3` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `docs/benchmarks/link-check.json` |
| `T8.3.1.1` | `c-t8-3-1-1-clippy` | `StructuralCheck` | `clean` | `compiler_observed` | `linux-x86_64` | `Cargo.toml` |
| `T8.3.1.1` | `c-t8-3-1-1-fmt` | `StructuralCheck` | `formatted` | `format_observed` | `linux-x86_64` | `Cargo.toml` |
| `T8.3.1.2` | `c-t8-3-1-2` | `StructuralCheck` | `license_and_advisory_clean` | `structural` | `linux-x86_64` | `deny.toml` |
| `T8.3.1.3` | `c-t8-3-1-3` | `AuthorizedReview` | `changelog_complete` | `reviewed` | `linux-x86_64` | `CHANGELOG.md` |
| `T8.3.2` | `c-t8-3-2` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `.github/workflows/release.yml` |
| `T8.3.3` | `c-t8-3-3` | `AuthorizedReview` | `promotion_pr_green` | `reviewed` | `linux-x86_64` | `docs/benchmarks/release-receipt.json` |
| `T9.1.1` | `c-t9-1-1` | `MetricComparison` | `idle_baseline_captured` | `measured` | `slurm-25-11` | `bench/results/format6/idle-baseline.tsv` |
| `T9.1.2` | `c-t9-1-2` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `bench/results/format6/profile-baseline.md` |
| `T9.2.1.1` | `c-t9-2-1-1` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `bench/results/format6/rss-audit.md` |
| `T9.2.1.2` | `c-t9-2-1-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/purr/src/daemons` |
| `T9.2.1.3` | `c-t9-2-1-3` | `MetricComparison` | `footprint_target_met` | `measured` | `slurm-25-11` | `bench/results/format6/footprint-opt.tsv` |
| `T9.2.2.1` | `c-t9-2-2-1` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `bench/results/format6/binary-bloat.tsv` |
| `T9.2.2.2` | `c-t9-2-2-2` | `StructuralCheck` | `clean` | `compiler_observed` | `linux-x86_64` | `Cargo.toml` |
| `T9.2.2.3` | `c-t9-2-2-3` | `MetricComparison` | `binary_size_target_met` | `measured` | `linux-x86_64` | `bench/results/format6/binary-size.tsv` |
| `T9.3.1` | `c-t9-3-1` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/node/src/shepherd/start.rs` |
| `T9.3.2` | `c-t9-3-2` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/ctld/src/admit.rs` |
| `T9.3.3` | `c-t9-3-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/ctld/src/query.rs` |
| `T9.3.4` | `c-t9-3-4` | `MetricComparison` | `single_node_targets_met` | `measured` | `slurm-25-11` | `bench/results/format6/latency-opt.tsv` |
| `T10.1` | `c-t10-1` | `AuthorizedReview` | `design_spec_complete` | `reviewed` | `linux-x86_64` | `docs/design/format-7.md` |
| `T10.2` | `c-t10-2` | `ArtifactCheck` | `case_passed` | `accounted` | `linux-x86_64` | `crates/store/tests/store/fixture-v6` |
| `T10.3` | `c-t10-3` | `TestAccounting` | `case_passed` | `accounted` | `linux-x86_64` | `crates/store/tests/store/upgrade.rs` |
