# Lua site policies

`purr-lua` is an optional process. Only this binary links Lua. The scheduler and command
packages work without it. The helper targets the standard Lua 5.4 ABI with 64-bit integers
and double-precision numbers. On Linux it links `liblua5.4.so.0` directly, as supplied by
the Debian and Ubuntu runtime package `liblua5.4-0`. On other systems it looks for `lua5.4`
at link time. Only Linux has been tested.

## Build and try it

From the root of the repository, on a machine with that runtime installed, run

```bash
cargo build --locked --release --manifest-path packaging/lua/Cargo.toml
cargo test --locked --manifest-path packaging/lua/Cargo.toml
PURR_LUA_BIN="$PWD/packaging/lua/target/release/purr-lua" \
  cargo test --locked -p purr --test lua -- --ignored
```

If you set `CARGO_TARGET_DIR`, use its `release/purr-lua` instead. The last test starts
a private controller. It runs the [submission policy](examples/job_submit.lua) and
[command filter](examples/cli_filter.lua) through the actual commands.

Put the helper beside `purr` or at `/usr/libexec/purr/purr-lua` or `/usr/lib/purr/purr-lua`.
An explicit `LuaPlugin=/path/to/purr-lua` in `purr.conf` overrides discovery. Install it
and the scripts under trusted ownership, including the directories containing them.
Install the command filter and helper on every host where the commands run.

Place `job_submit.lua` and `cli_filter.lua` beside `slurm.conf` and enable the desired
callbacks in `slurm.conf`.

```ini
JobSubmitPlugins=lua
CliFilterPlugins=lua
```

`CliFilterParameters=cli_filter_lua_path=/path/to/site.lua` selects another command filter.
Relative helper and filter paths are resolved beside the configuration file. Run `purr check`
before restarting the daemons. Try the submission example directly without a controller.

```bash
echo '{"purr":1,"hook":"submit","uid":42,"job":{"name":"example","time_limit_s":1800}}' \
  | purr plugin test job_submit/lua
```

The example returns `{"set":{"comment":"checked for 42"}}`. A time limit of 7200 seconds
instead produces a refusal.

## Supported interface

The [job submission manual](https://slurm.schedmd.com/job_submit_plugins.html) and
[command filter manual](https://slurm.schedmd.com/cli_filter_plugins.html) describe the
callback roles. Each request uses the [purr plugin protocol](../../docs/plugins.md).

| Hook | Callback |
|---|---|
| `submit` | `slurm_job_submit(job_desc, part_list, submit_uid)` |
| `modify` | `slurm_job_modify(job_desc, job_record, part_list, modify_uid)` |
| `cli_defaults` | `slurm_cli_filter_setup_defaults(options, false)` |
| `cli_submit` | `slurm_cli_filter_pre_submit(options, 0)` |
| `cli_submitted` | `slurm_cli_filter_post_submit(0, job_id, step_id)` |

Return `slurm.SUCCESS` to proceed, `slurm.ERROR` or `slurm.FAILURE` to refuse. Use
`slurm.log_user(format, ...)` or `slurm.user_msg(format, ...)` for messages and
`slurm.log_info`, `slurm.log_error` or `slurm.log_debug` for diagnostics. A post-submit
callback has no return value. The helper provides `NO_VAL` and `INFINITE` and their
16-bit and 64-bit forms under `slurm`. The 64-bit forms use signed values −2 and −1.

Job fields include `name`, `account`, `qos`, `partition`, `comment`, `reservation`,
`dependency`, `features`, `array_inx`, `min_nodes`, `max_nodes`, `num_tasks`,
`ntasks_per_node`, `cpus_per_task`, `time_limit` in minutes, `begin_time`,
`min_mem_per_node`, `min_mem_per_cpu`, `min_mem_per_gpu` in MiB, `req_nodes`, `exc_nodes`,
`work_dir`, `std_in`, `std_out`, `std_err`, `nice`, `requeue` and `hold`. Batch scripts
expose `script` and `environment`. Set an environment entry to `nil` to remove it.
`gres` and the `tres_per_job`, `tres_per_node` and `tres_per_task` summaries of generic
resources are read-only. The controller validates every proposed change with the rights
of the submitting user. The record given on modification is for inspection.

`part_list` supports iteration and lookup by name. Each entry includes `name`,
`flag_default`, `default_time` and `max_time`. The filter reads and writes long option
names such as `options["job-name"]`. `slurm.json_cli_options(options)` serializes them.

## Limits

- Only the fields and callbacks above are supported. A write to an unknown job field
  fails. There is no access to live scheduler tables, native modules, file I/O, process
  launch or heterogeneous component offsets. The defaults pass runs once.
- The controller keeps one helper per policy. Restart it after changing a script.
  Each command hook starts a fresh helper, so globals do not carry between filter phases.
- The helper runs trusted site code. The Lua environment exposes basic functions, math,
  strings, tables, UTF-8 and time and environment queries. It is not a security boundary.
- Input scripts are limited to 4 MiB, questions to 16 MiB and replies to 1 MiB.
  The helper caps address space at 256 MiB or the lower inherited limit. The caller enforces
  the plugin timeout. A callback error refuses the request and resets the interpreter.
  A broken script, missing helper or timeout fails closed. A post-submit error is only a
  warning because the job already exists.
