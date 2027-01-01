# MPI programs

`srun` connects the ranks of an MPI program, as Slurm does:

```bash
srun -N2 -n16 --mpi=pmi2 ./program      # MPICH, MVAPICH
srun -N2 -n16 --mpi=pmix ./program      # Open MPI
```

Set the kind once for everybody with `MpiDefault=pmi2` in `slurm.conf`, or for one shell with
`export SLURM_MPI_TYPE=pmix`. `--mpi` wins over both. `srun` reads `MpiDefault` from
`SLURM_CONF`, or `/etc/slurm/slurm.conf`; a kind that purr does not offer, such as
`cray_shasta`, is a warning. `srun --mpi=list` reports the local interfaces. Only the
Linux build probes for libpmix. A macOS client can still request `--mpi=pmix` when the
Linux compute nodes provide it.

During an upgrade, an allocation started by 0.1.0 keeps its original shepherds. They can
still start ordinary steps. They refuse steps that request MPI, including a new
`MpiDefault`. Use `--mpi=none` for ordinary work or start a new allocation for MPI.

## Which kind for which library

The [Format 7 run](../bench/results/format7/mpi-3distro-real.json) recorded
92 checks in containers on Debian 12, Ubuntu 26.04 and Rocky Linux 9 on one
host. These include failure handling. See the [PMI-2 timing and limits](benchmarks/slurm-comparison.md#clusters-and-mpi)
for the separate 16-rank measurement.

Programs built against a PMI C library can use purr's
[`libpmi.so` and `libpmi2.so`](../packaging/pmi/src/lib.rs) in
`/usr/lib/purr` on the DEB, RPM and Arch packages. Check which library
the program actually loads before diagnosing rank discovery.

| Library | `--mpi` | Tried with |
|---|---|---|
| MPICH 3 and 4 | `pmi2` | 4.0 to 4.3 |
| Open MPI 4.1 and 5 | `pmix` | 4.1, 5.0, with libpmix 3.2 to 5.0 |
| MVAPICH2 2.3 | `pmi2` | as far as PMI: without InfiniBand it does not start |
| Intel MPI | `pmi2` | not tried |

- `pmi2` offers PMI-1 and PMI-2: each task gets a socket, named in `PMI_FD`. MPICH and its
  relatives speak PMI-1 on it unless told otherwise. Nothing runs for a program that does not
  speak.
- `pmix` needs libpmix (OpenPMIx, version 3 or later) on the nodes. Nothing else of purr needs
  it. `pmix_v3`, `pmix_v4` and `pmix_v5` ask for that major version.
- `MPI_Comm_spawn`, `MPI_Comm_connect`/`MPI_Comm_accept`, and dynamic sessions are refused
  fail-closed (never silently hanging):
  - PMI-1 responds `cmd=spawn_result rc=-1 msg=not_supported` and `cmd=unsupported rc=1 msg=not_supported`
    for other unoffered commands.
  - PMI-2 responds `<command>-response;rc=1;errmsg=not_supported;` (including `spawn`, `job-connect`,
    `job-disconnect`, and session requests).
  - PMIx leaves the publish/spawn/connect/session slots null in `pmix_server_module_t` so `libpmix`
    returns `PMIX_ERR_NOT_SUPPORTED` immediately.

## If every rank says it is rank 0

The program found no PMI, so each rank is a job of its own.

- `--mpi` or `MpiDefault` is missing, or the library needs the other kind: Open MPI needs
  `pmix`.
- The library was built to use Slurm's own `libpmi.so`, which talks to Slurm, not to purr.
  `I_MPI_PMI_LIBRARY` may still point at it: unset it.
- `srun --mpi=pmi2 env | grep PMI` shows what a task gets.

## When a rank fails

- `MPI_Abort` ends the step: every task is killed and `srun` says which. With PMIx `srun`
  exits with the code of the abort, else with 137.
- A rank that crashes under `pmi2` can leave peers waiting. Set
  `KillOnBadExit=1` in the login host's configuration to end the step on
  the first nonzero rank exit. This applies to MPI and ordinary steps.
  Use `srun -K` to enable this for one step or `--kill-on-bad-exit=0`
  to override the site default. With no setting the default is off.
  Under `pmix` Open MPI ordinarily notices the failed rank and aborts.
- If a node is lost, or the server of a node fails, the step ends.

## The library's own launcher

MPICH's `mpiexec` works in an allocation: Hydra starts its helpers with `srun`, unless
`MpiParams=disable_slurm_hydra_bootstrap` leaves it to itself. For Open MPI, use
`srun --mpi=pmix`. The separate `mpirun` launcher has not been verified with step
node selection.

## Standard input

Ranks that do not read their input hold it up for those that do. If only rank 0 reads it,
say `--input=0`.

## Hardware that is slow to look at

When a PMIx step starts, libpmix looks at the hardware of each node with hwloc. Where devices
are slow to answer, as GPUs that sleep are, this takes half a second or so.
`HWLOC_COMPONENTS=-pci,-linuxio` in the environment of the node daemon leaves the devices out,
which MPI libraries use to choose network cards near them.

## Nodes shared between users

PMI-1 and PMI-2 use a socket that only the task has. A PMIx server listens on the node, and
libpmix takes a connecting client's word for who it is. Another user of the node could
pretend to be a rank. With munge on the nodes, `PMIX_MCA_psec=munge` in the environment of
the node daemon makes the servers ask munge instead. Slurm has the same choice to make.
