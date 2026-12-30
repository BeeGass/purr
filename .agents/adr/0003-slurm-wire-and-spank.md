# ADR 0003: `libslurm`, Wire Protocol, and SPANK ABI Strategy (Strict Clean-Room)

- **Status**: Proposed (awaiting owner ratification for `T6.1.1`)
- **Date**: 2026-12-29

## Context

[`docs/compatibility.md`](../../docs/compatibility.md) and [`docs/design/architecture.md`](../../docs/design/architecture.md)
establish that `purr` is MIT-licensed and clean-room: contributors must never read, copy, or
translate Slurm's GPL-2.0 source code, headers, or derived plugins. Consequently, `purr` does not
speak Slurm's internal wire protocol and does not ship `libslurm.so` or Slurm's C SPANK ABI.

Sites migrating from Slurm 25.11 still ask about third-party schedulers, job-submit plugins,
Python/C tooling, and SPANK hooks. We need a clear boundary that improves migration ergonomics
without violating clean-room or license rules or importing Slurm's in-process C plugin failure modes.

## Decision

1. **Non-goals (explicitly excluded):**
   - **No Slurm wire-protocol compatibility:** `purr` daemons and `slurmctld`/`slurmd` cannot share a
     cluster. Implementing undocumented internal wire frames would risk clean-room contamination and
     freeze controller internals.
   - **No in-process C `libslurm.so` ABI or Slurm C SPANK loader:** loading arbitrary C shared
     libraries inside `purr-ctld` or `shepherd` destroys memory safety (`unsafe_code = "forbid"`),
     reintroduces global-lock stalls, and risks crashing controllers or leaking credentials.

2. **Supported Plugin & Migration Surface (all clean-room, process/sandbox isolated):**
   - **Line-delimited JSON protocol v1 (`purr-plugin`, [`docs/plugins.md`](../../docs/plugins.md)):**
     language-agnostic external programs for `submit`, `modify`, `cli_submit`, and job lifecycle
     hooks, keeping crash and latency isolation outside the controller loop.
   - **Isolated WebAssembly / Unix-socket policy filters (`docs/policy.md`):** import-free Wasm
     modules for deterministic numeric approval/node-filter rules and bounded post-commit accounting
     sinks, backed by the Lean-checked admission predicates in `proof/PurrProofs/Policy.lean`.
   - **Lua adapter (`T6.1.2`):** documented clean-room adapter shim translating common site
     `job_submit` hook workflows into `purr-plugin` JSON v1 requests without embedding Slurm headers
     or globals derived from Slurm source.
   - **REST & CLI compatibility:** scripts and bindings (e.g., `pyslurm`-style automation) migrate
     onto `purr rest` (`slurmrestd`-compatible JSON + SSE) or the Slurm 25.11 CLI shims (`sbatch`,
     `srun`, `squeue`, `sacct`, `scontrol`, `sinfo`, `sreport`, `scrontab`).

3. **Reliability Requirement for Accounting/Hook Sinks (`T6.1.3`):**
   - Accounting sinks and policy plugins must explicitly test retry/drop accounting, timeouts, and
     bounded queues (`crates/purr/tests/plugins.rs`) so a wedged plugin never stalls job dispatch or
     silently loses accounting records.

## Consequences

- `T6.1.2` (`crates/plugin/src/lib.rs` and adapter helpers) expands documented external-program /
  Lua / Wasm migration adapters strictly over `purr-plugin` JSON v1, with zero C ABI / `unsafe`.
- `T6.1.3` (`crates/purr/tests/plugins.rs`) exercises plugin crash, timeout, retry, and drop
  accounting end-to-end.
- `docs/compatibility.md` and `docs/plugins.md` link this strategy once ratified; MIT licensing and
  `unsafe_code = "forbid"` remain intact across the workspace.
