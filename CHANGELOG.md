# Changelog

Versions follow [semantic versioning](https://semver.org). Until 1.0, a minor version may change
how something behaves; what it stores stays readable for every later version.

## 0.2.2 (2027-01-01) — Parallel broadcasts, quorum replication and job accounting

**Send a file once to a tree of workers, choose when a replicated controller
can acknowledge a write, and get a consistent result when a guest times out.**
This patch keeps **store format 7 and protocol 6**. Existing purr sites can
upgrade in place after taking a backup.

**[PR #16 — Performance improvements and benchmark results](https://github.com/BeeGass/purr/pull/16)**
compares launch times, file transfers, queue throughput, memory use and
failover across the two development builds.

### What changes for users

| Task | Change in 0.2.2 |
|---|---|
| Distribute inputs | `sbcast` prepares file chunks once and sends them through a relay tree. The default fan-out is 16. Use `--compress=lz4` to compress blocks when it saves space. |
| Launch work | Connections can be prepared in parallel. Nodes reuse hardware discovery within a boot and skip unnecessary GPU probes on CPU-only configurations. |
| Interpret a guest's result | Fixes the [v0.2.1 reporting issue](https://github.com/BeeGass/purr/releases/tag/v0.2.1). A yield acknowledgement can no longer mask a peer's timeout. A spontaneous client loss still counts as a cancellation when it arrives first. |
| Account for shared GPUs | A warm meter avoids repeated startup work. Energy attribution is bounded by observed device energy and discounts unrelated work and late arrivals. |

### Controller durability

The write-ahead log uses a durable positional write where supported, with
a write-and-sync fallback. The [replication bridge](docs/design/format-7.md#what-survives-a-controller-failure)
wakes on commits. The default `async` mode acknowledges a local commit, so
a standby can still lag after sudden loss of the primary disk.

With an active bridge and replication peers, `PURR_HA_SYNC_MODE=quorum` waits
for replication before acknowledging a write. A missing or replaced store,
an incomplete scan or an unreadable log cannot confirm a new write. A later
complete scan can let work proceed. A timeout does not undo local log bytes.
Check the queue and accounting before resubmitting an uncertain job.

### Upgrade and verify

1. [Back up the controller state](docs/operations.md#disks-and-backups) and retain the previous package and configuration.
2. [Upgrade the controller and nodes](docs/installation.md#upgrades). During a mixed-version rollout, use `sbcast --treewidth=off` until every forwarding node and job shepherd supports the relay operation.
3. Run `purr version`, `purr doctor` and `purr queue`. Verify a known job with `sacct`. Existing purr deployments do not need either Slurm migration installer.

### Measurements and verification

The [64-node comparison](docs/benchmarks/slurm-comparison.md#clusters-and-mpi)
ran 64 node daemons on one Linux host. These are median times from the
recorded development builds.

| Workload | Revision 12 | Revision 13 | Speedup |
|---|---:|---:|---:|
| Launch 64 ranks with `srun` | 136.16 ms | 63.16 ms | **2.16×** |
| Broadcast 1 MiB with `sbcast`, fan-out 8 | 134.56 ms | 26.49 ms | **5.08×** |

At the new default fan-out of 16, the broadcast took **26.16 ms**.
Performance across physical network links can differ. Physical CUDA
measurements remain from Revision 12.

The [verification guide](docs/correctness.md) covers real controller tests,
Lean comparisons and TLA+ counterexamples. CI now checks complete model
inventories across parallel runners and verifies the release payload against
the published file list. Both previously failing simulation histories are
permanent regression tests.

## 0.2.1 (2026-12-31) — Slurm migration and history import

**Try purr alongside Slurm, or bring your job history with you when you switch.**
This release adds two Linux installers and an offline accounting importer.
Existing purr sites keep **store format 7 and protocol 6**.

### Choose a migration path

| Goal | What to use |
|---|---|
| Try one workload | [Side-by-side installation](docs/installation.md#side-by-side-trials-and-automated-cutover) gives purr its own queue and command directory. Use `with-purr sbatch train.sh` while `sbatch` still targets Slurm. |
| Move a controller | The [transition guide](docs/migration-from-slurm.md#transfer-a-slurm-site) covers draining jobs, exporting accounting, restoring supported accounts and schedules, and mapping waiting jobs to their new IDs. |
| Import history only | [`purr import-slurm`](docs/migration-from-slurm.md#rehearse-the-history-import) reads a headed `sacct -P` file. It keeps historical job IDs and batch and numbered steps. Repeating the import skips existing IDs. |

### Upgrade and recovery

For an existing purr deployment, [back up the state directory](docs/operations.md#disks-and-backups),
upgrade the package, then check `purr version`, `purr doctor` and `purr queue`.
There is no need to run either migration installer for a purr upgrade.

For a Slurm migration, rehearse on a copy first. Stop the target controller
before importing history. Keep the original output files accessible for
`purr logs` and compare the restored accounts, reservations and jobs against
the archive. Leave `--purge-slurm` off while you verify the cutover.

### Documentation and measurements

The [new plots](docs/benchmarks/slurm-comparison.md) compare launch times,
queue reads, GPU sharing and storage durability with Slurm 25.11.2. They use
the previously recorded Format 7 runs. The [comparison](docs/benchmarks/slurm-comparison.md)
identifies the builds and sample sizes, including the 64 node daemons on one host.
New diagrams show [dispatch](docs/design/architecture.md#shape),
[standby recovery](docs/design/format-7.md#what-survives-a-controller-failure)
and [Slurm data transfer](docs/migration-from-slurm.md#transfer-a-slurm-site).

### Reliability checks

- The simulator now checks licence reservations in grant order and remembers
  successful outcomes for consumers that were already queued before a producer
  was requeued. These corrections affect the simulator's observations. The
  scheduler's admission and dependency rules are unchanged.
- Simulation jobs run in parallel with reproducible, non-overlapping seed ranges.
  Failed ranges retain their command lines and logs. The release pipeline also
  checks that each platform package and installer is present before publication.

## 0.2.0 (2026-12-30)

- Expanded multi-architecture release packaging, pinned per-OS package manager manifests, and user quality-of-life commands:
  - Added [26 downloadable packages and archives](https://github.com/BeeGass/purr/releases/tag/v0.2.0) across Linux `x86_64` and `aarch64` (`glibc >= 2.28` `.deb`, `.rpm`, Arch `.pkg.tar.zst`, `.tar.gz`), static `musl` archives + native Alpine `.apk` (`x86_64` and `aarch64`), IBM POWER `ppc64le` and RISC-V `riscv64` (`.deb`, `.rpm`, `.tar.gz`), macOS Universal2 + Apple Silicon `arm64` + Intel `x86_64` archives, Windows `x86_64` + `arm64` WSL 2 launcher `.zip` archives, multi-arch `ghcr.io/beegass/purr:0.2.0` (`linux/amd64`, `linux/arm64`), and zero-dependency Python `purr_client-0.2.0` wheel/sdist.
  - Added pinned per-OS package manager manifests verified by `scripts/pin_release_manifests.py`: macOS/Linux Homebrew source (`HomebrewFormula/purr.rb`) and prebuilt binary (`HomebrewFormula/purr-bin.rb`) formulas, Windows Scoop (`packaging/scoop/purr.json`) and WinGet (`packaging/winget/BeeGass.purr*.yaml`), Nix flake/derivation (`packaging/nix/{flake,package}.nix`), Arch AUR (`packaging/arch/PKGBUILD` and `PKGBUILD.bin`), Alpine (`packaging/alpine/APKBUILD`), Fedora/RHEL RPM (`packaging/rpm/purr.spec`), and a 3-node Docker Compose cluster (`packaging/container/compose.yaml`).
  - Added `purr doctor` (`purr --json doctor` and `purr doctor --strict` readiness diagnostics across cgroup v2, systemd, configuration, key permissions, Slurm command links, GPUs/PMI, and live controller socket), `purr init` (`--mode=single|cluster|client` `slurm.conf` and `purr.conf` generator), `purr completions <bash|zsh|fish|powershell>`, `purr(1)` manpage, dedicated `purr-ctld.service` unit, `install.ps1 -Uninstall`, and `CITATION.cff`.

- Completed Format-7 Revision-12 end-to-end daemon, CLI, formal, and hardware
  qualification wave (`docs/benchmarks/slurm-comparison.md`,
  `bench/results/format7/unconditional-gate.json`):
  - **Live controller HA & transparent CLI failover**: wired `DaemonHaBridge`
    (`PHAR`/`PHSF` TCP WAL replication across separate controller `state_dir`s,
    `crates/ctld/src/ha/daemon_bridge.rs`), deferred standby `SlurmctldPort`
    Noise-TCP listener binding until promotion
    (`crates/purr/src/daemons/{ha_boot.rs,roles.rs}`), and transparent
    multi-`SlurmctldHost` CLI retry (`crates/cli/src/read_route/ctl_failover.rs`,
    `daemon_cli_ha_e2e`).
  - **Live `srun --x11`, 5-phase `plugstack.conf` SPANK, and Format-7 durable
    ecosystem**: multiplexed X11 streams over the live step protocol with
    deferred proxy-cookie validation (`crates/node/src/shepherd/x11_mux.rs`,
    `srun_x11_live_e2e`); wired `plugstack.conf` + `--spank-*` 5-phase
    out-of-process [SPANK hooks](docs/design/slurm-bridge-adr.md#spank-hooks) into `purr-node` shepherd
    (`crates/node/src/shepherd/spank_hooks.rs`, `spank_live_daemon_e2e`); and
    persisted `--wckey`, `--bb`/`--bbf` (`StageOutFailed` teardown fence),
    `scontrol show bbstat|burstbuffer|power`, and `sreport` wckey reports in
    Format-7 WAL (`crates/ctld/src/ecosystem_live.rs`,
    `ecosystem_live_daemon_e2e`).
  - **`HetJob` `:`, live `NumNodes=` resize, `CoreCnt=` reservations, live
    `PartitionName=` updates, LZ4 K-ary `sbcast`, `libpmi` shims, enterprise
    mTLS/YAML REST, and RAPL/NVML energy**: added `sbatch :` / `#SBATCH hetjob`
    / `salloc :` / `srun :` (`--het-group`) atomic placement and live
    `scontrol update JobId=<id> NumNodes=<N>` pending + running shrink/expand
    (`hetjob_and_resize`); sub-node `CoreCnt=` reservations, `Accounts=` ACLs,
    comma-separated `--reservation=a,b` fallback lists, live
    `scontrol update PartitionName=<p>`, `PriorityWeightTRES` license weights,
    and demand-sampled `/sys/class/powercap` RAPL + NVML energy accounting
    (`reservations_partitions_energy`); pure-safe-Rust LZ4
    `sbcast --compress --treewidth=K` / `srun --bcast` + `BcastExclude`
    (`sbcast_compress_tree`); clean-room `packaging/pmi` (`libpmi.so` /
    `libpmi2.so`) C ABI shims (`libpmi_shim`); and pure-safe-Rust TLS 1.3
    `TLS_AES_256_GCM_SHA384` + `rsa_pss_rsae_sha256` + `--tls-client-ca` mTLS +
    YAML + selected `/slurmdb/` `POST`/`DELETE` mutations
    (`rest_enterprise_tls_yaml`).
  - **Formal verification & head-to-head qualification vs Slurm `25.11.2`**:
    verified `Lz4AndTreeBcast.lean`, `HetJobResizeAndResv.lean`, and
    `MtlsX11AndDaemonHa.lean` (**`4,942` Lean 4 theorems / `9,621` declarations**, standard axioms only) plus
    `StepX11AndSpankLive.tla`, `HetJobResizeAndEcosystem.tla`, and
    `DaemonHaCliFailover.tla` (**`74` TLA+ modules / `588/588` quick + live
    `Trace_rts*` trace checks**); **2,362 workspace tests passed, 29 ignored** +
    `stage1_unconditional_conformance` (`8/8`), **`208/208` Slurm `25.11.2`
    differential CLI cases** (`185` exact, `23` deliberate diffs, `0`
    unclassified), **`92/92` 3-distro real MPI checks** (`6.67x` faster 4-node
    16-rank PMI-2 collective startup: `20.95 ms` vs `139.63 ms`), **physical
    RTX PRO 6000 Blackwell GPU qualification** (`4/4` checks, `6.00x` vs
    whole-GPU & `1.20x` vs unenforced Slurm shards on `4 × 1 GiB` CUDA,
    `99.33%` owner throughput with guests frozen, `821,880 mJ` device delta with zero charged to the job), **physical `btrfs`
    NVMe** (`3.26 ms` `qd=1` `fdatasync`, `2,891.3 jobs/s` burst, `2.22x`
    faster 1k-job makespan, `0/200` lost on `SIGKILL` vs `200/200` in Slurm),
    **64 node daemons on one host** (`136.16 ms` vs `1,773.71 ms` =
    `13.03x` faster `srun -N64 -n64`, `6,084.0 vs 2,061.1 q/s` = `2.95x`
    `squeue`, `49.28 vs 107.89 MB` PSS, `180.3 ms` `SIGKILL` failover RTO), and
    **`22/22` root VM suites** (`0` failures; `purr` `9.85 MB`, `purr-daemon`
    `6.49 MB`, `0` strict guardrail errors/warnings across `1,523` files).
- Added deduplicated `StringPool` + columnar `QueueView` wire projection
  (`crates/core/src/queue_view.rs`, `crates/ctld/src/queue_query.rs`,
  `crates/cli/src/squeue/fast.rs`) with dual-generation `(state_gen,
  planned_gen)` cached frames, cutting 10,000-job `squeue` listing p50 from
  `36.94 ms` down to `7.19 ms` (`min = 6.57 ms`, `-l` `7.83 ms`, sorted
  `7.12 ms`) — `4.13x–4.47x` faster than tuned Slurm `25.11.2` (`30.70–32.37 ms`).
- Added Linux `FS_NOCOW_FL` (`FS_IOC_SETFLAGS`) preallocated WAL segments and
  adaptive group-commit coalescing (`crates/sys/src/nocow.rs`,
  `crates/store/src/{format.rs,writer.rs}`), sustaining `3,000.8` durable
  `fdatasync` jobs/s (`0.333 s` for 1,000 jobs) on physical `btrfs` NVMe with
  `0 / 200` lost jobs under `kill -9` (vs `100 / 100` lost in non-fsynced Slurm
  `25.11.2`), plus non-destructive Linux `MADV_PAGEOUT` post-startup cold-page
  reclamation (`crates/sys/src/os.rs`, preserving `GNU_RELRO` CoW fixups).
  The [earlier footprint run](docs/benchmarks/slurm-comparison.md#memory)
  recorded `purr-daemon` PSS of 2.36 MiB with an empty queue and
  25.78 MiB at 10,000 jobs. The later revision 12 standalone check
  recorded 4.96 MiB with an empty queue.
- Wired live TCP `HaClusterNode`, `HaReplicaServer`, and `ReadReplica` listeners
  (`crates/conf/src/settings/ha.rs`, `crates/ctld/src/ha/service.rs`) plus
  `HaClientPool` causal `min_seq` read routing and automatic `NotLeader`
  failover (`crates/cli/src/read_route/socket_pool.rs`): sustains `1,160.1 q/s`
  under a 32-client × 5,000-job storm (`1.83x` Slurm's `635.5 q/s`) with loaded
  `sbatch` `0.96 ms` vs `161.12 ms` (`167.8x` faster) and loaded `srun`
  `2.30 ms` vs `416.24 ms` (`181.0x` faster), and scales across a 16-node live
  Noise-TCP daemon cluster with `4.85x` faster gang batch drain (`0.052 s` vs
  `0.253 s`) and `6.34 ms` zero-loss active controller failover RTO.
- Added zero-C-dependency pure-safe-Rust RFC 8446 TLS 1.3 (`X25519` +
  `ChaCha20-Poly1305` + `Ed25519` + `HKDF-SHA256`, `crates/net/src/tls13/`) and
  native HTTPS serving on `purr rest` / `slurmrestd` (`--tls-cert`,
  `--tls-key`, verified with system `curl --tlsv1.3`).
- Wired `EcosystemCoordinator` (`crates/core/src/machine/ecosystem.rs`,
  `scontrol show bbstat|burstbuffer|power`, `sacctmgr` remote `resource`),
  typed Rust `PurrSdkClient` (`crates/net/src/retry/sdk.rs`) and zero-dependency
  Python `PurrClient` (`sdk/python/purr_client.py`), 5-phase out-of-process
  JSON-over-stdio SPANK plugin bridge (`crates/plugin/src/spank_bridge.rs`),
  rootless per-job proxy-cookie `srun --x11` forwarding
  (`crates/node/src/x11_relay.rs`, `crates/cli/src/srun/x11_forward.rs`), and
  rich SSH-friendly `purr top` partition/node/GPU/MIG heatmap + HA status
  dashboard (`crates/cli/src/top/dashboard.rs`).
- Formally verified all new optimizations, socket protocols, TLS 1.3 transcript
  / nonce invariants, SPANK fault isolation, and X11 proxy-cookie isolation in
  Lean 4 (`ColumnarQueueOpt.lean`, `NocowGroupCommit.lean`,
  `Tls13AndIsolation.lean` — **`4,390` audited theorems / `8,597` declarations**
  across `69` modules, standard axioms only), TLA+ (`NocowGroupCommit.tla`,
  `LiveHaCluster.tla`, `TlsSpankX11.tla` — **`71` modules / `585/585` quick
  checks green**), live Stage-1 Rust conformance
  (`crates/purr/tests/stage1_all_axes_conformance.rs`; **`2,376` workspace tests
  passed, `0` failed**), **`137/137` differential CLI cases** (`132` exact
  matches, `5` deliberate diffs, `0` unclassified diffs), and **`22/22`
  Format-7 root VM suites** (`17/17` main + `5/5` optional, `0` failures).
- Split slim `purr-daemon` binary (`crates/purr/src/bin/purr-daemon.rs`,
  `5,997,320` bytes stripped / `6.00 MB` vs `8.90 MB` full `purr` and `16.36 MB`
  Format-6 baseline) and trimmed the `720 kB` preallocated store channel
  (`QUEUE = 512` boxed batches) + lazy `reader`/`remove` worker threads
  (`512 KiB` stacks), cutting `RssAnon` by `-42.7%` to `796 kB`, empty-queue
  PSS to `5.3 MB` (`5,524 kB`, `0.1` wakeups/s, `0%` CPU — `-30.3%` below
  Slurm 25.11.2 tuned's `7.6 MB` at `130.8` wakeups/s), and 10k-job queue PSS
  to `29.4 MB` (`< 30.0 MB` target met, `2.86x` below Slurm's `84.1 MB`), while
  5-round alternating `tmpfs` benchmarks verify `srun true` p50 `2.400 ms` vs
  `26.800 ms` (`11.17x` faster), 1,000-job array burst `0.566 s` vs `8.252 s`
  (`14.59x` faster), and 16-asker read-storm loaded `srun` `16.33 ms` vs
  `1,005.01 ms` (`61.5x` faster).
- Unified remaining raw `postcard::to_stdvec` callers in `purr-net` and
  `purr-node` onto the single `Bounded` wire flavor (`encode_raw_within`,
  `to_vec_within`).
- Optimized 10k-job `squeue` listing path: raised zero-copy `owe_shared_frame`
  cap to `4 MiB`, enabled `ReadBatch` snapshot reuse when `cx.planned ==
  sched.planned()`, preallocated `query::jobs` output vectors, and eliminated
  per-cell heap allocations in `squeue` sorting and table rendering
  (`Layout::line_with`, `partitions_cow`, printable-ASCII `text::safe` fast
  path, and single-pass inline `[SortKey; 3]` lexical sorting).
- Added HA replication, redirect, read-replica, and ecosystem parity modules:
  SHA-256 authenticated `AppendEntries`/`AppendAck`/`InstallSnapshot` wire RPCs
  (`purr_net::ha_rpc`), bounded `NotLeader` redirect tracker (`purr_net::retry`),
  deterministic election/heartbeat/witness runtime (`purr_ctld::ha::runtime`),
  end-to-end HA failover/partition/fencing suites (`ha_kill9`, `ha_partition`,
  `ha_fencing`, `ha_failover`), lock-free `ReadReplica` barrier snapshots
  (`purr_ctld::replica`) and `ReadRouter` client fallback (`purr_cli::read_route`),
  `PowerSaveBook` (`purr_core::machine::power_save`), `BurstBufferBook` + node
  hook runner with `StageOutFailed` teardown fencing
  (`purr_core::machine::burst_buffer`, `purr_node::burst_buffer`),
  `RemoteLicenseBook` (`purr_core::sched::remote_license`), `WckeyBook` +
  `sreport::wckey` formatters (`purr_core::acct::wckey`,
  `purr_cli::sreport::wckey`), `scontrol show daemons` & `scontrol show aliases`,
  clean-room ABI/wire/SPANK scoping ADR (`docs/design/slurm-bridge-adr.md`), and
  operator migration guide (`docs/migration-from-slurm.md`).
- Expanded `tests/slurm-diff/` against Slurm 25.11.2 from `64` to `105` cases
  (`100` exact matches, `5` deliberate diffs, `0` unclassified diffs).
- Formally verified Format-7 HA, read replicas, wire/store/CLI optimizations,
  and ecosystem state machines in Lean 4 (`v4.37.1`, zero Mathlib,
  `-DwarningAsError=true`) and TLA+ (`v1.8.0`): added `HaFailover.lean`,
  `ReadReplicaOpt.lean`, `WireAndQueueOpt.lean`, and `EcosystemOpt.lean`
  (**`3,998` audited theorems / `7,626` declarations**, standard axioms only),
  added `ReadReplica.tla` (`5/5`), `BurstBufferPower.tla` (`6/6`), and
  `WireBatchQueue.tla` (`5/5`) (**`68` TLA+ modules / `565` `.cfg` files,
  `570/570` quick suite checks green**), and added live Rust Stage-1 exhaustive
  BFS + property conformance suites (`lean_format7_opt`,
  `formal_trace_conformance`; **`2,100` workspace tests passed, `0` failed**,
  `check_api_guardrails.py --strict` `0` errors / `0` warnings across `1,438`
  files).
- Format-7 store evolution (`docs/design/format-7.md`, `VERSION = 7` with
  `since_7`/`before_7` append-only compatibility and authentic `fixture-v6`
  recovery test): reads Formats 1–6 verbatim (`fixture-v1..v6` verified).
- Configurable `ShepherdGraceFloor` (`0..=60s`, default `5s` preserved) in
  `NodeParams`, `purr-conf`, and `purr-node`'s shepherd shutdown path.
- Zero-I/O `CRON_TZ` support for `scrontab` with POSIX/IANA DST spring-forward
  gap skipping and fall-back single-fire semantics.
- Added Format-7 HA and dynamic-node foundation modules: dynamic node lifecycle
  model (`purr_core::dynamic_nodes`, `State::dynamic_nodes`,
  `Event::DynamicNode`), replicated WAL frame envelope/quorum/truncation floor
  (`purr_store::ha`), leader election/witness arbiter/lease state machine
  (`purr_ctld::ha`), and durable node-daemon epoch fence (`LeaderFence` checked
  at `CtlMsg::Welcome`).
- Unified framed `postcard` encoding in `purr-net` onto the single `Bounded`
  flavor and set release `opt-level = "z"`, shrinking the stripped `purr`
  binary from `16.36 MB` to `8.91 MB` (`-45.5%`), empty PSS from `9.7 MB` to
  `7.9 MB` (`0.1` wakeups/s), 10k-job queue PSS from `34.1 MB` to `31.1 MB`,
  `srun true` p50 from `4.85–5.24 ms` to `2.38 ms` (`11.2x` faster than Slurm
  25.11.2 tuned), and 1,000-job burst from `1.98–2.11 s` to `0.330–0.490 s`
  (`8.3x–13.8x` faster than Slurm 25.11.2 tuned). Results stored under
  `bench/results/format7/`.
- Wired `Hospitality.lean` and `Reservations.lean` into `proof/Conform/Main.lean`
  (with `chosen.reverse` matching Rust's oldest-to-newest eviction pruning) and
  added live Rust conformance tests `lean_hospitality` and `lean_reservations`.
- Expanded `tests/slurm-diff/` against Slurm 25.11.2 from `16` to `64` cases
  (`60` exact matches, `4` deliberate diffs, `0` unclassified diffs).
- Fixed node tunnel startup race (`NodeOptions::ready`) where a node could
  register before binding its tunnel port and cause `UnexpectedEof` during
  cancellation forwarding (`cancel_tree`), plus returning an explicit refusal
  instead of silent EOF in `hand_over` when a run has no live shepherd.
- Fixed loaded-CPU race in `batch.rs` freeze test (`limit = 5s` pre-freeze
  headroom while keeping the post-thaw `2s` runtime assertion unchanged).
- Raised preemption and checkpoint-defragmentation candidate limit from `64`
  to `256` (`purr_core::preemption::MAX_CANDIDATES`) with regression tests for
  `65..=256`, overflow refusal, and non-monotone placement refusal.
- Added bounded single-retry delivery and cumulative `delivered`/`retried`/
  `failed`/`dropped` diagnostics for accounting observer plugins in `purr-ctld`.
- Documented PMI-1, PMI-2, and PMIx dynamic-op fail-closed refusals
  (`docs/mpi.md`) and residual physical hardware limits for rootless OCI
  (`docs/oci.md`).
- Added CI harness guard (`scripts/check_no_harness.sh` and
  `.github/workflows/no-harness-on-main.yml`), `dev` branch CI/title triggers,
  nightly simulation workflow (`.github/workflows/nightly-assurance.yml`), and
  private Slurm 25.11.2 differential CLI harness (`tests/slurm-diff/`, `12`
  exact matches, `4` deliberate diffs, `0` unclassified diffs).
- Added Format-6 vs Slurm 25.11.2 single-node benchmark tables and SVGs under
  `bench/results/format6/` and `.assets/format6/` (leaving pinned `0.1.0`
  data intact), root VM qualification receipt `bench/results/format6/vm-summary.json`
  (`22/22` suites passed, `0` failures), and scorecard
  `docs/benchmarks/slurm-comparison.md`.
- Added Lean 4 proofs `Hospitality.lean` and `Reservations.lean` (`2,880`
  theorems, `5,153` declarations, standard axioms only) and TLA+ specs
  `HaFailover.tla` (`4/4` `ok`) and `DynamicNodes.tla` (`4/4` `ok`).
- Format 5 reads stores 1–4 and accepts the [restricted local client
  operations](docs/installation.md#older-local-clients) from those versions.
  Back up state before upgrading. Finish prior managed equipment work and
  verify persistent spool extended attributes before enrollment.
- [CXL pools](docs/hardware-profiles.md#shared-cxl-memory) reserve the
  selected width. A job disappearing cannot release unverified memory.
  [MIG layouts](docs/mig-layout.md) can change at allocation time on
  already enabled dedicated boards. Failed cleanup no longer causes
  automatic launch retries of scripts that may already have run.
- [Tenant declarations](docs/tenant-isolation.md) now default to mandatory
  isolation for every partition. Mixed sites must explicitly set
  `RequireTenant=no`. Linux gateways enforce cgroup connection policy,
  timed packet rules and session withdrawal.
- Added [core and thread reservations](docs/cpu-specialization.md),
  [rootless OCI bundles](docs/oci.md), [job mail](docs/job-mail.md),
  [delegated batch identity](docs/slurm-commands.md#submit-for-another-identity),
  [configuration export](docs/commands.md#export-the-accepted-configuration)
  and [controlled node restart](docs/commands.md#controlled-node-restarts).
- Snapshot readers limit retained replies. Winning reports can begin a
  durable commit immediately. [Measurements](docs/agents.md#race-cancellation-latency)
  distinguish cancellation delivery from observed process exit.

- [Whole-device clearance](docs/gpu-scrub.md) gates dedicated GPU
  partitions on site erasure and independent readback before and after
  each allocation. Interrupted cleanup blocks reassignment.

- [`sdebug`](docs/commands.md#open-a-shell-alongside-a-rank) opens a shell
  alongside a live rank and requires the job owner. Use
  [`--exact`](docs/commands.md#debug-in-the-live-runtime) for the same
  cgroup, namespaces, root and working directory on supported Linux jobs.
- Cancelling an unstarted retry no longer repeats its predecessor's usage,
  steps or output. Recovery retains the time when a job became eligible.
- Readers can fetch an array by its assigned IDs and release queued
  snapshots on disconnect. Cancelling a stopped subtree no longer repeats
  its stop notification for every losing job.

- [`scontrol top`](docs/slurm-commands.md#reorder-pending-jobs) moves an ordered
  list of jobs to the front of their owner's matching queue. Operators can
  use it by default. A site may opt in to owner requests.

- [Physical socket placement](docs/slurm-commands.md#physical-socket-placement)
  supports per-package rank limits and equal typed GPU groups, with
  measured locality checks before scheduling and task launch.

- [Earlier local clients](docs/installation.md#older-local-clients) can
  issue common batch, listing and cancellation requests while a site
  updates its daemons. Decoded unsupported operations return a version
  error. Unrecognized frames can close the connection.
- The node handles simultaneous NVIDIA and AMD discovery and maintains
  separate CUDA and ROCm ordinals for each task's device selection.

- [Continuous event replay](docs/operations.md#continuous-event-replay)
  compares fixed-runtime schedules on a retained archive. Each candidate
  carries its own grants, releases, charges and dependency outcomes forward.

- [Multiple location limits](docs/placement.md#limits-on-distinct-locations)
  constrain an allocation across independent fabric and power layers.
  [Launch forwarding](docs/operations.md#launch-forwarding) distributes
  common data with per-node authorization and a direct fallback.
  The same opt-in tree can now deliver [owner cancellations](docs/operations.md#cancellation-forwarding)
  with a single retry deadline across the allocation.
- [Elastic batch plans](docs/services.md#balancing-an-elastic-batch)
  use reported progress to assign ranks and local batch sizes. A new
  plan takes effect after a checkpoint and a fresh membership barrier.
- [Live warnings](docs/phase-tracing.md#live-warnings) flag slow launches,
  extended collective waits and low clocks on busy GPUs. Cooperative
  guests can acknowledge a save during emergency node-local eviction.

- [Image fan-out](docs/image-staging.md) uses node-to-node transfers,
  verifies content on every receiver and repairs missing cache entries.

- [Checkpoint defragmentation](docs/preemption.md#checkpoint-defragmentation)
  can move consenting jobs when a joint placement fits the blocked request
  and all its movers.

- [Heterogeneous groups](docs/groups.md) reserve all components in one
  scheduling decision. [Supervised services](docs/services.md) keep a
  durable membership, replace failed ranks and support elastic restarts.

- [Scheduling credits](docs/credits.md) support time-varying prices, optional
  spot deferral, a per-submission reservation ceiling and refunds for unused
  time. `sbatch --quote --json` reports expected wait and cost.

- [`purr sweep`](docs/sweeps.md) runs a pull queue within an existing allocation.
  Surviving workers can take over expired tasks. The controller records one terminal
  result per element and rejects superseded completions.

- [Node qualification](docs/soak.md) can require a memory test, a collective
  and a monitored CPU load before service. Native temperature, network carrier
  and available-memory checks can quarantine a node during operation.

- [`purr pool`](docs/pools.md) prepares disposable sandbox jobs or keeps a trusted
  application warm. Reuse requires a reset acknowledgement for the precise request.

- [GPU pairing](docs/gpu-pairing.md) can rank shared-device placements by
  measured workload history and fresh per-device activity.

- [Hardware profiles](docs/hardware-profiles.md) set time-of-use power caps
  and let exclusive partitions request site-managed GPU layouts and memory attachments.

- [`purr federation`](docs/federation.md) pins each keyed batch request
  to one authenticated site, with warm dataset and fabric placement,
  small input staging and cancellation across restarts.

- [Tenant partitions](docs/tenant-isolation.md) can require a disposable
  workload identity, a private network and root, and site policy approval.
  With this feature enabled, scoped tokens require protected partitions.

- [Job bundles](docs/job-bundles.md) pin selected code, data and image
  manifests for replay. `purr rerun --verify` checks saved bytes and
  `--check-live` compares the selections with their current files.

- [Explicit units and filters](docs/request-checks.md#units-and-filters)
  now cover delayed dependencies, accounting limits, bandwidth, cluster
  selection and administrative node lists. Wildcard changes need an
  explicit opt-in. Mixed decimal durations round once at the end.

- [Age priority limits](docs/design/accounts.md#limits-on-earning-age)
  now govern waiting jobs by association, job QOS, user and account.
  Earned time survives a hold or controller restart and resets on requeue.

- [Batch and step selection](docs/slurm-commands.md#select-array-tasks-and-running-steps)
  keeps array task lists intact, checks per-node topology and disk minima,
  and lets `scontrol wait_job` confirm readiness on every node.

- [Request checks](docs/request-checks.md) add strict preflight, wildcard
  selection and explicit units. Controller sizing can compare repeatable
  single-node workloads and optionally lower memory within a user floor.

- [Managed GPU sharing](docs/gpu-pools.md) selects existing MIG or MPS
  pools by explicit workload consent. Sites that enable it protect distributed
  GPU requests with whole-node placement.
- [`purr mps-broker`](docs/mps-broker.md) reserves existing static SM
  partitions, applies and verifies job cgroup GPU memory limits, and
  revokes leases on disconnect or expiry.

- [Isolated policy workers](docs/policy.md) validate job requests in WebAssembly
  or over a local socket, narrow placement candidates before scheduling and
  send committed accounting summaries to an optional site listener.

- [Shared budgets](docs/placement.md#shared-power-and-bandwidth-budgets) reserve
  declared watts, storage MiB/s and network Mbit/s across partitions.

- [`purr agent start --win-if`](docs/agents.md#winning-on-a-measured-outcome) ends a race
  when one job succeeds and its final outcomes meet all of the specified conditions.
- [Partition and QOS preemption](docs/preemption.md) can cancel or requeue a job.
  Batch scripts can report progress, save on request and resume by checkpoint ID.
- GPU lending counts whole MiB consistently on the controller and node. Old
  measurements expire on reconnect and cannot authorize a new loan.
- `purr events --since` replays retained records across controller restarts.

- **GPU requests** can specify `--ntasks-per-gpu` and `--cpus-per-gpu` on `sbatch`, `salloc` and
  `srun`. Local ranks can select a single GPU in groups with `--gpu-bind=single:N`.

- **Task binding** supports GPU maps, masks and locality, socket and NUMA CPU masks, and
  memory placement with `--mem-bind`. See [the examples](docs/gpus.md#binding-tasks-to-gpus-cpus-and-memory).

- `srun --indexed-logs` and `purr run --indexed-logs` retain output per step. Use
  `purr logs JOB --rank 17 --grep OOM` to search it while the job runs or after it ends.
- An optional [Lua helper](packaging/lua/README.md) runs site job policies and command
  filters in a separate process.

- [`purr agent run --cache`](docs/agents.md#sharing-a-successful-check) shares a pure
  check and its recent successful result within one user's scope. It verifies a clean
  checkout or an explicit input directory on the batch host before running the command.
- [`RequeueExit` and `RequeueExitHold`](docs/configuration.md#retrying-a-batch-script)
  let a batch script request another attempt or wait for its owner's release by exit code.
  `MaxBatchRequeue` bounds consecutive automatic retries.
- `purr top`: the queue with expected starts and reasons, what running jobs use of what they hold,
  every GPU and the nodes out of service on one screen, with cancel, hold and release.
- `purr undo` and `scancel --undo JOBID` take back a cancellation. A waiting batch keeps its
  position and priority. A batch that ran starts again from the beginning. Set
  [`UndoWindow`](docs/design/undo.md#how-long) to limit or disable undo.
- `purr stacks`: where every process of a running job stands, over all its nodes, with the Python
  stacks where py-spy is installed, and those at the same place listed together.
- A note after `sbatch` at a terminal when the last runs of the same work used far less than is
  asked for now; `PURR_HINTS=0` switches it off.
- `sbatch --bundle` and `purr rerun`: what a batch job was made of can be shown, saved to a file and
  submitted again as it was, also months later.
- `purr events --otlp=URL`: each job as a trace, and a few numbers as metrics, for an
  OpenTelemetry collector.
- [Detailed phase traces](docs/phase-tracing.md) connect an attempt to its tasks,
  with optional timing metrics and bounded program and machine provenance.
- Outcomes: `purr outcome NAME=VALUE`, or lines in the file of `PURR_OUTCOME`, recorded with a job,
  and `--dependency=afterif:JOB:NAME.lt.VALUE` to wait for them.
- [Array task ranges](docs/slurm-commands.md#wait-for-array-tasks) in `--dependency` and `--after`
  let a job wait for just the tasks it needs, as in `afterok:12_[1-3,7]`.


- `srun --mpi` connects ranks across nodes with PMI-1, PMI-2 or PMIx.
- `sstat` reports resource use for running steps. `sacct` lists those steps too.
- `sattach` follows a running step from another terminal.
- `srun` runs a different program for each task with `--multi-prog`, accepts task prologs
  and epilogs, and selects a step's nodes with `-r`, `-w` and `-x`.
- `sbcast` and `srun --bcast` send files to a job's nodes as its user. `--send-libs` includes
  the program's shared libraries.


- [Plugins](docs/plugins.md) can check or change submissions and job updates, add command options
  and set defaults. Node hooks can prepare and clean up jobs and steps, and set task variables
  as the job owner. `purr plugin test` tries one without a running cluster.
- The [REST service](docs/rest.md) accepts scoped tokens and reports licence use and
  fair shares. It serves read-only account, association, QOS and TRES records.
- `purr adopt` can attach SSH logins to running jobs on Linux.

- **Private temporary directories** are available with `PrivateTmp=yes` or
  `NamespaceType=namespace/tmpfs`. Jobs share the contents among their own steps on a node.

- **Flexible run times** let jobs requesting `--time-min` use shorter gaps without
  delaying starts planned for jobs ahead of them.
- **Deadlines** let a job start only while its minimum run time still fits. A missed start
  ends a pending job in `DEADLINE`, including after a controller restart.

- **Accounts without a database** support users, associations, QOS, limits and fair share through
  `sacctmgr`, `sshare`, `sprio` and `sreport`.
- **Licences** are counted across the cluster, planned for like nodes and kept by reservations.
- **Placement** supports switch trees, blocks, contiguous nodes, feature counts, matching OR
  and `--prefer`. A preference that would exceed an accounting limit can fall back to the
  ordinary request.

## 0.1.0 (2026-12-26)

The first public release runs jobs on Linux. It includes a macOS client and a
Windows launcher for WSL 2. See the [packages](https://github.com/BeeGass/purr/blob/v0.1.0/docs/installation.md)
and check [compatibility](https://github.com/BeeGass/purr/blob/v0.1.0/docs/compatibility.md)
before moving a cluster.

- **The commands of Slurm:** `sbatch`, `srun`, `salloc`, `squeue`, `scancel`, `sinfo`, `scontrol`,
  `sacct` and `sdiag`, with job arrays, dependencies, steps, requeueing, reservations, and
  `slurm.conf`, `gres.conf` and `cgroup.conf`.
- **One rule for scheduling:** jobs start on events and not on a timer, and what a waiting job needs
  is kept for it by resource and not by node.
- **GPUs:** measured use for each job and card, shares of a card, spare partitions whose jobs run on
  what others leave idle, and limits for sessions that only hold a GPU.
- **Plain commands** for whoever does not know Slurm: `purr run`, `batch`, `queue`, `logs`, `wait`, `status`,
  `cancel` and `history`; and `purr off` and `on`, to have a machine for oneself for a while.
- **Commands that explain:** `purr why`, `gpus`, `fit`, `events`, `shell` and `replay`.
- **Agent mode:** scopes with budgets and leases, keys that make a submission repeatable, and JSON.
- **Other ways in:** `slurmrestd` with server-sent events, Slurm's JSON web tokens and narrow ones for a
  scope, and ssh logins that become part of a job (`purr adopt`, in place of `pam_slurm_adopt`).
- **Several nodes and several clusters** over encrypted connections, without a database.
- **From a laptop or a Mac:** a small `purr.conf` that names a cluster is enough to use it, and the
  client part of purr runs on macOS.
- **Proofs** of the scheduler in Lean 4, models of the protocol in TLA+, and a simulator.
