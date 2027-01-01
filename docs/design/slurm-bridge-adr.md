# Slurm interfaces beyond the command line

The original decision (`T11.4.1`) kept Slurm's binary protocol, in-process C plugins and
the GTK desktop client outside purr. Version 0.2.0 supersedes its X11 decision and adds
a SPANK bridge for executable hooks. The project follows the
[clean-room contribution rules](../../CONTRIBUTING.md#do-not-read-slurms-source-code).

## Choosing an interface

| Existing dependency | Supported integration |
|---|---|
| `libslurm.so` or Slurm RPC messages | Port the caller to the [command JSON stream](../command-json.md), [REST API and clients](../rest.md#clients) or the native Rust client. Run a single scheduler protocol within each cluster. |
| In-process SPANK `.so` | Port the required behavior to [executable hooks](#spank-hooks). The node daemon never loads a site's C library. |
| `srun --x11` | Forward the display through the [step connection](#x11-forwarding). |
| GTK `sview` | Use [`purr top`](../commands.md#purr-top) interactively or `purr top --dashboard` for one snapshot over SSH. |

The [command comparison](../benchmarks/slurm-comparison.md) measures CLI behavior. A
matching command result provides no evidence of binary interoperability. The
[PMI libraries](../../packaging/pmi/src/lib.rs) serve MPI applications specifically.

## SPANK hooks

Configure the same trusted `plugstack.conf` for submission and the node shepherd. The
[CLI](../../crates/cli/src/launch/spank_opts.rs) and [shepherd](../../crates/node/src/shepherd/spank_hooks.rs)
look first at `PURR_PLUGSTACK_CONF`, then `SLURM_SPANK_CONF`, then beside the file named by
`SLURM_CONF`, then in the runtime directory. For a site with an executable named `tag`
that accepts a project label, the configuration can contain the following line.

```text
required /opt/site/bin/tag opt=site-tag:TAG
```

A user can then run `srun --spank-site-tag=alpha -- hostname`. The hook sees
`PURR_SPANK_OPT_SITE_TAG=alpha` and the current `PURR_SPANK_PHASE`. The five phases in
order are `job_prolog`, `task_init`, `task_post_fork`, `task_exit` and `job_epilog`.

The [bridge](../../crates/plugin/src/spank_bridge.rs) starts a separate process with a
cleared environment and a bounded `key=value` document on standard input. The program
can return `ENV NAME=value`, `NOTE message` or `ABORT reason` lines. Each invocation
has a five-second deadline by default. A failed `required` hook stops the phase.
An `optional` failure produces a diagnostic and lets the phase continue. See the
[daemon test](../../crates/purr/tests/spank_live_daemon_e2e.rs) for two working hooks
and the behavior on timeout and failure.

## X11 forwarding

Run `srun --x11=first xclock` from a shell that can already display an X application.
The submit host needs `DISPLAY` and a matching `MIT-MAGIC-COOKIE-1` entry in
`$XAUTHORITY` or `~/.Xauthority`. The compute host needs the application. Bare `--x11`
selects every task. Use `first` or `last` to limit forwarding to one task.

The application receives a temporary display and a fresh proxy cookie. The shepherd
checks that cookie before opening a channel back to `srun`. The client presents the
original cookie to the local X server. The [step test](../../crates/purr/tests/srun_x11_live_e2e.rs)
exercises both accepted and rejected connections against a mock X server and checks
that the proxy files disappear on exit. SSH login [adoption](access.md#logging-in-over-ssh)
is independent of step forwarding.
