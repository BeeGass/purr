# Migrating from Slurm 25.11 to Purr

This guide summarizes practical steps, direct mappings, and explicit boundaries when
migrating single-node or small-cluster workloads from Slurm 25.11 to Purr Format-7.

## 1. Quick Mapping

| Slurm 25.11 | Purr Equivalent | Notes |
| --- | --- | --- |
| `slurmctld` + `slurmd` + `slurmdbd` + `slurmrestd` | `purr daemon` (or slim `purr-daemon`) | Combined controller + node daemon with embedded WAL, accounting, and history (`0.1` idle wakeups/s). |
| `sbatch`, `srun`, `salloc`, `squeue`, `sinfo`, `scancel`, `scontrol`, `sacct`, `sacctmgr`, `sreport`, `sshare`, `sprio`, `sstat`, `sdiag`, `sbcast`, `sattach`, `scrontab`, `strigger` | Same command names via `purr links <dir>` | Verified `60/64` exact match, `4` deliberate diffs, `0` unclassified diffs vs Slurm 25.11.2. |
| `sview` | `purr top` or REST/JSON (`--json=v1`) | Terminal dashboard with zero GUI dependencies. |
| In-process SPANK `.so` | Isolated site plugins + prolog/epilog | Out-of-process boundary keeps `#![forbid(unsafe_code)]` intact. |
| `srun --x11` | `ssh -X` into allocated node | Uses standard OpenSSH forwarding with `purr adopt`. |

## 2. Configuration Notes (`slurm.conf` / `purr.conf`)

- Standard `ClusterName`, `NodeName`, `PartitionName`, `SelectTypeParameters=CR_Core_Memory`,
  `KillWait`, `OverTimeLimit`, `DefCpuPerGPU`, `ScronParameters`, and `PreemptMode` work
  directly.
- Format-7 additions:
  - `ShepherdGraceFloor=<duration>` (`0..=60s`, optional `ms` suffix; defaults to `5s`).
  - `CRON_TZ=<zone>` in `scrontab` files (UTC default; DST spring-forward gaps skipped,
    fall-back repeated times fire once).
- Always back up `StateSaveLocation` before upgrading from Format-1..6 to Format-7;
  Format-1..6 stores remain readable verbatim, while automatic downgrade is not supported.

## 3. Unsupported / Deliberate-Diff Interfaces

See [compatibility.md](compatibility.md#not-supported) and
[slurm-bridge-adr.md](design/slurm-bridge-adr.md) for:
- `libslurm.so` C ABI and Slurm binary wire protocol.
- In-process C SPANK plugins.
- Built-in X11 proxying and GTK `sview`.
- MPI dynamic spawn (`MPI_Comm_spawn`) — fails closed explicitly (see [mpi.md](mpi.md)).
- Native REST TLS (place `slurmrestd` behind a TLS-terminating reverse proxy until an
  approved TLS crate is added).
