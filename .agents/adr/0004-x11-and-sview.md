# ADR 0004: X11 Forwarding and `sview` vs `purr top`

- **Status**: Proposed (awaiting owner ratification for `T6.3.4.2`)
- **Date**: 2026-12-29

## Context

Users migrating from Slurm 25.11 occasionally ask for two legacy interactive/GUI features:
`srun --x11` (controller/step-daemon X11 forwarding) and `sview` (GTK graphical cluster monitor).
`purr` already focuses on low-overhead, unprivileged-safe CLI/TUI workflows and SSH integration
(`ssha` / `purr adopt`), and keeps GUI toolkits out of its single-binary build.

We need an explicit product and security decision so `T6.3.4.2` closes cleanly without silent
feature omissions or risky attack-surface additions.

## Decision

1. **Do NOT implement built-in `srun --x11` proxying inside `purr-ctld` or `shepherd`.**
   - **Security rationale:** X11 cookie scraping/forwarding across privileged `shepherd` / `noded`
     processes widens the credential-exposure surface (`XAUTHORITY` tokens granting full display
     input/capture access) and couples scheduler daemons to site X11 auth helpers.
   - **Recommended alternative:** Use standard `ssh -X` / `ssh -Y` into an allocated node (where
     `purr adopt` attaches the SSH session to the job's cgroup and accounting), or Wayland /
     browser-based remote desktop/Jupyter sessions launched as ordinary steps inside the job.
   - **UX requirement:** `srun --x11` must fail closed with an explicit error pointing to SSH X11
     forwarding / `docs/compatibility.md` rather than silently ignoring the flag.

2. **Do NOT bundle a GTK `sview` binary; standardize on `purr top` (TUI) + `slurmrestd` JSON/SSE.**
   - **Engineering rationale:** A GTK dependency breaks minimal static/container builds, adds
     non-headless CI complexity, and duplicates read paths already served by `squeue`, `sinfo`,
     `sdiag`, and `slurmrestd`.
   - **Recommended alternative:** Provide live terminal monitoring via `purr top` (terminal UI over
     the typed RPC / SSE event stream with zero X11/GTK libraries) and let web dashboards consume
     `slurmrestd`'s JSON and SSE streams (`docs/rest.md`).

## Consequences

- `purr` keeps a single lean binary with zero GTK/X11 library dependencies across Linux, macOS, and
  Windows builds.
- `srun --x11` remains an explicit, documented deliberate difference in `docs/compatibility.md`
  (fail-closed refusal, never a silent no-op).
- `purr top` / `slurmrestd` serve live cluster visibility without pulling GUI dependencies into
  `Cargo.lock` or `cargo deny` audits.
