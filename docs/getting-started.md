# Getting started

This trial runs without root. It uses a private socket, state directory and
command links. If another scheduler is running, keep the trial small because
both schedulers can allocate the same hardware.

You need Linux with systemd and cgroup v2, as every current distribution has them, and
[Rust](https://rustup.rs) to build it.

## Start a cluster of one machine

```bash
git clone --branch v0.2.0 --depth 1 https://github.com/BeeGass/purr && cd purr
cargo build --locked --release -p purr

export PURR_RUN_DIR=$XDG_RUNTIME_DIR/purr-trial
systemd-run --user --unit=purr-trial -p Delegate=yes -p KillMode=process -E PURR_RUN_DIR \
    "$PWD/target/release/purr" daemon --state-dir ~/.local/state/purr-trial

target/release/purr links ~/.local/lib/purr-trial     # purr, sbatch, srun, squeue, ...
export PATH=~/.local/lib/purr-trial:$PATH             # in this shell only
purr version
sinfo
```

It is one program. `purr links` makes links to it that are named after the commands of Slurm, and
it behaves like the command it is called by. The daemon finds the cores, the memory and the GPUs of
the machine by itself (GPUs of NVIDIA; others are named in a [configuration](configuration.md)).
`systemd-run` gives it a control group, so that jobs are held to the CPUs
and the memory they asked for.

## Run something

Say what it needs, and run it:

```bash
purr run --cpus 2 --mem 1G --time 5m -- hostname    # waits, and shows the output
job=$(purr batch --cpus 1 --mem 1G --time 5m -- sh -c 'sleep 30; echo done')

purr queue                                          # what runs, and what waits
purr why $job                                       # why it does not run yet, or how it went
purr logs -f $job                                   # what it prints, until it is over
purr history                                        # what has become of them all
```

Or use the commands of Slurm, which work on the same jobs:

```bash
srun -c2 --mem=1G hostname
sbatch -c1 --mem=1G --wrap 'sleep 30; echo done'
squeue
scontrol show job "$job"
sacct
```

A script is what it is with Slurm:

```bash
#!/bin/bash
#SBATCH --job-name=train
#SBATCH --cpus-per-task=8
#SBATCH --mem=32G
#SBATCH --gres=gpu:1
#SBATCH --time=4:00:00
#SBATCH --output=train-%j.log

srun python train.py
```

## With your own configuration

If there is an `/etc/slurm/slurm.conf`, or `--config` or `SLURM_CONF` names another file, the
daemon takes the cluster from it. Ask first what it would do with the file:

```bash
purr check --config /etc/slurm/slurm.conf
```

In a trial with the site's file, the programs that the site runs around jobs are left out
(`Prolog`, `Epilog`, those of `slurmctld`, `HealthCheckProgram`): some of them end everything a user
runs when a job is over. Only those that run as the user around each task stay. Nor does a trial
use the site's log and directories. All that holds unless root or the file's `SlurmUser` starts the
daemon, or the file is your own.

To generate a new configuration and inspect the machine, see
[`purr init` and `purr doctor`](installation.md#check-a-host-and-prepare-configuration).

## Clean up

```bash
export PURR_RUN_DIR=$XDG_RUNTIME_DIR/purr-trial  # if this is another shell
~/.local/lib/purr-trial/scancel -u "$USER"       # jobs outlive the daemon by design
systemctl --user stop purr-trial
rm -r ~/.local/state/purr-trial ~/.local/lib/purr-trial
```

## And now?

- [Commands](commands.md) shows what purr can tell you that Slurm cannot.
- [Keeping GPUs busy](gpus.md) shows how jobs can use what others hold but leave idle.
- [Installation](installation.md) replaces Slurm on a machine, and says how to go back.
- [Coding agents](agents.md) has the instructions for programs that submit jobs.
