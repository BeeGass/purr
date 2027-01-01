# Migrating from Slurm 25.11 to purr

Start by trying a representative job in a [private cluster](getting-started.md). You can use
many of your existing scripts, but Slurm and purr have separate queues and control protocols.
Keep the trial small or use spare machines. Both schedulers can allocate the same resources.

The [comparison with Slurm 25.11.2](benchmarks/slurm-comparison.md) covers
[208 command cases](../bench/results/format7/slurm-diff-175.json). In that run, 185 matched
exactly and 23 had deliberate differences. Check the [compatibility guide](compatibility.md)
for the options, output and failure behavior that matter to your scripts.

## Before switching

1. Install the [0.2.0 package](installation.md#get-it) without changing system command links.
   Inspect your site configuration and the host. The first command reports settings purr
   cannot honor. The second also checks the host and controller, so an inactive controller
   can produce a note before the trial starts.

   ```sh
   purr check --config /etc/slurm/slurm.conf
   purr doctor --config /etc/slurm/slurm.conf
   ```

2. Follow [Getting started](getting-started.md) to give the trial its own runtime directory,
   state and command links. In that shell use `purr squeue` or the trial's `squeue`.
   A script that calls `/usr/bin/sbatch` directly still uses the system binary. Compare
   job IDs, dependencies, output files, resource binding and exit codes before switching.
3. Plan the [cutover](installation.md#replacing-slurm) and [rollback](installation.md#going-back).
   Let running work finish. Save the scripts, submission options and dependencies of waiting
   jobs for resubmission. Choose `FirstJobId` above the old range to avoid reusing log names.
   Keep the old accounting history available separately.

## Which commands to use

| Task | purr 0.2.0 |
|---|---|
| Run one machine | `purr daemon` combines the controller, compute node, accounting and local storage. |
| Run a cluster | Run `purr ctld` on the controller and `purr noded` on compute hosts. [Installation](installation.md#several-machines) covers the shared key and service units. |
| Submit and inspect | `purr links DIR` makes links such as `sbatch`, `srun`, `squeue`, `sacct`, `scrontab` and `strigger`. [Plain commands](commands.md) use the same purr queue. |
| Place different components together | Use `sbatch` with a standalone `:` or a `#SBATCH hetjob` line. Within an allocation, `srun --het-group=1` selects the second [component](groups.md). |
| Display an X application | Run `srun --x11=first xclock` from a shell with a working X display and cookie. See [X11 forwarding](design/slurm-bridge-adr.md#x11-forwarding). |
| Port a SPANK plugin | Use the [executable hook protocol](design/slurm-bridge-adr.md#spank-hooks) and declare the options in `plugstack.conf`. Binary C plugins require porting. |
| Inspect a cluster remotely | `purr top --dashboard` prints one terminal snapshot. `purr top --json` prints one JSON snapshot. |
| Run a REST endpoint | Start [`purr rest`](rest.md) or the `slurmrestd` link separately. Use `https://` for native TLS 1.3 and optionally require client certificates. |

## Settings to check

- Review the [configuration](configuration.md) for `ClusterName`, `NodeName`, `PartitionName`,
  `SelectTypeParameters=CR_Core_Memory`, `KillWait`, `OverTimeLimit`, `DefCpuPerGPU` and
  `PreemptMode`. To compare with a fresh template, run `purr init --mode=cluster`.
- For normal cancellation the shepherd waits for the longer of `KillWait` and
  `ShepherdGraceFloor` before forced cleanup. The floor defaults to five seconds and
  accepts zero to 60 seconds, including millisecond values such as `250ms`.
- With `ScronParameters=enable`, `scrontab` uses UTC by default. A line such as
  `CRON_TZ=America/New_York` applies to following entries. A spring transition skips
  nonexistent times and a repeated fall time runs once. An empty `CRON_TZ=` restores UTC.
- Check software that calls `libslurm.so` or speaks the Slurm wire protocol. It needs
  a [different integration](design/slurm-bridge-adr.md). Test [MPI launch](mpi.md)
  with the library you deploy. Dynamic process creation with `MPI_Comm_spawn` is unavailable.

## Upgrading an existing purr site

purr 0.2.0 reads [purr store formats 1 through 6](design/format-7.md) and writes format 7.
Back up the state directory before the [upgrade](installation.md#upgrades). An older binary
cannot read new records. This compatibility applies only to purr stores.
