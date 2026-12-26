# Getting started

This takes two minutes and does not need root. Nothing here touches an installed Slurm: purr keeps
everything in one directory and answers on a socket of its own.

You need Linux with systemd and cgroup v2, as every current distribution has them, and
[Rust](https://rustup.rs) to build it.

## Start a cluster of one machine

```bash
git clone https://github.com/BeeGass/purr && cd purr
cargo build --release -p purr

export PURR_RUN_DIR=$XDG_RUNTIME_DIR/purr-trial
systemd-run --user --unit=purr-trial -p Delegate=yes -p DelegateSubgroup=daemon \
    -p KillMode=process -E PURR_RUN_DIR \
    "$PWD/target/release/purr" daemon --state-dir ~/.local/state/purr-trial

target/release/purr links ~/.local/lib/purr-trial     # sbatch, srun, squeue, ...
export PATH=~/.local/lib/purr-trial:$PATH             # in this shell only
```

It is one program. `purr links` makes links to it that are named after the commands of Slurm, and
it behaves like the command it is called by. The daemon finds the cores, the memory and the GPUs of
the machine by itself. `systemd-run` gives it a control group, so that jobs are held to the CPUs
and the memory they asked for.

## Run something

```bash
srun -c2 --mem=1G hostname                       # waits, and shows the output
sbatch -c1 --mem=1G --wrap 'sleep 30; echo done' # goes on by itself
squeue                                           # what waits and what runs
purr why 2                                       # why job 2 does not run yet, if it does not
scontrol show job 2
sacct                                            # what has become of them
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
runs when a job is over. Nor does a trial use the site's log and directories. All that holds unless
root starts the daemon, or the file is your own.

Two schedulers on one machine both believe that they own it. Keep trial jobs small while real
ones are running.

## Clean up

```bash
~/.local/lib/purr-trial/scancel -u "$USER"       # jobs outlive the daemon by design
systemctl --user stop purr-trial
rm -r ~/.local/state/purr-trial ~/.local/lib/purr-trial
```

## And now?

- [Commands](commands.md) shows what purr can tell you that Slurm cannot.
- [Keeping GPUs busy](gpus.md) shows how jobs can use what others hold but leave idle.
- [Installation](installation.md) replaces Slurm on a machine, and says how to go back.
- [Coding agents](agents.md) has the instructions for programs that submit jobs.
