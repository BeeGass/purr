# Changelog

Versions follow [semantic versioning](https://semver.org). Until 1.0, a minor version may change
how something behaves; what it stores stays readable for every later version.

## Unreleased

- **Accounts without a database** support users, associations, QOS, limits and fair share through
  `sacctmgr`, `sshare`, `sprio` and `sreport`.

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
- **Several nodes and several clusters** over encrypted connections, without a database.
- **From a laptop or a Mac:** a small `purr.conf` that names a cluster is enough to use it, and the
  client part of purr runs on macOS.
- **Proofs** of the scheduler in Lean 4, models of the protocol in TLA+, and a simulator.
