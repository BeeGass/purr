# API Contracts and Verification Architecture

This document records the repository's layered static guardrails, compiler lint policy,
public/private API contracts, layout/security/seam invariants, verification entrypoints,
and explicit `DEFERRED_EXTERNAL` capability gates.

## Diagnostic Taxonomy

Every check classifies findings into four explicit tiers:

| Tier | Gate Behavior | Representative Rules |
| :--- | :--- | :--- |
| **`ERROR`** | Hard block (`exit != 0`) | `DA-STUB-MACRO`, `DA-MASK-BLANKET-ALLOW`, `DA-MASK-IGNORED-TEST`, `DA-SECRET-DEBUG`, `DA-LOCK-SWALLOW`, `API-PUB-SAFETY-DOC`, `DA-LEAN-SORRY-OR-AXIOM`, `DA-TLA-MODULE-MISMATCH`, `DA-LIC-MISSING`, `DA-DOC-HYGIENE`, `DA-PIN-DRIFT`, `DA-NAME-PLAN-ARTIFACT`, `DA-NAME-PLACEHOLDER` |
| **`WARNING`** | Hard block under `--strict` (default in `scripts/verify_fast.sh --stage 0`) | `API-PUB-MISSING-DOC`, `API-PUB-ERRORS-DOC`, `API-PUB-MUST-USE`, `API-PRIV-PANIC-CALL`, `API-PRIV-SILENT-DISCARD`, `DA-API-NON-EXHAUSTIVE`, `DA-FFI-UNSAFE-EXTERN`, `DESIGN-*`, `HW-UNMASKED-BITFIELD`, `ASM-OPTIONS-CONTRACT`, `API-PERF-*`, `DA-RS-UNTRUSTED-PREALLOC`, `DA-RS-UNBOUNDED-SPIN` |
| **`DEFERRED_EXTERNAL(<GATE_ID>)`** | Visibly distinct from `PASS` when a host binary, hardware target, or external fixture is absent | Listed below under External Gates |
| **`INFO`** | Non-blocking metrics | File counts, elapsed scan times, type sizes |

## Compiler Lints, Profiles, and Build Hygiene

- **Workspace lints (`Cargo.toml`)**: `unsafe_code = "forbid"` on every crate except `purr-sys`, plus `unsafe_op_in_unsafe_fn = "deny"`, `missing_docs = "warn"`, `unreachable_pub = "warn"`, `unused_must_use = "deny"`, `non_ascii_idents = "forbid"`, `improper_ctypes = "deny"`, `improper_ctypes_definitions = "deny"`, `unsafe_attr_outside_unsafe = "deny"`, `rustdoc::broken_intra_doc_links = "deny"`, `clippy::unwrap_used = "deny"`, `clippy::expect_used = "deny"`, `clippy::panic = "deny"`, `clippy::todo = "deny"`, `clippy::unimplemented = "deny"`, `clippy::mem_forget = "deny"`, `clippy::rc_mutex = "deny"`, and `clippy::await_holding_lock = "deny"`.
- **Test ergonomics (`clippy.toml`)**: allows `unwrap`/`expect`/`panic`/indexing/`dbg!` inside test code while enforcing stack-size (`16384`), cognitive-complexity (`30`), and argument-count (`8`) ceilings in production code.
- **Disk-safe profiles (`Cargo.toml`)**: `debug = "line-tables-only"` and `overflow-checks = true` for `dev` and `test` profiles, with `debug = false` for external dependencies.
- **Cgroup-safe test execution (`.config/nextest.toml`)**: `test-threads = 4`, `fail-fast = false`, and `slow-timeout = { period = "30s", terminate-after = 3 }`.
- **Fallback-safe compiler wrapper (`scripts/rustc-wrapper.sh`)**: uses `#!/usr/bin/env bash` (never `/bin/sh` `dash`, which strips hyphenated `CARGO_BIN_EXE_*` env vars), bypasses `clippy-driver`, and delegates to `sccache` when installed.
- **Supply chain (`deny.toml`)**: denies yanked crates, wildcard versions, unknown registries, and unknown git sources; restricts licenses to MIT/Apache-2.0/BSD/ISC/Unicode/Zlib.
- **Standalone crates**: `bench/plots`, `packaging/lua`, `packaging/windows`, `policy`, and `proof/tla/tools` declare explicit `license = "MIT"` and `rust-version = "1.96"`.

## Public API, Layout, Security, and Seam Guarantees

| Area | Mechanism | Primary Locations |
| :--- | :--- | :--- |
| **Error evolution & size pins** | `#[non_exhaustive]` on `WireError` and `StoreError`; compile-time `size_of` bounds (`WireError <= 16`, `Refusal == 1`, `StoreError <= 64`, `Options <= 16`) | `crates/net/src/wire.rs`, `crates/store/src/lib.rs`, `crates/net/tests/wire_and_token_security.rs`, `crates/store/tests/layout_and_wire_bounds.rs` |
| **Auto-trait locks** | Compile-time `Send + Sync + Unpin` assertions across core IDs, times, errors, claims, keys, and options | `crates/core/tests/layout_and_seam_invariants.rs`, `crates/net/tests/wire_and_token_security.rs`, `crates/store/tests/layout_and_wire_bounds.rs` |
| **Secret redaction & zeroization** | Redacted `Debug` on `tunnel::Key` and `ctld::Settings`; `Drop` zeroization with `black_box` + `SeqCst` compiler fence on `tunnel::Key`, `ctld::tokens::Keyring`, and `token::hmac` stack buffers | `crates/net/src/tunnel.rs`, `crates/ctld/src/tokens.rs`, `crates/ctld/src/lib.rs`, `crates/net/src/token.rs` |
| **Constant-time & JWT hardening** | Full-byte `black_box` XOR fold in `token::same`; 256-bit-flip and wrong-length signature rejection; `NumericDate` finiteness and range bounds blocking `f64 -> i64` saturation bypass; `alg`/`crit`/`exp` enforcement | `crates/net/src/token.rs`, `crates/net/tests/wire_and_token_security.rs` |
| **FFI unwind firewall & slice safety** | `AbortOnPanic` drop guard on `signal::note`, `pmix::release`, `pmix::done`, and PMIx C callbacks; zero-length & alignment guards before `std::slice::from_raw_parts`; `offset_of!` layout pins on `pmix_proc_t` | `crates/sys/src/lib.rs`, `crates/sys/src/signal.rs`, `crates/sys/src/pmix.rs`, `crates/sys/src/pmix/ffi.rs` |
| **Zero-alloc hot paths & link-time panic guard** | Re-entrancy-safe `TrackingAlloc` (`assert_no_alloc` with negative control) plus release `NoPanicLinkGuard` around `purr_sys::signal::take` and signal number translation; caller-buffer reuse check across 1,000 frame encodes | `crates/sys/tests/ffi_and_zero_alloc.rs`, `crates/net/tests/wire_and_token_security.rs` |
| **Monomorphization (`momo`) delegation** | Public generic entrypoints `hostlist::compress` and `table::fitted` delegate to `#[inline(never)]` non-generic `_inner` implementations | `crates/core/src/hostlist.rs`, `crates/cli/src/table.rs` |
| **Bounded wire framing & allocation** | `encode` / `encode_within` fail closed with `u32::MAX` instead of truncating; `Inbox::space` uses `saturating_add`; bundle unpacking checks remaining payload length and uses `try_reserve_exact`; memory probe uses `checked_shl` | `crates/net/src/wire.rs`, `crates/net/src/bundle.rs`, `crates/node/src/daemon/probes.rs` |
| **Lock-poison & watchdog hygiene** | `purr-sim` propagates `PoisonError` explicitly instead of swallowing lock failures and replaces 200 ms watchdog polling with `Condvar::wait_timeout` | `crates/sim/src/faults.rs`, `crates/sim/src/fuzz_cmd.rs` |
| **Property, BFS, lock-rank & cancellation suites** | Deterministic `SplitMix64` round-trip sweeps (`hostlist`, `Time::permits_undo`), `JobState` transition BFS, `HeldLock<LEVEL>` compile-time ascending lock-rank check, and `Poll::Pending` lexical `pin!` drop-cancellation harness | `crates/core/tests/layout_and_seam_invariants.rs` |
| **Strict C VM probes** | `tests/vm/probe.c` and `tests/vm/mig-nvml.c` compile cleanly under `gcc -Wall -Wextra -Wpedantic -Wconversion -Wsign-conversion -Wshadow -Wformat=2 -Werror -fsyntax-only` | `tests/vm/probe.c`, `tests/vm/mig-nvml.c` |
| **Git checkout fixture test** | `agent::content::tests::git_uses_tracked_bytes_only_and_rejects_dirty_work` verified with temporary clean and dirty git repositories | `crates/cli/src/agent/content/tests.rs` |
| **Zero-wire-change A10, D28, E14, E10, B24, C17 & scheduler hardening** | REST/sreport/sacctmgr/scontrol parity; `ShapeExtras`/`NodeExtras` compaction + hot-path short-circuits (`purr-sim bench`: 5/6 full-pass workloads faster than `0.1.0` in a single unpinned Slurm run); zero-copy `lookup_shared` → `OutFrame::Shared` → `Endpoint::queue_shared` + coalesced `WakeGate`/misses + array trace-amplification fix (`query_storm`: 50,000 queries in `702–731 ms`, max dispatch `4.958 ms` with 5,000 tasks + tracing); `Store::commit_urgent`, `Endpoint::queue_urgent_within` with barrier & same-`Run` FIFO guards, node-daemon `prioritize_ends`, and `CancelTelemetry`/`WriterTelemetry`; `spool` `sync_all`-before-rename + `O_NOFOLLOW`/`epoch`-xattr `gpu_scrub` + pool phase telemetry/zeroization; crash-safe `tenant_fabric` `pt-<hash>` link protocol + `trust::check` + `FabricProvider`/`IbPKeySm` contract; kernel-verified rootless OCI `sdebug --exact` | `crates/cli/src/{rest,sreport,sacctmgr,scontrol,pool}*`, `crates/core/src/{sched,tenant}.rs`, `crates/net/src/conn.rs`, `crates/store/src/{writer,lib}.rs`, `crates/ctld/src/{reader,requests,server}*`, `crates/node/src/{spool,gpu_scrub,tenant,tenant_fabric,daemon,shepherd}*`, `crates/sys/src/{spawn/debug,view/temporary}*` |
| **Format-6 / Protocol-6 wave (A10, B24)** | `VERSION = 6` / `PROTOCOL = 6` with authentic `fixture-v5` recovery test (`v1`–`v5` fixtures all pass); `DefCpuPerGPU` & partition `OverTimeLimit`; pure-UTC controller-durable `scrontab` (`ScronParameters=enable`); controller-durable `strigger` with non-root `drop_to_owner` (`setgroups` → `setresgid` → `setresuid` → `PR_SET_NO_NEW_PRIVS`, `mode & 0o6000 == 0`); reservation metadata/access/lifecycle fields (`comment`, `accounts`, `allowed_partitions`, `qos`, `features`, `no_hold_jobs_after`, `purge_comp`); dynamic single-cluster `sacctmgr add|modify|delete|show resource` licenses & `PreemptParameters=reclaim_licenses` gating; persisted `NODE_HISTORY = 6` (`nodes-*.log`) feeding `sreport cluster Utilization` (`Down`, `PLND Down`, `Planned` with exact conservation); `SubprocessCredentialRevoker` wired into `Policy::withdrawal` / `Lease::begin`; CPU-only `PreemptMode=SUSPEND,GANG` with `SchedulerTimeSlice`, `AdminWhileReleased` sticky pin, gang barrier rotation, and shepherd freeze guard; `Op::Modify` boxed `Settings` (-200 B stack/RPC size); three rooted Docker VM suites (`oci.sh`, `tenant-fabric.sh`, `gpu-cleanup.sh`) verified on Format-6 release binary (`sha256: c3dd29be417492ec979533e429eda358c473f0baf5392b4c1a951fed6fae7230`) | `crates/core/src/{scron,trigger,node_history,format,sched,machine}*`, `crates/store/src/node_history.rs`, `crates/ctld/src/{hooks,report,requests,previous}*`, `crates/cli/src/{scrontab,strigger,sacctmgr,scontrol,sreport}*`, `crates/node/src/{tenant,tenant_fabric,shepherd}*`, `crates/sys/src/user.rs`, `crates/store/tests/store/fixture-v5/` |
| **Format 7 and protocol 6** | [Store compatibility](design/format-7.md) with formats 1–6, local commit before acknowledgement and asynchronous standby replication. | [Store fixtures](../crates/store/tests/store/fixture_accounts.rs), [failover](../crates/purr/tests/daemon_cli_ha_e2e.rs) and [NVMe runs](benchmarks/slurm-comparison.md#storage-and-recovery) |
| **Job and query interfaces** | Columnar queue listings, compressed broadcast, heterogeneous placement, resizing, core reservations and live partition updates. | [Queue traffic](benchmarks/slurm-comparison.md#queue-traffic), [broadcast](../crates/purr/tests/sbcast_compress_tree.rs), [placement](../crates/purr/tests/hetjob_and_resize.rs) and [reservations](../crates/purr/tests/reservations_partitions_energy.rs) |
| **Integration interfaces** | [REST](rest.md) with TLS 1.3, `--tls-client-ca`, YAML and accounting writes. Python `PurrClient` and native Rust `ClusterClient`. | [REST tests](../crates/purr/tests/rest_enterprise_tls_yaml.rs), [Python](../sdk/python/purr_client.py), [Rust](../crates/net/src/retry/sdk.rs) and [SPANK and X11](design/slurm-bridge-adr.md) |
| **Lean 4 and TLA+** | The [recorded audit](../bench/results/format7/unconditional-gate.json) counted 4,942 theorems among 9,621 declarations. The quick and trace suite returned 588 expected verdicts including counterexamples. | [Axiom audit](../proof/AuditRunner.lean), [model checks](../proof/tla/check.sh), [conformance tests](../crates/purr/tests/stage1_unconditional_conformance.rs) and [what the numbers cover](correctness.md) |

## Verification Commands

Run `just ci` or `scripts/verify_fast.sh --stage all` from a Linux checkout.
The local Rust checks use the locked dependency graph in offline mode. Populate
the Cargo cache first, including the standalone manifests. Python 3.11 or newer
provides the TOML reader used by the release checks.

The [branch checks](../CONTRIBUTING.md#branch-checks) run the same release
tests on GitHub. `scripts/check_workflows.py` checks direct external action
references for a full commit SHA and runs `actionlint` when installed locally.
Hosted CI checks the digests of pinned actionlint and elan downloads before
running them. Both model workflows verify the TLA+ jar before executing it.

The package checker reads the last **published** version from the committed
checksums. Run `python3 -B scripts/pin_release_manifests.py --verify-no-unpinned`
to compare the package recipes with those files. Pass `--version 0.2.2` to
require that specific release. The offline check catches mismatched recipes.
It cannot establish the provenance of the checksum files themselves.

| Command | What runs |
|---|---|
| `just verify 0` | Strict API guardrails and mutation fixtures, seam checks, workflow and promotion policy, release manifest pins and note rendering, simulation range tests, installer checks, formatting, Clippy and a build without default features. ShellCheck runs when installed. |
| `just verify 1` | The Rust workspace suite including doctests once, release-mode allocation and layout checks, standalone crates including the PMI shim, Python SDK tests and distribution builds. Cargo Deny runs when installed. |
| `just verify 2` | A local inventory of optional tools. Availability alone gives no proof, model or hardware result. |
| `just test-modes` | Run the Linux package suite serially with disk, crash and fast requested. A missing user systemd session or a filtered suite fails this check. HA still uses disk. |
| `just bench-slurm` | Build and compare with stock and tuned Slurm in Docker. By default the allocation is eight CPUs, 14 GiB and eight hours. Add a scenario name to select one workload. |
| `just controllers` | Run six candidate policies on 50 seeds with six CPUs, 12 GiB and a one-hour limit. `just controllers full` and `quick` run the full or smoke version of the earlier 19-policy study. |
| `just controller-gate` | Re-evaluate the [deployment criteria](controller-confirmation.md). The archived study correctly returns 1 because both candidates missed the gate. |

Without `just`, pass the same stage number to `scripts/verify_fast.sh --stage`.
For the full Lean, TLA+, simulation and VM checks, use `just prove`, `just model`,
`just simulate` and `just vm` separately. The hosted platform matrix also exercises
operating systems and architectures that one local run cannot cover.

The verification script and build recipes use `purr run` when the CLI is on
`PATH`. An existing `SLURM_JOB_ID` or `PURR_JOB_ID` keeps the work in its current
allocation. Stage 2 alone does not submit a job. A failed submission stops the
check. On Manifold the scheduler is required and each submission requests one
GPU shard by default. Other hosts request CPU and memory only or run directly
when the CLI is absent.

```bash
VERIFY_CPUS=8 VERIFY_MEM=16G VERIFY_TIME=1h just ci
```

The default allocation is four CPUs, 8 GiB and 30 minutes. The model recipe
defaults to eight CPUs, 16 GiB and six hours. It runs up to three configurations
at once with a 3 GiB heap per JVM, two workers per slow exhaustive search and
two concurrent trace checks. The three-node case alone can use five hours.
Each simulation command defaults
to two hours. `VERIFY_SHARDS` sets the shard count on Manifold.
`VERIFY_TEST_THREADS` controls Rust test concurrency, which defaults to four.
`VERIFY_MIN_FREE_GB` sets the build and temporary directory space check,
which defaults to 5 GiB.

### Slurm performance checks

Stage 0 exercises the offline comparison rules. The separate **Slurm
performance** workflow runs on relevant pull requests to `dev` and `main`
and can also be started manually. It covers the scheduler, controller,
store, node, daemon startup, benchmark files, workspace Cargo manifest
and lockfile, and the performance workflow. It runs independently of the
18-job CI suite and its promotion checks.

Each of the nine comparisons keeps its own measurements on a single
runner. A slower observation fails the comparison even if other jobs
improve. An invalid run cannot establish a winner. Open the job summary
and download its artifact to [replay the verdict](../bench/README.md#test-against-stock-and-tuned-slurm).
Keep the first failure when repeating a noisy experiment.

### How push CI works

Run the complete **CI** suite before merging to `dev`. A promotion to `main`
can reuse that result after GitHub verifies the public files. The `scope` job
records the decision in its summary. A separate push checks each squash.

| Event | What runs |
|---|---|
| PR to `dev`, manual **CI** dispatch, or Wednesday at 01:17 UTC on the default branch | `full` runs both Linux architectures, macOS, Windows, WSL, Lean, the PR model suite, simulations and the other required checks. |
| Exact public promotion PR | `promotion` runs release integrity, current dependency and licence checks, a Linux build, CLI and private-controller smoke tests. The title, ancestry and excluded-path checks remain mandatory. |
| Proven squash on `dev` or `main` | `verified` runs release integrity, the Linux build and smoke tests, and fresh simulations. |
| All other cases, including changes to workflows or the verification policy | `full`. An unexpected skip or an invalid mode fails `green`. |

For either shorter run, `scripts/ci_scope.py` must find one merged `dev` PR
in this repository, one successful CI run for its head and all 18 successful
jobs from the same attempt. The merge SHA in the run name identifies the
tested tree. Its parents must be the previous `dev` tip and the PR head. Its
tree must match the squash exactly.

On `main`, the promotion commit must name the current `dev` tip in exactly
one full-length `Promoted-Dev-Commit` trailer. Its parent must be the previous
`main` tip. The PR head and proposed merge must have the same tree. The
verifier compares raw Git entries including names, modes and object IDs.
Only the five existing top-level development paths can be omitted for reuse.
Directory IDs cover all nested content. The push repeats the comparison on
the actual squash and independently looks up the original full `dev` run.
A moved tip, missing metadata, partial rerun, timeout or content change
requires full CI. An invalid promotion still fails the independent policy checks.

Each simulation shard runs 12,500 fault histories and 750 fuzz histories.
Ordinary runs use four shards. A verified promotion moves its four shards
off the merge path. Every `main` push runs eight shards with fresh ranges,
including on fallback. A normal PR, `dev` push, promotion and `main` push
therefore cover 200,000 fault histories and 12,000 fuzz histories in total.
The independent **Models** workflow retains its Sunday 03:17 UTC schedule
and manual pre-release checks.

Open `scope` to inspect the PR, run, attempt and tree. Use **Actions → CI →
Run workflow** on either branch to force full CI. Run the offline fixtures
with `python3 -B scripts/test_ci_scope.py`.

## External Gates

Optional external verifiers that are absent from a given host environment are reported explicitly
as `DEFERRED_EXTERNAL(<GATE_ID>)` by `scripts/verify_fast.sh --stage 2` rather than hidden inside
a plain pass summary.

| Gate ID | Tool / Requirement | Scope |
| :--- | :--- | :--- |
| `DEFERRED_EXTERNAL(CARGO_KANI)` | `cargo-kani` | `#[cfg(kani)]` symbolic proofs in `crates/core/tests/layout_and_seam_invariants.rs` (`proof_bundle_fits_respects_ceilings`, `proof_undo_window_rejects_none_and_rollback`) |
| `DEFERRED_EXTERNAL(CARGO_CAREFUL)` | `cargo-careful` | Strict std/core UB & alignment checks |
| `DEFERRED_EXTERNAL(CARGO_MUTANTS)` | `cargo-mutants` | Mutation testing adequacy sweep |
| `DEFERRED_EXTERNAL(CARGO_AUDITABLE)` | `cargo-auditable` | Embedded `.dep-v0` release binary SBOM |
| `DEFERRED_EXTERNAL(CARGO_SEMVER_CHECKS)` | `cargo-semver-checks` | Public crate SemVer compatibility diff |
| `DEFERRED_EXTERNAL(VALGRIND_CTGRIND)` | `valgrind` | Dynamic constant-time taint analysis on `token::same` |
| `DEFERRED_EXTERNAL(FLUX)` | `cargo-flux` | Liquid refinement type checking |
| `DEFERRED_EXTERNAL(CARGO_NO_PANIC)` | `cargo-no-panic` | Proc-macro panic-freedom checks beyond `NoPanicLinkGuard` |
| `DEFERRED_EXTERNAL(CARGO_SHOW_ASM)` | `cargo-asm` | Symbol-level disassembly snapshots |
| `DEFERRED_EXTERNAL(LLVM_MCA)` | `llvm-mca` | Execution-port pipeline simulation |
| `DEFERRED_EXTERNAL(CARGO_LLVM_LINES)` | `cargo-llvm-lines` | Generic monomorphization IR line counts |
| `DEFERRED_EXTERNAL(GUNGRAUN)` | `gungraun` | Callgrind deterministic instruction-count gates |
| `DEFERRED_EXTERNAL(CLANG_TIDY)` | `clang-tidy` | Static analysis on `tests/mpi/mpicheck.c`, `tests/vm/probe.c`, `tests/vm/mig-nvml.c` |
| `DEFERRED_EXTERNAL(LEAN4CHECKER)` | `lean4checker` | Independent fresh-kernel `.olean` replay over `proof/` |
| `DEFERRED_EXTERNAL(PHYSICAL_GPU_EXCLUSIVE)` | Zero-stranger dedicated whole GPU | Shard VRAM OOM enforcement, idle reclamation, cooperative lending (`99.33%` owner retention), NVML device delta (`821,880 mJ`, zero charged to this job), and CUDA benchmarks vs Slurm `25.11.2` passed on physical RTX PRO 6000 Blackwell (`bench/results/format7/physical-gpu-rtx6000.json`, `4/4`). Destructive whole-card VRAM sanitization tests require a dedicated card with zero co-resident desktop processes. |
| `DEFERRED_EXTERNAL(PHYSICAL_HARDWARE_FABRICS)` | Physical InfiniBand/OpenSM, MIG-enabled GPU, CXL hotplug regions | Real PKey/RDMA enforcement, physical VRAM/RAM cross-user scrubbing, MIG/CXL hotplug, multi-host interconnects, and native macOS/Windows execution |

All `22/22` `ROOT_VM_SUITES` checks (`17/17` main suites in `bench/results/format7/vm-main-r12.json` and `5/5` optional suites in `bench/results/format7/vm-optional-r12.json`, including `tests/vm/run-oci.sh`, `tests/vm/tenant-fabric.sh`, `tests/vm/gpu-cleanup.sh`, `tests/vm/mig-layout.sh`, and `tests/vm/cxl.sh`) passed (`0` failures) on the Format-7 Revision-12 release binaries (`purr` `9,851,008` B, SHA-256 `d8e3c5a729f7b7c9afa4182b2009119e0507e5bb42574deda4562e8c16ed3f9b`; `purr-daemon` `6,490,120` B, SHA-256 `d28f5bce948a3ab142f35ea5c74f23ed495a70e96caf6a74962e4b4343e7263c`; full 14-gate receipt in `bench/results/format7/unconditional-gate.json`). These results predate 0.2.1. Physical multi-chassis rack qualification and production rollout are separate steps.

The [0.2.1 migration checks](migration-from-slurm.md#what-the-tests-cover) use
synthetic accounting records and installer fixtures. They cover offline import,
history lookup, store selection and selected backup failures.
