//! Heterogeneous `srun` component splitting, `--het-group` / `--pack-group` selection, and
//! concurrent multi-component step dispatch.

use std::ffi::OsString;
use std::process::{Command, Stdio};

use purr_core::ids::JobId;
use purr_core::job::Exit;
use purr_core::spec::{Group, JobKind};
use purr_net::Component;

use super::options;
use crate::ctl::Target;
use crate::launch::{
    self, Cmd, Environment, Given, Halt, Key, Signals, Source, read_args, read_env, sourced,
};
use crate::opts::Order;
use crate::{multi, salloc};

const CMD: Cmd = Cmd::Srun;

/// Splits `srun` arguments into heterogeneous component slices on standalone `":"` tokens.
///
/// Outside `--`, standalone `":"` always separates components. After `--`, `":"` separates
/// components only when immediately followed by an option flag (`-...`), keeping literal
/// `cmd arg : val` payloads intact inside single-component invocations.
fn split_components(args: &[String]) -> Result<Vec<Vec<String>>, Halt> {
    let mut parts = Vec::new();
    let mut current = Vec::new();
    let mut after_double_dash = false;
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if arg == "--" && !after_double_dash {
            after_double_dash = true;
            current.push(arg.clone());
            idx += 1;
            continue;
        }
        if arg == ":" {
            let next_is_flag = args.get(idx + 1).is_some_and(|next| next.starts_with('-'));
            if !after_double_dash || next_is_flag {
                parts.push(std::mem::take(&mut current));
                after_double_dash = false;
                idx += 1;
                continue;
            }
        }
        current.push(arg.clone());
        idx += 1;
    }
    parts.push(current);
    if parts.len() > Group::MAX {
        return Err(CMD.fail("Heterogeneous job cannot have more than 32 components"));
    }
    if parts.len() > 1 && parts.iter().any(Vec::is_empty) {
        return Err(CMD.fail("Empty heterogeneous job component specification"));
    }
    Ok(parts)
}

/// Parses a comma-separated list of component indices and inclusive ranges (`0`, `0,1`, `0-2`).
fn parse_group_list(spec: &str) -> Result<Vec<u32>, String> {
    if spec.is_empty() {
        return Err("empty --het-group specification".to_owned());
    }
    let mut out = Vec::new();
    for item in spec.split(',') {
        if item.is_empty() {
            return Err(format!("invalid --het-group item in '{spec}'"));
        }
        let (first, last) = item.split_once('-').unwrap_or((item, item));
        let start = first
            .parse::<u32>()
            .ok()
            .filter(|_| !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| format!("invalid --het-group index '{first}'"))?;
        let end = last
            .parse::<u32>()
            .ok()
            .filter(|_| !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| format!("invalid --het-group index '{last}'"))?;
        if start > end || end >= Group::MAX as u32 {
            return Err(format!(
                "invalid --het-group range '{item}' (expected 0..={} with start <= end)",
                Group::MAX - 1
            ));
        }
        for idx in start..=end {
            if !out.contains(&idx) {
                out.push(idx);
            }
        }
    }
    Ok(out)
}

/// Extracts `--het-group` / `--pack-group` ahead of `extract_x11` and `read_args`, honoring
/// options-first ordering and skipping values of value-taking flags.
fn extract_het_group(args: &[String]) -> Result<(Option<Vec<u32>>, Vec<String>), Halt> {
    let mut selected = None;
    let mut filtered = Vec::with_capacity(args.len().min(1024));
    let mut idx = 0;
    let mut expect_value = false;

    while let Some(arg) = args.get(idx) {
        if expect_value {
            filtered.push(arg.clone());
            expect_value = false;
            idx += 1;
            continue;
        }
        if arg == "--" {
            filtered.extend(args[idx..].iter().cloned());
            break;
        }
        if arg == "--het-group" || arg == "--pack-group" {
            let value = args
                .get(idx + 1)
                .ok_or_else(|| CMD.usage(&format!("option '{arg}' requires an argument")))?;
            selected = Some(parse_group_list(value).map_err(|why| CMD.usage(&why))?);
            idx += 2;
            continue;
        }
        if let Some(value) = arg
            .strip_prefix("--het-group=")
            .or_else(|| arg.strip_prefix("--pack-group="))
        {
            selected = Some(parse_group_list(value).map_err(|why| CMD.usage(&why))?);
            idx += 1;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            filtered.push(arg.clone());
            if !long.contains('=') && srun_long_takes_value(long) {
                expect_value = true;
            }
            idx += 1;
            continue;
        }
        if let Some(group) = arg.strip_prefix('-')
            && !group.is_empty()
        {
            filtered.push(arg.clone());
            if short_group_expects_value(group) {
                expect_value = true;
            }
            idx += 1;
            continue;
        }
        filtered.extend(args[idx..].iter().cloned());
        break;
    }

    Ok((selected, filtered))
}

fn srun_long_takes_value(name: &str) -> bool {
    matches!(
        name,
        "account"
            | "acctg-freq"
            | "bcast-exclude"
            | "begin"
            | "chdir"
            | "cluster-constraint"
            | "clusters"
            | "comment"
            | "constraint"
            | "container-id"
            | "core-spec"
            | "cores-per-socket"
            | "cpu-bind"
            | "cpu-freq"
            | "cpus-per-gpu"
            | "cpus-per-task"
            | "deadline"
            | "delay-boot"
            | "dependency"
            | "distribution"
            | "epilog"
            | "error"
            | "exclude"
            | "export"
            | "gpu-bind"
            | "gpu-freq"
            | "gpus"
            | "gpus-per-node"
            | "gpus-per-socket"
            | "gpus-per-task"
            | "gres"
            | "gres-flags"
            | "hint"
            | "input"
            | "job-name"
            | "jobid"
            | "licenses"
            | "mail-type"
            | "mail-user"
            | "mcs-label"
            | "mem"
            | "mem-bind"
            | "mem-per-cpu"
            | "mem-per-gpu"
            | "mincpus"
            | "mpi"
            | "msg-timeout"
            | "network"
            | "nodefile"
            | "nodelist"
            | "nodes"
            | "ntasks"
            | "ntasks-per-core"
            | "ntasks-per-gpu"
            | "ntasks-per-node"
            | "ntasks-per-socket"
            | "open-mode"
            | "output"
            | "partition"
            | "prefer"
            | "priority"
            | "profile"
            | "prolog"
            | "qos"
            | "relative"
            | "reservation"
            | "resources"
            | "segment"
            | "signal"
            | "slurmd-debug"
            | "sockets-per-node"
            | "switches"
            | "task-epilog"
            | "task-prolog"
            | "thread-spec"
            | "threads"
            | "threads-per-core"
            | "time"
            | "time-min"
            | "tmp"
            | "tres-bind"
            | "tres-per-task"
            | "treewidth"
            | "wait"
            | "wckey"
            | "hca-bind"
            | "power-watts"
            | "hardware-profile"
            | "tenant"
            | "io-mibps"
            | "network-mbps"
            | "metadata-ops"
            | "nvme-mib"
            | "dataset"
            | "domains"
            | "gpu-sharing"
    )
}

fn srun_alloc_only_long(name: &str) -> bool {
    matches!(
        name,
        "core-spec"
            | "thread-spec"
            | "ntasks-per-socket"
            | "mail-type"
            | "mail-user"
            | "hardware-profile"
            | "tenant"
            | "dataset"
            | "domains"
            | "gpu-sharing"
            | "power-watts"
            | "io-mibps"
            | "network-mbps"
            | "metadata-ops"
            | "nvme-mib"
            | "time-min"
            | "max-credits"
            | "mincpus"
            | "extra-node-info"
            | "sockets-per-node"
            | "cores-per-socket"
            | "tmp"
            | "deadline"
    )
}

fn short_group_expects_value(group: &str) -> bool {
    let mut chars = group.chars();
    for ch in chars.by_ref() {
        if matches!(
            ch,
            'A' | 'b'
                | 'B'
                | 'D'
                | 'M'
                | 'C'
                | 'S'
                | 'c'
                | 'd'
                | 'm'
                | 'e'
                | 'x'
                | 'G'
                | 'i'
                | 'J'
                | 'L'
                | 'F'
                | 'w'
                | 'N'
                | 'n'
                | 'o'
                | 'p'
                | 'r'
                | 'T'
                | 't'
                | 'W'
        ) {
            return chars.as_str().is_empty();
        }
        if matches!(ch, 'I' | 'K') {
            return false;
        }
    }
    false
}

/// Drops allocation-only flags before invoking `srun --jobid=<id>` as a step against an
/// already-acquired temporary HetJob allocation.
fn strip_alloc_only_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len().min(1024));
    let mut idx = 0;
    let mut skip_value = false;
    let mut copy_value = false;
    while let Some(arg) = args.get(idx) {
        if skip_value {
            skip_value = false;
            idx += 1;
            continue;
        }
        if copy_value {
            out.push(arg.clone());
            copy_value = false;
            idx += 1;
            continue;
        }
        if arg == "--" {
            out.extend(args[idx..].iter().cloned());
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, has_eq) = long
                .split_once('=')
                .map_or((long, false), |(n, _)| (n, true));
            if matches!(name, "pool-sandbox" | "spot") {
                idx += 1;
                continue;
            }
            if srun_alloc_only_long(name) {
                if !has_eq {
                    skip_value = true;
                }
                idx += 1;
                continue;
            }
            out.push(arg.clone());
            if !has_eq && srun_long_takes_value(name) {
                copy_value = true;
            }
            idx += 1;
            continue;
        }
        if let Some(group) = arg.strip_prefix('-')
            && !group.is_empty()
        {
            if group == "S" || group == "B" {
                skip_value = true;
                idx += 1;
                continue;
            }
            if group.starts_with('S') || group.starts_with('B') {
                idx += 1;
                continue;
            }
            out.push(arg.clone());
            if short_group_expects_value(group) {
                copy_value = true;
            }
            idx += 1;
            continue;
        }
        out.extend(args[idx..].iter().cloned());
        break;
    }
    out
}

struct ParsedComponent {
    het_group: Option<Vec<u32>>,
    step_args: Vec<String>,
    typed: Vec<Given>,
    command: Vec<String>,
    inherited: bool,
}

fn inherit_trailing_command(components: &mut [ParsedComponent]) -> Result<(), Halt> {
    let shared = components
        .last()
        .filter(|c| !c.command.is_empty())
        .map(|c| c.command.clone());
    for comp in components.iter_mut() {
        if comp.command.is_empty() {
            let Some(cmd) = &shared else {
                return Err(CMD.fatal("No command given to execute."));
            };
            comp.command.clone_from(cmd);
            comp.inherited = true;
        }
    }
    Ok(())
}

fn resolve_het_job_ids(
    indices: &[u32],
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Vec<JobId>, String> {
    let size_text = lookup("SLURM_HET_SIZE").ok_or_else(|| {
        "--het-group requires an active heterogeneous job allocation (SLURM_HET_SIZE)".to_owned()
    })?;
    let het_size = size_text
        .parse::<u32>()
        .ok()
        .filter(|&n| (1..=Group::MAX as u32).contains(&n))
        .ok_or_else(|| format!("invalid SLURM_HET_SIZE value '{size_text}'"))?;
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=indices bounded by parse_group_list <= Group::MAX (32)
    let mut ids = Vec::with_capacity(indices.len());
    for &idx in indices {
        if idx >= het_size {
            return Err(format!(
                "--het-group index {idx} is out of range for SLURM_HET_SIZE={het_size}"
            ));
        }
        let var = format!("SLURM_JOB_ID_HET_GROUP_{idx}");
        let raw = lookup(&var)
            .ok_or_else(|| format!("missing {var} in heterogeneous job environment"))?;
        let id = raw
            .parse::<u32>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| format!("invalid job id '{raw}' in {var}"))?;
        ids.push(JobId(id));
    }
    Ok(ids)
}

struct Launch {
    job: JobId,
    args: Vec<String>,
}

fn child_env(extra: Option<&[(OsString, OsString)]>) -> Environment {
    let mut env: Environment = std::env::vars_os().collect();
    env.retain(|(name, _)| {
        !matches!(
            name.to_str(),
            Some(
                "SLURM_JOB_ID"
                    | "SLURM_JOBID"
                    | "SLURM_JOB_NUM_NODES"
                    | "SLURM_NNODES"
                    | "SLURM_JOB_NODELIST"
                    | "SLURM_NODELIST"
                    | "SLURM_JOB_CPUS_PER_NODE"
                    | "SLURM_TASKS_PER_NODE"
                    | "SLURM_NTASKS"
                    | "SLURM_NPROCS"
                    | "SLURM_CPUS_PER_TASK"
            )
        )
    });
    if let Some(vars) = extra {
        for (k, v) in vars {
            launch::put(&mut env, k.clone(), v.clone());
        }
    }
    env
}

fn run_concurrently(
    launches: Vec<Launch>,
    extra_env: Option<&[(OsString, OsString)]>,
) -> Result<i32, Halt> {
    let exe = std::env::current_exe()
        .map_err(|e| CMD.fail(&format!("Unable to locate purr executable: {e}")))?;
    let env = child_env(extra_env);
    let mut worst = 0i32;
    std::thread::scope(|scope| {
        let handles: Vec<_> = launches
            .into_iter()
            .enumerate()
            .map(|(idx, item)| {
                let exe_ref = &exe;
                let env_ref = &env;
                scope.spawn(move || {
                    let mut cmd = Command::new(exe_ref);
                    cmd.arg("srun")
                        .arg(format!("--jobid={}", item.job))
                        .args(&item.args)
                        .env_clear()
                        .envs(env_ref.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())))
                        .stdin(if idx == 0 {
                            Stdio::inherit()
                        } else {
                            Stdio::null()
                        })
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::inherit());
                    match cmd.status() {
                        Ok(status) => status.code().unwrap_or(1),
                        Err(e) => {
                            CMD.complain(&format!("Unable to spawn component step: {e}"));
                            launch::exit_error()
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            let code = handle.join().unwrap_or_else(|_| launch::exit_error());
            worst = worst.max(code);
        }
    });
    Ok(worst)
}

fn component_step_args(comp: &ParsedComponent, strip_alloc: bool) -> Vec<String> {
    let mut args = if strip_alloc {
        strip_alloc_only_args(&comp.step_args)
    } else {
        comp.step_args.clone()
    };
    if comp.inherited {
        if args.last().is_some_and(|a| a == "--") {
            args.pop();
        }
        args.push("--".to_owned());
        args.extend(comp.command.iter().cloned());
    }
    args
}

/// Handles `srun` invocations with `--het-group` / `--pack-group` or multi-component `:`
/// separators. Returns `Ok(None)` when `args` is a plain single-component `srun`.
pub(super) fn maybe_run(args: &[String]) -> Result<Option<i32>, Halt> {
    let parts = split_components(args)?;
    let var = |name: &str| std::env::var(name).ok();
    if parts.len() == 1 {
        let (het_group, filtered) = extract_het_group(args)?;
        let Some(indices) = het_group else {
            return Ok(None);
        };
        let (_, x11_filtered) =
            options::extract_x11(&filtered).map_err(|err| CMD.usage(&err.to_string()))?;
        let (typed, _) = read_args(CMD, Order::OptionsFirst, x11_filtered)?;
        if typed.iter().any(|g| g.0 == Key::JobId) {
            return Err(CMD.usage("--het-group conflicts with --jobid"));
        }
        let ids = resolve_het_job_ids(&indices, var).map_err(|why| CMD.fail(&why))?;
        if let [single] = ids.as_slice() {
            // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by filtered.len().min(1024) + 1
            let mut step_args = Vec::with_capacity(filtered.len().min(1024) + 1);
            step_args.push(format!("--jobid={single}"));
            step_args.extend(filtered);
            return super::start_single(&step_args, None).map(Some);
        }
        let launches = ids
            .into_iter()
            .map(|job| Launch {
                job,
                args: filtered.clone(),
            })
            .collect();
        return run_concurrently(launches, None).map(Some);
    }

    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=parts.len() bounded by 2..=Group::MAX (32)
    let mut components = Vec::with_capacity(parts.len());
    for part in parts {
        let (het_group, filtered) = extract_het_group(&part)?;
        let (_, x11_filtered) =
            options::extract_x11(&filtered).map_err(|err| CMD.usage(&err.to_string()))?;
        let (typed, command) = read_args(CMD, Order::OptionsFirst, x11_filtered)?;
        components.push(ParsedComponent {
            het_group,
            step_args: filtered,
            typed,
            command,
            inherited: false,
        });
    }
    inherit_trailing_command(&mut components)?;

    let any_het_group = components.iter().any(|c| c.het_group.is_some());
    let any_job_id = components
        .iter()
        .any(|c| c.typed.iter().any(|g| g.0 == Key::JobId));
    let active_het = var("SLURM_HET_SIZE");

    if any_het_group || (active_het.is_some() && !any_job_id) {
        let mut launches = Vec::new();
        for (idx, comp) in components.iter().enumerate() {
            if comp.het_group.is_some() && comp.typed.iter().any(|g| g.0 == Key::JobId) {
                return Err(CMD.usage("--het-group conflicts with --jobid"));
            }
            let indices = match &comp.het_group {
                Some(explicit) => explicit.clone(),
                None => vec![idx as u32],
            };
            let ids = resolve_het_job_ids(&indices, var).map_err(|why| CMD.fail(&why))?;
            let step_args = component_step_args(comp, false);
            for job in ids {
                launches.push(Launch {
                    job,
                    args: step_args.clone(),
                });
            }
        }
        return run_concurrently(launches, None).map(Some);
    }

    if components
        .iter()
        .all(|c| c.typed.iter().any(|g| g.0 == Key::JobId))
    {
        let mut launches = Vec::new();
        for comp in &components {
            let id = comp
                .typed
                .iter()
                .rev()
                .find(|g| g.0 == Key::JobId)
                .and_then(|g| g.1.as_deref())
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&n| n > 0)
                .map(JobId)
                .ok_or_else(|| CMD.usage("--jobid needs the numeric allocation ID"))?;
            launches.push(Launch {
                job: id,
                args: component_step_args(comp, false),
            });
        }
        return run_concurrently(launches, None).map(Some);
    }

    run_with_temp_group(&components, args).map(Some)
}

fn run_with_temp_group(components: &[ParsedComponent], full_args: &[String]) -> Result<i32, Halt> {
    let var = |name: &str| std::env::var(name).ok();
    let count = components.len();
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=count bounded by 2..=Group::MAX (32)
    let mut sets = Vec::with_capacity(count);
    for comp in components {
        let options = sourced(Source::Env, read_env(CMD, var))
            .chain(sourced(Source::Cli, comp.typed.clone()))
            .collect();
        let mut set = launch::add_up(CMD, options, &comp.command)?;
        set.gpu_counts(CMD)?;
        set.place();
        launch::check_values(CMD, &set)?;
        if set.test_only {
            return Err(CMD.fail("heterogeneous srun does not accept --test-only"));
        }
        if set.race_group.is_some() {
            return Err(CMD.fail("heterogeneous srun does not accept --race-group"));
        }
        if set.job_id.is_some() {
            return Err(
                CMD.fail("cannot mix --jobid with unallocated heterogeneous srun components")
            );
        }
        CMD.warn_ignored(&set);
        sets.push(set);
    }
    let first_set = &sets[0];
    let requested_cluster = first_set.clusters.clone();
    for set in &sets {
        if set.clusters != requested_cluster {
            return Err(CMD.fail("heterogeneous group components must target the same cluster"));
        }
    }

    let mut caller: Environment = std::env::vars_os().collect();
    launch::drop_cluster_vars(&mut caller);
    launch::drop_agent(&mut caller);
    launch::put_scope(&mut caller, first_set.scope.as_deref());
    if launch::lookup(&caller, "SLURM_JOB_ID").is_some() {
        launch::drop_outer_job(&mut caller);
    }

    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=count bounded by 2..=Group::MAX (32)
    let mut group_components = Vec::with_capacity(count);
    for (idx, (comp, set)) in components.iter().zip(&sets).enumerate() {
        let mut env = caller.clone();
        set.describe(CMD, &mut env)?;
        launch::put(&mut env, "SLURM_HET_SIZE", count.to_string());
        launch::put(&mut env, "SLURM_HET_GROUP", idx.to_string());
        let env = launch::blob(&env);
        let name = set.name.clone().unwrap_or_else(|| "srun".into());
        let spec = set.job_spec(CMD, JobKind::Alloc, name, comp.command.clone(), full_args)?;
        group_components.push(Component {
            spec: Box::new(spec),
            script: Vec::new(),
            env,
        });
    }

    let signals = Signals::watch(&super::session::SIGNALS)
        .map_err(|e| CMD.fail(&format!("Unable to watch for signals: {e}")))?;
    let home = requested_cluster
        .as_deref()
        .map(|list| multi::single(CMD.name(), Some(list)).map_err(Halt))
        .transpose()?
        .unwrap_or_else(Target::own);

    let opts = salloc::AllocOpts {
        quiet: first_set.quiet,
        immediate: first_set.immediate,
        bell: None,
        kill_command: None,
    };
    let mut handle = salloc::acquire_group(CMD, home, group_components, opts, signals, first_set)?;
    let mut het_env = Vec::new();
    salloc::put_het_env(&mut het_env, handle.first(), handle.infos());

    let launches = components
        .iter()
        .zip(handle.infos())
        .map(|(comp, info)| Launch {
            job: info.run.job,
            args: component_step_args(comp, true),
        })
        .collect();
    let result = run_concurrently(launches, Some(&het_env));
    let raw_exit = match &result {
        Ok(code) | Err(Halt(code)) => *code,
    };
    let exit_code = u8::try_from(raw_exit.max(0)).unwrap_or(1);
    handle.relinquish(Exit {
        code: exit_code,
        signal: 0,
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn split_components_handles_double_dash_and_errors() {
        let args = vecs(&["-N1", "-n1", ":", "-N1", "-n2", "/bin/env"]);
        let parts = split_components(&args).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], ["-N1", "-n1"]);
        assert_eq!(parts[1], ["-N1", "-n2", "/bin/env"]);

        // After `--`, a `:` followed by a flag starts a new component.
        let args = vecs(&[
            "-N1", "--", "sh", "-c", "a", ":", "-N1", "--", "sh", "-c", "b",
        ]);
        let parts = split_components(&args).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], ["-N1", "--", "sh", "-c", "a"]);
        assert_eq!(parts[1], ["-N1", "--", "sh", "-c", "b"]);

        // After `--`, a `:` followed by a non-flag stays literal.
        let literal = vecs(&["-N1", "--", "echo", "a", ":", "b"]);
        let parts = split_components(&literal).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0], literal.as_slice());

        // Colon inside a single argument does not split.
        let quoted = vecs(&["-N1", "--comment=a:b", "env"]);
        assert_eq!(split_components(&quoted).unwrap().len(), 1);

        // Empty components are rejected.
        for bad in [
            &[":", "-N1", "env"][..],
            &["-N1", "env", ":"][..],
            &["-N1", ":", ":", "-N1", "env"][..],
        ] {
            assert!(split_components(&vecs(bad)).is_err(), "{bad:?}");
        }

        // More than Group::MAX (32) components are rejected.
        let mut too_many = Vec::new();
        for i in 0..=Group::MAX {
            if i > 0 {
                too_many.push(":".to_owned());
            }
            too_many.push("-N1".to_owned());
        }
        assert!(split_components(&too_many).is_err());
    }

    #[test]
    fn parse_group_list_supports_lists_ranges_and_rejects_bad_inputs() {
        assert_eq!(parse_group_list("0").unwrap(), [0]);
        assert_eq!(parse_group_list("1").unwrap(), [1]);
        assert_eq!(parse_group_list("0,1").unwrap(), [0, 1]);
        assert_eq!(parse_group_list("0-2").unwrap(), [0, 1, 2]);
        assert_eq!(parse_group_list("2,0-1,1").unwrap(), [2, 0, 1]);
        assert_eq!(parse_group_list("0-31").unwrap().len(), Group::MAX);

        for bad in ["", "0,", ",0", "2-1", "abc", "0-32", "32", "-1", "+0"] {
            assert!(parse_group_list(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn extract_het_group_honors_options_first_and_values() {
        let (sel, rest) = extract_het_group(&vecs(&["--het-group=0,1", "-N1", "env"])).unwrap();
        assert_eq!(sel, Some(vec![0, 1]));
        assert_eq!(rest, ["-N1", "env"]);

        let (sel, rest) = extract_het_group(&vecs(&["-N1", "--pack-group", "1", "env"])).unwrap();
        assert_eq!(sel, Some(vec![1]));
        assert_eq!(rest, ["-N1", "env"]);

        // Option value matching `--het-group` is skipped.
        let args = vecs(&["--job-name", "--het-group", "env"]);
        let (sel, rest) = extract_het_group(&args).unwrap();
        assert_eq!(sel, None);
        assert_eq!(rest, args);

        // Flags after `--` or first positional operand are untouched.
        let after_dd = vecs(&["-N1", "--", "env", "--het-group=0"]);
        let (sel, rest) = extract_het_group(&after_dd).unwrap();
        assert_eq!(sel, None);
        assert_eq!(rest, after_dd);

        let after_cmd = vecs(&["-N1", "echo", "--het-group=0"]);
        let (sel, rest) = extract_het_group(&after_cmd).unwrap();
        assert_eq!(sel, None);
        assert_eq!(rest, after_cmd);

        assert!(extract_het_group(&vecs(&["--het-group"])).is_err());
        assert!(extract_het_group(&vecs(&["--het-group=bad"])).is_err());
    }

    #[test]
    fn inherit_trailing_command_shares_or_fails_when_missing() {
        let make = |args: &[&str], cmd: &[&str]| ParsedComponent {
            het_group: None,
            step_args: vecs(args),
            typed: Vec::new(),
            command: vecs(cmd),
            inherited: false,
        };

        let mut comps = vec![
            make(&["-N1", "-n1"], &[]),
            make(&["-N1", "-n2"], &["/bin/env"]),
        ];
        inherit_trailing_command(&mut comps).unwrap();
        assert_eq!(comps[0].command, ["/bin/env"]);
        assert!(comps[0].inherited);
        assert!(!comps[1].inherited);
        assert_eq!(
            component_step_args(&comps[0], false),
            ["-N1", "-n1", "--", "/bin/env"]
        );

        let mut distinct = vec![make(&["-N1"], &["cmd0"]), make(&["-N1"], &["cmd1"])];
        inherit_trailing_command(&mut distinct).unwrap();
        assert_eq!(distinct[0].command, ["cmd0"]);
        assert_eq!(distinct[1].command, ["cmd1"]);

        let mut empty = vec![make(&["-N1"], &[]), make(&["-N1"], &[])];
        assert!(inherit_trailing_command(&mut empty).is_err());
    }

    #[test]
    fn resolve_het_job_ids_validates_env() {
        let env = |name: &str| match name {
            "SLURM_HET_SIZE" => Some("2".to_owned()),
            "SLURM_JOB_ID_HET_GROUP_0" => Some("10".to_owned()),
            "SLURM_JOB_ID_HET_GROUP_1" => Some("11".to_owned()),
            _ => None,
        };
        assert_eq!(
            resolve_het_job_ids(&[0, 1], env).unwrap(),
            [JobId(10), JobId(11)]
        );
        assert!(resolve_het_job_ids(&[2], env).is_err());
        assert!(resolve_het_job_ids(&[0], |_| None).is_err());
        assert!(
            resolve_het_job_ids(&[0], |n| (n == "SLURM_HET_SIZE").then(|| "bad".to_owned()))
                .is_err()
        );
        assert!(
            resolve_het_job_ids(&[0], |n| (n == "SLURM_HET_SIZE").then(|| "2".to_owned())).is_err()
        );
    }

    #[test]
    fn strip_alloc_only_args_keeps_step_flags_and_command() {
        let args = vecs(&[
            "-N1",
            "-w",
            "alpha",
            "--mincpus",
            "2",
            "--tmp=100",
            "-S1",
            "-B",
            "2:2:1",
            "--spot",
            "--",
            "echo",
            "--mincpus",
            "2",
        ]);
        assert_eq!(
            strip_alloc_only_args(&args),
            ["-N1", "-w", "alpha", "--", "echo", "--mincpus", "2"]
        );
    }
}
