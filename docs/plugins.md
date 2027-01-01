# Plugins

A purr command or controller plugin reads one line of JSON and writes one line back.
For `plugstack.conf`, follow the separate [SPANK executable protocol](design/slurm-bridge-adr.md#spank-hooks).
Those hooks read `key=value` lines at five phases of a job. Put site rules in
the controller. A command can help a user choose good options, but another client can skip it.

For an approval rule that needs only numbers, see [isolated policies](policy.md).
Those support import-free WebAssembly and local Unix sockets. A filter can
remove nodes before job admission. A separate sink receives bounded accounting
records after commit (unacknowledged deliveries retry once and log cumulative
delivered, retried, failed, and dropped counters). The programs and Lua adapters below retain their usual
access and must be trusted.

`purr run` and `purr batch` accept site options alongside their required CPU, memory and time
requests. The controller checks the final request against the partition limits after the plugins
have run. A plugin may set `account` and `qos` on submission or modification. The controller
resolves the association and applies the same account rules to submissions over REST.

## Try two programs

Save this as `limits.sh`. The controller keeps it running. It requires a time limit, marks accepted
jobs with a comment, and asks people to resubmit instead of changing a job.

```sh
while IFS= read -r question; do
    case "$question" in
        *'"hook":"modify"'*) echo '{"refuse":"Submit a new job to change it"}' ;;
        *'"time_limit_s":null'*) echo '{"refuse":"Set --time or use --quick"}' ;;
        *) echo '{"set":{"comment":"checked"}}' ;;
    esac
done
```

Save this as `quick.awk`. It gives `--quick` jobs 15 minutes unless the user chose a time.
These two examples look for fixed tokens in the compact JSON that purr writes. To read a string
or a nested value, use a JSON parser.

```awk
/"quick":true/ && !/"time":/ { print "{\"set\":{\"time\":\"15\"}}"; next }
{ print "{}" }
```

Put the files in `/opt/purr` and add these lines to `purr.conf` beside `slurm.conf`. To try them
in a directory of your own, substitute its absolute path for `/opt/purr` in both lines.

```ini
Plugin=limits Program="/bin/sh /opt/purr/limits.sh" Hooks=submit,modify
Plugin=quick Program="/usr/bin/awk -f /opt/purr/quick.awk" Hooks=cli_submit Option=quick Help="Ask for 15 minutes"
```

With no cluster running, these commands read the files and run one program at a time.

```console
$ export SLURM_CONF=/path/to/slurm.conf
$ purr check
plugin limits: submit, modify
plugin quick: cli_submit
…
$ echo '{"purr":1,"hook":"cli_submit","options":{"quick":true}}' | purr plugin test quick
{"set":{"time":"15"}}
$ echo '{"purr":1,"hook":"submit","job":{"time_limit_s":null}}' | purr plugin test limits
{"refuse":"Set --time or use --quick"}
$ echo '{"purr":1,"hook":"submit","job":{"time_limit_s":900}}' | purr plugin test limits
{"set":{"comment":"checked"}}
```

`purr plugin test NAME [--config FILE]` runs as the caller. It reads a JSON object up to 16 MiB
and sends it as one line followed by end of input. It checks the protocol version, the hook and
the shape of the reply. A refusal is a valid answer and exits with status zero. A malformed reply,
an unsuccessful exit and a timeout fail the test even with `OnFailure=allow`. It neither submits
a job nor checks that a particular job could accept the changes. A program can still have side
effects. Use trusted programs and made-up questions.

After changing the configuration, restart the controller and any login daemons that serve the
commands. Now `sbatch --quick --wrap true` submits a 15-minute job. `sbatch --wrap true` gives
the reason for refusal. `sbatch --help` lists the new option.

## Configuration

Each `Plugin` line names one program. Give the full path in `Program`. Quote the whole value
when it has arguments. purr splits it on whitespace and passes the words directly to the program.
Do not use paths containing spaces. Use absolute paths for scripts too.

| Setting | Meaning |
|---|---|
| `Hooks` | One or more names from the table below, separated by commas |
| `Timeout` | Time allowed per answer, from one second to one hour. A bare number means seconds. Default `10s` |
| `OnFailure` | `refuse` by default. `allow` lets a job through if this plugin fails. An explicit refusal always stands |
| `Option` | A new long option of `sbatch`, `srun` and `salloc`, without the leading dashes. Choose an unused name with lowercase letters, digits and hyphens |
| `Value`, `Help` | The preceding option takes a value if `Value` is present. `Option=pool Value=NAME Help="Choose a pool"` adds `--pool=NAME` |

The commands pass the value of `--pool` to a job as `PURR_OPT_POOL`. A flag gives `1`. A user
can set the same variable, so a controller plugin must check its value.

## Questions and answers

Every question includes `"purr":1` and `"hook"`. Read until end of input and flush every answer.
Keep diagnostics on standard error. An empty object `{}` accepts a job unchanged. Add a `message`
to tell the user something or `refuse` with a nonempty reason to decline. Unknown answer members
and fields forbidden for the hook fail the exchange.

| Hook | What the question contains | Changes in the answer |
|---|---|---|
| `cli_defaults` | `command`, `uid`, `gid`, `user`, `cwd` | `set` defaults before the user's options |
| `cli_submit` | The same plus `options` and `argv` | `set` overrides an option, `null` removes it |
| `cli_submitted` | Command details plus `job` and `step` numbers where known | Only `message`. The job already exists |
| `submit` | `cluster`, `uid`, `gid`, `user`, `partitions`, `test`, `job`, `script`, `env` | `set` job fields and `env` variables |
| `modify` | Caller and partitions, a selected `job` and the requested `changes` | `set` replaces or adds changes, `null` withdraws a change |
| `job_start`, `step_start`, `task_start` | Job and node identity, step, rank and site options | `env` sets or removes task variables |
| `step_end`, `job_end` | The same and `exit` with `code` and `signal` | Only a message or refusal |

In command hooks, `set` uses long option names without dashes and values like `"time":"15"`.
For flags use booleans. The controller uses seconds for `time_limit_s`, Unix seconds for `begin` and `deadline`
and MiB for `mem_mib`, `mem_per_cpu_mib` and `mem_per_gpu_mib`. Only one memory request can
be set. `job.options` holds the values of declared site options. The submission's `env` is a list
of `NAME=value` strings. Return `{"env":{"POOL":"local","OLD_POOL":null}}` to set one variable
and remove another. Jobs may contain secrets in both environment and script. Keep them out of logs.

## On a compute node

Set a variable for every task that opted into a local cache. Install this script as
`/opt/purr/cache.sh` on each node. It reads one question and exits.

```sh
IFS= read -r question
case "$question" in
    *'"local-cache":true'*) echo '{"env":{"SITE_CACHE":"local"}}' ;;
    *) echo '{}' ;;
esac
```

```ini
Plugin=cache Program="/bin/sh /opt/purr/cache.sh" Hooks=task_start Option=local-cache Timeout=2s
```

After a reload on the controller and login hosts, try
`srun --local-cache sh -c 'echo "$SITE_CACHE"'`. The hook runs once for every task on that
node, as its owner. Job and step hooks run as the node daemon, normally root. Keep these programs
and their parent directories under the control of the administrator. Check the programs on each
node. `purr check` and `purr plugin test` see only the machine and user running the command.

The node sends `cluster`, `node`, `job` (number), `attempt`, `user`, `uid`, `gid`, `partition`,
`account`, `qos`, `scope`, `step` (number or `"batch"`), `rank`, `exit` and `options`. Missing
values are `null`. Only declared options are passed to each plugin. Step options take precedence
over job options. Never treat a user-supplied option as proof of identity.

A variable set for a job applies to every step on that node. Step changes take precedence, then
the changes for each individual task. Use ordinary shell variable names. The launcher reserves
its scheduler and PMI variables, GPU device masks and loader controls. An invalid answer fails
the entire hook. A required start hook can prevent a job or step from starting. A failing
`step_end` turns an otherwise successful step into a failure. A failing `job_end` marks the node
unfit, and the remaining cleanup programs still run.

See [the design](design/plugins.md) for process lifetimes and trust checks. This interface
does not load Slurm shared libraries. Sites using `job_submit.lua` or `cli_filter.lua`
can build the [separate Lua 5.4 adapter](../packaging/lua/README.md).
