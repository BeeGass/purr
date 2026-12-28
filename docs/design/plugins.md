# Plugins

A site has rules of its own: who may ask for what, what a job gets by default, what has to be set
up before it starts and cleared away after it. Slurm takes these as shared libraries, which it loads
into its daemons. A mistake in one of them takes the whole cluster down.

purr runs each plugin as a separate program. It reads lines of JSON and writes answers in the
same format. A crash ends that program, and the caller applies the configured failure policy.
The program still runs with the rights of its user, so use only trusted code.

[Isolated policy workers](../policy.md) are an optional controller path with
their own, numeric interface. Only the site runner receives the path of the
module or socket. WebAssembly has no host imports. The table and the full
plugin JSON below describe the conventional program interface.

How to write one is in [plugins.md](../plugins.md). This page says why it is built the way it is.

## What a plugin takes part in

| Hook | Asked by | When | Runs as | May |
|---|---|---|---|---|
| `submit` | controller | every submission, `--test-only` too | controller user or `SlurmUser` | change the job, refuse it |
| `modify` | controller | `scontrol update` of a job | controller user or `SlurmUser` | change what is asked, refuse it |
| `cli_defaults` | `sbatch`, `srun`, `salloc` | before the options are used | the user | give defaults, refuse |
| `cli_submit` | the same | before the job is sent | the user | change options, refuse |
| `cli_submitted` | the same | once the job has an id | the user | say something |
| `job_start` | each node | after the node prolog, before the job is ready | node daemon | set task variables or refuse |
| `step_start` | each participating node | before its tasks | node daemon | set variables for this step or refuse |
| `task_start` | each participating node | once before each task | job owner | set variables for this task or refuse |
| `step_end` | each participating node | after its tasks and task epilogs | node daemon | report a failure |
| `job_end` | each node | before its node epilogs | node daemon | report a failure |

The controller hooks cover job submission and modification. The command hooks cover option
processing. A plugin may declare its own long options.

## The protocol

A plugin is told one thing as one line of JSON on its standard input and answers with one line of
JSON on its standard output. It reads lines until its input ends.

```
{"purr":1,"hook":"submit","test":false,"cluster":"lab","uid":1000,"gid":100,"user":"alice","job":{...},...}
{"set":{"partition":"gpu"}}
```

- **One question at a time.** The next is sent when the last is answered, so no plugin has to match
  answers to questions. A program in a shell is ten lines.
- **The answer is one object.** `{}` means yes, as it is. Every other field is optional:
  `refuse` (a reason), `message` (text for the user), `set` (changes to the job or the options),
  `env` (changes to an environment). An answer with a field that purr does not know, or one that a
  hook does not take, is a failure of the plugin. A misspelt `refuse` must not let a job through.
- **Nothing else on standard output.** Diagnostics go to standard error, which goes to the log of
  the controller or the terminal that started the command. Answers must be
  flushed at once.
- **Versioned and only growing.** `purr` is the version, `1`. New fields may appear in questions at
  any time, so a plugin reads the ones it knows. A field never changes its meaning. A new version of
  purr only asks a plugin of a new hook if the configuration names that hook.
- **Text is escaped.** A quote within a value is always written as `\"`, so a shell script may match
  on `"time_limit_s":null` without being fooled by what a user wrote. Names that users choose appear
  as values only, never as keys: environments are lists of `NAME=value`.

## Who starts what

**The controller** starts each `submit` and `modify` plugin once, when it starts or reads its
configuration, and keeps it. It is asked for one submission at a time, and whatever arrives
meanwhile waits its turn. The controller's loop waits for none of it: other requests, the scheduler
and queries go on, and only the connection whose job is being looked at is held. What a plugin
changed is applied to the job **before** the state machine sees it, so it is part of the event that
is logged. Recovery and the history never ask a plugin, and neither does a requeue.

**The commands** start a `cli_` plugin for each call of theirs, and only when one is configured.
Which there are they learn from a file that the daemons write into their run directory
(`plugins.json`). Without one there is no file, no process and no round trip. A plugin here runs as
the user with the user's environment. It is a help, not a rule: whoever wants to go round it can,
as with `cli_filter` in Slurm. Rules belong in `submit`.

## Time and memory

- An answer has `Timeout` seconds, 10 by default. A plugin that takes longer is killed and
  counts as failed. The controller also stops the plugin's process group.
- A plugin that crashed, answered rubbish or took too long is started again for the next question.
  If it keeps failing, the controller waits longer between starts, up to half a minute.
- Each controller plugin has a queue of at most 1024 requests and 64 MiB in total.
  Beyond that, the controller reports too many submissions.
- An answer line is bounded, at 16 MiB for the controller and 1 MiB elsewhere.
- Each node hook starts a fresh process. Only the shepherd of this job waits for it.
  While it waits, signal handling and output forwarding for that job can be delayed.
  Keep hooks short, since every task incurs the cost of each configured task hook.

An explicit `refuse` always stops the request. A crash, malformed answer or timeout stops it by
default. `OnFailure=allow` lets the request continue after a failure.

## What a plugin may change

A `submit` plugin can set the partition, account, QOS, name, comment, time limit, tasks,
memory, generic resources, constraint, nodes, reservation, dependency, array, start time, hold,
nice, requeue, output files, working directory, environment and batch script. It cannot change who
submitted it, in which [scope](agent-mode.md) it is, or its key and labels. Whatever it returns is
checked like a submission from a user (sizes and limits, then every rule of the state machine),
with the rights of that user: a plugin cannot let someone into a partition that is closed to them,
and cannot take a job out of its scope or past the scope's limits. A negative `nice` needs an
operator, as for anybody.

Conventional plugins run in configuration order. Confined validators then
see the projected final request. On submission, placement filters run last
and each can only remove candidates left by earlier filters.

## Options of plugins

A plugin declares options of its own (`Option=scratch Value=SIZE`). The commands take them like
their own, list them under `--help`, and put each into the job's environment as
`PURR_OPT_SCRATCH`. So an option is recorded with the job, inherited by its steps, shown to the
`submit` plugin and kept in the existing environment record.
Whoever submits can also set the variable by hand, so a hook checks what it is given, as it does
with any option.

## Security

- A root controller uses `SlurmUser` when configured and resolved. Otherwise the process keeps
  the controller's identity. Install plugins and their parent directories under trusted ownership
  and remove group and other write permissions. purr checks both the configured and resolved
  paths of the program and existing absolute file arguments. It permits trusted groups and
  sticky directories such as `/tmp`.
- Controller plugins start in `/` with `PATH`, `PURR_RUN_DIR` and `SLURM_CLUSTER_NAME`. A submit
  question also contains the job environment as data.
- A daemon that runs for an ordinary user who borrows somebody else's configuration runs none of its
  plugins, as it runs none of its `Prolog`s.
- What a plugin answers is data: bounded, checked and applied with the rights of the submitter.
- The controller supplies the list of programs for the node. No request for a step can add
  a program to this list. The shepherd checks ownership and write permissions again on the node.
  The job and step programs run in `/` with a fixed `PATH` and the environment of a site
  prolog. User options are input data. Returned variables apply only to task environments.
- A task hook uses the task launcher to enter the step cgroup, adopt the job owner's groups,
  gid and uid, apply limits and CPU affinity, and reach the same working directory and
  filesystem view as the task. It runs before the task prologs. It receives no PMI descriptor.
  The input and output streams carry the protocol and standard error goes to `/dev/null`.
  A program at this stage runs with a user's environment and cannot enforce a privileged policy.

## Agent mode

A plugin sees the `scope` a job belongs to. Refusals reach a program as the error code `REJECTED`
with the plugin's reason, and messages as `notes` in the answer. The `cli_` hooks run for agents
like for anybody.

## Lua

`JobSubmitPlugins=lua` and `CliFilterPlugins=lua` use the optional
[standalone Lua adapter](../../packaging/lua/README.md). The adapter links Lua 5.4 in a
separate process. It receives typed data and returns checked JSON through the same pipes
as other site programs. `purr check` reports missing helpers and scripts.
