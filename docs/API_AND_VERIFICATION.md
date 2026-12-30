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
| **Format-7 all-axes wave (columnar `QueueView`, `NOCOW` WAL, `MADV_PAGEOUT`, live HA/TLS 1.3, ecosystem & bridges)** | `VERSION = 7` (`fixture-v1..v6` verified); deduplicated `StringPool` + columnar `QueueView` projection (`7.19 ms` 10k `squeue`, `4.47x` faster than Slurm `25.11.2`); `FS_NOCOW_FL` preallocated WAL + adaptive group-commit (`3,000.8 jobs/s` durable `btrfs` NVMe burst, `0/200` lost on `kill -9`); Linux `MADV_PAGEOUT` post-startup cold-page trim preserving `GNU_RELRO` CoW fixups (`purr-daemon` `2.36 MB` empty PSS, `25.78 MB` 10k PSS); live TCP `HaClusterNode` / `HaReplicaServer` / `ReadReplica` + `HaClientPool` causal read routing (`1,160.1 q/s` 32-client storm, `6.34 ms` 16-node failover RTO); pure-safe-Rust RFC 8446 TLS 1.3 (`X25519` + `ChaCha20-Poly1305` + `Ed25519` + `HKDF-SHA256`) natively serving HTTPS on `purr rest` (`--tls-cert`/`--tls-key`); `EcosystemCoordinator` (`PowerSaveBook`, `BurstBufferBook`, `RemoteLicenseBook`, `WckeyBook`), Rust `PurrSdkClient` + zero-dep Python `PurrClient`, 5-phase out-of-process SPANK bridge (`Errno::TXTBSY`-hardened, timeout/crash isolated), rootless `srun --x11` proxy-cookie relay (`0700` + `SO_PEERCRED`), and `purr top` heatmap/HA dashboard | `crates/core/src/{queue_view.rs,machine/ecosystem.rs}`, `crates/sys/src/{nocow.rs,os.rs}`, `crates/store/src/{format.rs,writer.rs}`, `crates/ctld/src/{queue_query.rs,ha/service.rs}`, `crates/net/src/{tls13/*,retry/sdk.rs}`, `crates/plugin/src/spank_bridge.rs`, `crates/node/src/x11_relay.rs`, `crates/cli/src/{squeue/fast.rs,read_route/socket_pool.rs,rest/serve/*,srun/x11_forward.rs,top/dashboard.rs}`, `sdk/python/{purr_client.py,test_purr_client.py}` |
| **Lean 4 & TLA+ TCB** | Zero external Lake packages (`proof/lake-manifest.json`), `autoImplicit := false`, `-DwarningAsError=true`, per-theorem axiom audit (`proof/AuditRunner.lean`: **4,390 theorems, 8,597 declarations** across 69 modules, standard axioms only, incl. `Preemption.lean`, `Hospitality.lean`, `Reservations.lean`, `HaFailover.lean`, `ReadReplicaOpt.lean`, `WireAndQueueOpt.lean`, `EcosystemOpt.lean`, `ColumnarQueueOpt.lean`, `NocowGroupCommit.lean`, and `Tls13AndIsolation.lean`), `proof/check.sh` + live Stage-1 BFS/property conformance (`lean_conformance` 53/53, `lean_hospitality`, `lean_reservations`, `lean_format7_opt` 8/8, `formal_trace_conformance` 5/5, `stage1_all_axes_conformance`, `scheduler_counterexamples` 9/9, `agent::structured` 5/5, `server::flow` 1/1, `bpf::tests` 3/3; workspace `cargo test`: **2,376 passed, 0 failed, 29 ignored**; strict API guardrails: **1,481 source files, 0 errors, 0 warnings**, `40/40` non-vacuity checks; `cargo deny check` green), `proof/tla/` (**71 modules, 580 configs**, `proof/tla/check.sh quick` **585/585 passed** incl. `HaFailover` 4/4, `DynamicNodes` 4/4, `ReadReplica` 5/5, `BurstBufferPower` 6/6, `WireBatchQueue` 5/5, `NocowGroupCommit` 5/5, `LiveHaCluster` 5/5, `TlsSpankX11` 5/5, `Scron_*` 8/8, `Trigger_*` 10/10, `PreemptSuspend_*` 7/7 with all mutants `without: pass`, plus `proof/tla/tools/trace.sh` `15/15`) | `proof/lakefile.lean`, `proof/AuditRunner.lean`, `proof/PurrProofs/{Preemption,Hospitality,Reservations,HaFailover,ReadReplicaOpt,WireAndQueueOpt,EcosystemOpt,ColumnarQueueOpt,NocowGroupCommit,Tls13AndIsolation}.lean`, `crates/core/tests/lean_format7_opt.rs`, `crates/ctld/tests/formal_trace_conformance.rs`, `crates/purr/tests/stage1_all_axes_conformance.rs`, `proof/tla/{HaFailover,DynamicNodes,ReadReplica,BurstBufferPower,WireBatchQueue,NocowGroupCommit,LiveHaCluster,TlsSpankX11,Scron,Trigger,PreemptSuspend}.tla`, `proof/tla/check.sh`, `proof/tla/tools/trace.sh` |

## Verification Commands

```bash
# Run Stage 0 (guardrails, 40/40 non-vacuity self-test, seam doctor, fmt, clippy, no-default-features, shellcheck)
scripts/verify_fast.sh --stage 0

# Run Stage 1 (workspace cargo test with RUST_TEST_THREADS=4, doc tests, release NoPanicLinkGuard + TrackingAlloc + layout/seam tests, standalone crates, cargo deny)
scripts/verify_fast.sh --stage 1

# Run Stage 2 (external formal, UB, hardware, ASM, bloat, SemVer, and Lean/TLA+ capability probe)
scripts/verify_fast.sh --stage 2

# Run all stages (auto-wraps in Slurm `lease run` when `lease` is available)
scripts/verify_fast.sh --stage all

# Direct static guardrails (--strict: errors=0, warnings=0) and non-vacuity mutation self-test
python3 -B scripts/check_api_guardrails.py --strict
python3 -B scripts/test_guardrails_non_vacuous.py scripts/check_api_guardrails.py
python3 -B scripts/ecosystem_seam_doctor.py --hub .
```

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
| `DEFERRED_EXTERNAL(PHYSICAL_GPU_EXCLUSIVE)` | Exclusive idle NVIDIA GPU | Opt-in `service_lending::physical_shard_enforcement` and `tests/gpu/spare.sh` require a reserved card with no competing workloads. |
| `DEFERRED_EXTERNAL(PHYSICAL_HARDWARE_FABRICS)` | Physical InfiniBand/OpenSM, MIG-enabled GPU, CXL hotplug regions | Real PKey/RDMA enforcement, physical VRAM/RAM cross-user scrubbing, MIG/CXL hotplug, multi-host interconnects, and native macOS/Windows execution |

All `22/22` `ROOT_VM_SUITES` checks (`17/17` main suites in `bench/results/format7/vm-main-22.json` and `5/5` optional suites in `bench/results/format7/vm-optional-22.json`, including `tests/vm/run-oci.sh`, `tests/vm/tenant-fabric.sh`, `tests/vm/gpu-cleanup.sh`, `tests/vm/mig-layout.sh`, and `tests/vm/cxl.sh`) passed (`0` failures) on the Format-7 release binaries (`purr` SHA-256 `b5a36a9bf7ba00b2a7df2afff59cf06274475d624015316d431b42b66b8b87e0`, `purr-daemon` SHA-256 `a543c88958c3833b9f82517aa20554b965bc9104ac891cbd46e373963975f913`). The installer still defaults to `0.1.0`. Physical multi-host hardware qualification and production rollout are separate steps.
