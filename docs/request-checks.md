# Checking and sizing a submission

## Check first

`--preflight` asks `sbatch`, `salloc` or `srun` to refuse local mistakes
before the job enters the queue. With `sbatch`, add `--test-only` to ask
for a start estimate without creating a job.

```sh
sbatch --preflight --test-only --time=2h30m --mem=1.5GiB -o logs/%j.out ./train.sh
sbatch --preflight --time=2h30m --mem=1.5GiB -o logs/%j.out ./train.sh
```

Make `logs` and the script executable as appropriate before using this
example. Strict preflight checks the working directory, input file and
explicit output directories, and requires a local executable for the
program or interpreter. A submitted script file also needs execute
permission in this mode. An output directory that relies on an unknown
job number cannot be checked in advance. The checks never create an
output directory or truncate a file. `--quiet` does not waive them.

The controller applies its strict resource and partition checks to new
allocations after site policy. An impossible CPU/GPU shape or a request
over the limit in every candidate partition is refused. Temporary load
can still leave a valid job waiting. A step inside an existing allocation
uses its step admission rules.

The path checks see the submitting host's filesystem and search path.
They cannot inspect arbitrary shell commands, prove that every compute
node has the same files, or guarantee continued availability. Without
`--preflight` the ordinary warnings and site policy apply. Batch scripts
with invalid line endings are always rejected.

## Compare repeatable work

The [terminal hint](commands.md#purr-fit) after submission is advisory.
It can also flag consistently low CPU or GPU use where the program,
arguments, resource shape and measurements match. For a repeatable
single-node batch workload, opt into controller measurements with
`--size-hints`. To let the controller lower the memory request, supply
`--auto-mem` and an explicit minimum on the command line.

```sh
sbatch -p main -N1 -w n1 --mem=8GiB -t 30m --export=NIL --size-hints train.sh
sbatch -p main -N1 -w n1 --mem=8GiB -t 30m --export=NIL --auto-mem=3GiB train.sh
```

Use the same program, arguments, machine and environment on successive
runs. Both forms collect measurements. `--test-only` can use the history
without adding to it. It grants no reservation. A real submission checks
the latest history again. No memory reduction is enabled by a script
directive. A hint alone never authorizes one.

The controller reports a note with the largest measured memory use, the
highest average CPU use over a run, peak GPU memory, GPU time and longest
run. Memory is the larger of RSS and cgroup memory. GPU time is summed
over devices. Counters can be unavailable. Read a zero GPU counter as
inconclusive. CPU and GPU counts and time limits are never changed.

### When memory can change

- Provide one fixed `-w` node, `-N1`, one `-p` partition and a positive
  per-node `--mem` ceiling. Exclude scoped, tied, cached, keyed, array and
  yieldable jobs. The floor must be positive and no greater than the ceiling.
- The node must be connected with known architecture, processor and kernel,
  and support kernel memory enforcement. GPU requests also need identified
  devices, capacities and driver. Memory scheduling must be enabled.
- The controller uses a separate profile per UID and effective workload.
  It compares the controller-local identities of the script and environment
  plus arguments, working directory, submission host, launch settings,
  account and QOS request, shape, partition, time request, user labels,
  hardware and any scope generation. Trusted site rewrites run first.
  [Isolated policy checks](policy.md) see the final memory amount on every
  component. Refusal of any component rejects the entire group. A changed
  request starts with a separate history. The job name alone is insufficient.
- At least five matching complete, successful runs are needed. The
  controller checks up to the last twenty samples within thirty days.
  A failed, aborted, retried or incomplete attempt blocks reduction for
  thirty days even if it rolls out of the last twenty. This includes an
  out-of-memory result, missing cgroup or CPU measurements, unknown GPU
  use for a GPU job, a changed node registration during a run, and a
  duration under one second.

In whole MiB let `R` be the original request, `F` the floor, and `P` the
largest observed peak rounded up. A reduction requires `2P < R`. The
candidate is

```text
max(F, ceil(R / 2), P + max(ceil(P / 2), 128))
```

Only a candidate strictly smaller than `R` can replace it. For example, a
1024 MiB request, a 600 MiB floor and a 200 MiB peak give 600 MiB. An
out-of-memory result then prevents another automatic reduction. The stored
request and the allocation reflect the selected amount. The receipt records
the original request and floor. Replaying a saved job uses its effective
memory and does not carry forward permission to reduce it again.

The history is rebuilt from journal events and survives restarts. A log
holds up to 8192 profiles and at most 512 per user. Expired profiles are
reclaimed under pressure. If a new profile cannot fit, its request remains
unchanged. Slots do not evict other users' current measurements.

Only use this for repeatable inputs. A previous peak cannot bound future
needs. Changed files outside the submitted program and environment, a new
dataset, load variation or a later hardware change can invalidate a sizing
assumption. Choose a floor that protects your workload.

## Units and filters

Use `--time=2h30m`, `--mem=.5TiB` or `--signal=USR1@1.5m` in a
command, a batch directive or the corresponding environment variable.
A suffix selects the unit. Existing bare units remain in force.

| Option or field | Bare quantity | Example |
|---|---|---|
| `--time`, `--time-min`, `--stall-after`, switch wait, relative `TimeLimit`, reservation `Duration`, queue and accounting time limits | minutes | `--switches=2@1h15m` |
| `--dependency=after:JOB+DELAY` | minutes | `after:12_[1,3]+.5h20s` waits 31 minutes |
| `--signal=USR1@…`, `--immediate`, `srun --wait`, `--iterate`, `sbcast --timeout`, `purr top --delay`, token `lifespan` and `GraceTime` | seconds | `--iterate=1m30s` |
| `purr agent start --lease` and `purr agent run --wait` | minutes | `--lease=90s` is 90 seconds |
| `purr agent start --gpu-hours` and `--cpu-hours` | hours, including decimals | `--cpu-hours=2h30m` equals `--cpu-hours=2.5` |
| `--mem`, `--mem-per-cpu`, `--mem-per-gpu`, `--auto-mem`, `--tmp` and memory limits | MiB | `--mem=1.5TiB` |
| `purr agent run --tail` and `sbcast --size` | bytes | `--tail=1.5KiB`, `--size=.5MiB` |
| `--power-watts`, `--io-mibps` and `--network-mbps` | W, MiB/s and Mbit/s | `.25kW`, `1.5GiB/s`, `2.5Gbps` |

The plain commands `purr run` and `purr batch` continue to require units
for memory and time. `sbatch --wait` is a switch. `--begin`, `--deadline`
and accounting start and end times accept offsets such as `now-1.5days`.

Use `w d h m s`, or the full English unit names in singular or plural,
in strictly decreasing order without spaces. Use up to six digits after
a decimal point. Components are added exactly before rounding up to the
destination's second or minute. For instance `0.001h56.4s` is exactly
one minute. A zero job time limit means unlimited. Zero as an increment
or delay means no change. In `sacctmgr` resource-minute limits, `2m`
means two minutes, `2M` means two times 1,048,576, and `mem=2GiB`
represents 2048 MiB-minutes. Use `-1` to remove an accounting limit.

Memory and byte suffixes are `B` and `K M G T P`, optionally followed
by `B` or `iB`. All are binary and case insensitive. A fraction rounds
up to the next whole destination unit. `sacct --units` accepts the
same K through P spellings. The agent tail limit is 64 KiB. Broadcast
blocks are at least 4 KiB and `--size` accepts at most 1 MiB. Other
existing per-option limits still apply. Rates are case sensitive. Use
`W`, `kW` or `MW` for power, `B/s` through `TiB/s` for storage with
binary prefixes, and `kb/s` through `Tb/s` for the network with decimal
prefixes. Both `/s` and `ps` endings work. Site capacities round down,
job requests and per-job minimums round up.

### Select from names

Quote patterns to protect them from the local shell. `*` matches any
number of characters and `?` matches one Unicode character. A numeric
bracket accepts single values and ascending inclusive ranges. Multiple
brackets form a product and retain leading zeros. Brackets do not
introduce shell character classes. A job name can still contain literal
text such as `model[test]`.

```sh
sinfo -N -n 'rack[1,3]gpu*' -p 'train*'
squeue --name='train-[01-04],eval*' -w 'gpu??'
sacct -S now-1day --name='train-*' --units=GiB
scontrol show hostnames 'rack[1,3]gpu*,login'
scontrol show topology 'node=r[1-2]n[01,05],r3n*'
purr logs 42 --node 'gpu[01-04]' --indexed
```

Name filters match whole names, with the existing substring behavior
for plain `purr history --name` terms. The accounting and queue tools
can match login names and combinations of account, QOS and partition
filters. `scontrol show assoc_mgr`, `sacctmgr show`, `sshare` and
`sreport` apply name filters to their own records. `sreport -T` also
matches configured TRES. A command that accepts multiple clusters can
use a list such as `-M 'lab[1,3],west*'`. One-cluster operations retain
their single-target rule.

`sbatch`, `salloc` and `srun` resolve placement patterns against the
chosen cluster. Each match becomes required by `-w` or excluded by
`-x`. A partition list selects candidates. A wildcard cannot add a
hidden partition to a submission unless it is also named explicitly.
For an existing allocation, step and file-transfer targets come only
from the nodes of that job. Each placement pattern must match. Overlaps
are removed. `scontrol show hostnames` and the two host-list compression
commands use the controller only for globs. Literal host lists can be
converted offline.

### Preview before making changes

```sh
squeue --me --name='trial-[01-04],trial-old*'
scancel --glob --me --name='trial-[01-04],trial-old*'
scontrol show node 'rack1gpu*'
scontrol --glob update 'NodeName=rack1gpu*' State=DRAIN Reason=maintenance
```

Use `--glob` on `scancel` and on individual `scontrol` commands to
authorize wildcard targeting. Cancellation still intersects the filters
and explicit job IDs. `--me` limits the result to the current user.
Login and cluster patterns on `scancel` must be supplied explicitly on
the command line. A named array task is controlled independently of
other tasks. `scontrol` resolves all target names before sending changes.
A partition-state operation needs one partition. Reservation node
patterns respect the specified partition.

`purr off`, `purr on`, `sbcast --force`, `srun --bcast` and `purr agent start --partition`
also require `--glob` for wildcard lists. A new scope receives a fixed
list, still subject to the parent scope. A pattern never grants a right
to change a job or use an otherwise forbidden node. Accounting edits
and HTTP cancellation or node changes require explicit selections.
See [compatibility](compatibility.md#input-that-slurm-refuses) for exact
expansion limits.
