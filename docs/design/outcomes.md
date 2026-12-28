# Outcomes

A job that trained a model knows how good it is; the job that evaluates it, or the one that
ships it, only knows that it completed. An outcome is what a job records about its results,
so that later jobs, people and programs can ask.

## Where it is kept

The values are labels of the job, each behind `outcome.`. So they are wherever the record is,
in the log, in snapshots and in history, and no stored type changed; commands of an earlier version
show them as labels. These ones show them apart from the other labels; a label given at
submission under such a name is an outcome like any other.

A job sets them in two ways. `purr outcome` sends an update, which the controller takes from the
job's owner while the job is not over, as it takes any change of a job. The file of
`PURR_OUTCOME` is on the first node; its shepherd reads it once no process of the job is left and
before the epilog, and sends the lines with the report. The report is part of the stored log, so
it does not get a new field: the lines travel behind a marker in its note, and the controller
takes them off and records them as a change before it records the end.

A new attempt starts without what the last one recorded, and so does a job that `purr rerun`
submits.

## Waiting for it

`afterif` is `afterok` with conditions. It is decided when the job it names ends, as other
dependencies are: met if it completed and every condition holds, never met otherwise. A name
that was not recorded meets nothing.

The values of a job are in memory with the job and nowhere else that the controller looks when
deciding, so a job is not forgotten while a pending job waits for it. A job that was
started on a condition and is queued again does not lose it because the job it names has been
forgotten since: it was met. As with every dependency, a job that is already queued keeps what it
was queued for, also when the job it names is queued again. One submitted after the job it names
has been forgotten is refused, rather than never started.
