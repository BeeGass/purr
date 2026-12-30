# ADR: Non-CLI Slurm Compatibility Bridges (`libslurm`, Wire, SPANK, X11, `sview`)

- **Status**: Accepted scoping decision (`T11.4.1`)
- **Policy**: Strict clean-room implementation; zero Slurm source/header derivation.

## Context

Purr achieves `60/64` exact CLI parity (`4` deliberate diffs, `0` unclassified) against
`slurm-wlm 25.11.2` across standard user/operator commands, plus versioned `slurmrestd`
REST endpoints (`v0.0.41`–`v0.0.46`) and PMI-1/PMI-2/PMIx support. Several legacy Slurm
surfaces remain unimplemented:

1. **Slurm binary wire protocol & `libslurm.so` C ABI**
2. **In-process C SPANK plugins** (`dlopen` inside `slurmstepd`)
3. **Built-in X11 forwarding** (`srun --x11`)
4. **GTK desktop GUI** (`sview`)

## Decision

| Surface | Decision | Rationale & Replacement |
| --- | --- | --- |
| Slurm binary wire / `libslurm.so` | **`deliberate_diff`** (do not emulate) | Binary wire structs change across Slurm minor releases and expose a wide unsafe C parsing surface. Use CLI wrappers, versioned REST (`slurmrestd`), or Purr's framed JSON API (`--json=v1`). |
| In-process C SPANK plugins | **`deliberate_diff`** (out-of-process hooks instead) | Running untrusted C `dlopen` plugins inside the root shepherd violates memory safety and `#![forbid(unsafe_code)]`. Use Purr's isolated site plugin protocol, prolog/epilog scripts, and `TaskProlog`/`TaskEpilog`. |
| Built-in X11 forwarding (`srun --x11`) | **`deliberate_diff`** (use SSH forwarding) | Avoids embedding X11 socket/cookie proxying inside the shepherd. Operators can run `ssh -X` into the allocated node (`purr adopt` / PAM integration). |
| GTK `sview` GUI | **`deliberate_diff`** (use `purr top` / REST UI) | Drops GTK/X11 dependencies from cluster nodes while delivering lower-overhead live cluster/GPU/queue inspection via `purr top` and JSON/REST clients. |

## Consequences

- Purr keeps `#![forbid(unsafe_code)]` across workspace crates, a single `8.91 MB` stripped
  CLI binary (and an even smaller dedicated `purr-daemon` binary), and zero legacy C ABI CVEs.
- Sites strictly requiring third-party closed-source binaries linked against `libslurm.so`
  or proprietary in-process SPANK `.so` plugins must remain on Slurm until those tools
  adopt CLI or REST integration.
