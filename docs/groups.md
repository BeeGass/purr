# Heterogeneous job groups

```sh
purr group -p cpu -c8 --mem=6G prepare.sh : -p gpu --gpus=2 --mem=48G train.sh
purr group --json --wrap='./setup' : --hold --wrap='./consume'
```

Each component takes its own batch options, environment, script or
`--wrap` command. A standalone `:` separates components. The command
prints one job ID per line, in submission order. With `--json` it includes
the group ID and zero-based component index. The workers receive
`SLURM_HET_JOB_ID`, `SLURM_HET_GROUP`, `SLURM_HET_SIZE` and
`PURR_GROUP_JOBS`, a comma-separated list of IDs.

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
