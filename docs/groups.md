# Heterogeneous job groups

Use a group when several components need different resources and all must have a
place before any can start. If one component needs the output of another, use a
[dependency](commands.md#purr-run-and-purr-batch) instead.

## One script for several components

On a cluster with nodes `alpha` and `beta`, put these two requests in `shared.sh`
and run `sbatch shared.sh`. The script runs once per component. The normal submission
message reports the first job ID. Branch on `SLURM_HET_GROUP` to give each component
its own work.

```sh
#!/bin/sh
#SBATCH -N1 -w alpha
#SBATCH hetjob
#SBATCH -N1 -w beta
printf 'component %s of %s on %s\n' "$SLURM_HET_GROUP" "$SLURM_HET_SIZE" "$SLURMD_NODENAME"
```

The indices start at zero. The output shows component 0 on `alpha` and component 1 on
`beta`. You can also omit the directives and supply both requests on the command
line with `sbatch -N1 -w alpha : -N1 -w beta shared.sh`.

For an interactive allocation, `--het-group` selects a component. The following
example runs `hostname` only on `beta`.

```sh
salloc -N1 -w alpha : -N1 -w beta -- sh -c 'srun --het-group=1 -- hostname'
```

Inside the same kind of allocation, `srun -N1 -- hostname : -N1 -- hostname` starts
a step on each component concurrently. `--het-group` also accepts comma-separated
indices and inclusive ranges such as `0-1`.

## Separate batch scripts

```sh
purr group -p cpu -c8 --mem=6G coordinator.sh : -p gpu --gpus=2 --mem=48G worker.sh
purr group --json --wrap='./producer' : --hold --wrap='./consumer'
```

Each component takes its own batch options, environment, script or
`--wrap` command. A standalone `:` separates components. The command
prints one job ID per line, in submission order. With `--json` it includes
the group ID and zero-based component index. The workers receive
`SLURM_HET_JOB_ID`, `SLURM_HET_GROUP`, `SLURM_HET_SIZE` and
`PURR_GROUP_JOBS`, a comma-separated list of IDs.

## Admission and placement

Use 2 to 32 ordinary batch components on one cluster, each in one
partition and all in the same scope. The controller runs the site's
submission policy and checks cumulative limits and reservations.
Admission fails as a unit. Arrays, services, keyed jobs, guest partitions
and client-tied components cannot be mixed into a group. A dependency
can name an older job. A mandatory singleton dependency on the name
of an earlier component in the group is refused at admission.

A held or blocked component delays every member. Releasing the hold
makes the group eligible. A cancellation or deadline before the first
start cancels the other waiting members. The group takes its turn at the
last eligible component. A trial on a copy of the scheduler places the
most constrained components first, then tries other leads if necessary.
The live scheduler adopts a complete plan only when it covers all the
requested IDs once. Guests may need to depart before a successful plan
can take effect. No subset of the group holds a grant while awaiting its
peers. Placement is bounded and can miss a feasible assignment.

The first starts are recorded in the same transaction before any launch
is sent. This is simultaneous reservation. Separate node daemons can
start the processes at different times or report different launch
failures. Later attempts are independent. Applications needing a
synchronized start or coordinated recovery should supply a barrier or
use [elastic workers](services.md) for identical member shapes.

[Lean](../proof/PurrProofs/Heterogeneous.lean) checks identity coverage
and a per-resource ledger once a placement has been chosen. [TLA+](../proof/tla/Group.tla)
checks two components with a competing GPU request, cancellation, one
controller restart and eventual delivery under weak fairness. The tests
exercise [device selection, failed admissions and holds](../crates/core/src/machine/tests/group.rs)
and [real daemons through a restart](../crates/purr/tests/cluster/group.rs).

## Changing the node count

For an ordinary job, `scontrol update JobId=42 NumNodes=2` requests two nodes in
total. Check the result with `squeue -h -j 42 -o '%D %N'`. A pending job must fit
at least one assigned partition. The controller refuses to resize a group before
its first start or a job with a credit price.

A running job can grow only when enough compatible nodes are available. Shrinking
it keeps the first nodes in allocation order and ends work on the removed nodes.
Coordinate that change with the application before shrinking. The scheduler cannot
redistribute a running MPI program's work for it. The [three-node test](../crates/purr/tests/hetjob_and_resize.rs)
checks both directions and verifies that the new allocation survives a controller restart.
