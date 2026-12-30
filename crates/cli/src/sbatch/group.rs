//! One batch script per heterogeneous component, or shared script across `:` / `#SBATCH hetjob`.

use std::io::Write;

use super::{
    CMD, Controller, CtlError, Halt, Job, Script, Source, check, launch, plugins,
    prepare_with_script, read, read_args, read_options, script, wait, words,
};
use crate::ctl::Target;
use crate::launch::{Cmd, Given, Settings};
use crate::opts::Order;
use crate::{agent, json::Json, multi};
use purr_core::ids::JobId;
use purr_core::msg::Reply;
use purr_core::spec::Group;
use purr_net::{ClientMsg, Component};

const HELP: &str =
    "Usage: purr group [--json] [sbatch options] SCRIPT : [sbatch options] SCRIPT ...

Submit 2 to 32 batch jobs to this cluster. Each component can name a different
partition, device type or resource size. Use --wrap=COMMAND instead of a file.
The controller makes one placement decision covering all initial attempts.
The command prints each component's job ID, in submission order.
";

/// Splits `sbatch` arguments on top-level standalone `:` separators before `--`.
fn split_components(args: &[String]) -> Result<Vec<&[String]>, Halt> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    for (idx, arg) in args.iter().enumerate() {
        if arg == "--" {
            break;
        }
        if arg == ":" {
            parts.push(&args[start..idx]);
            start = idx + 1;
        }
    }
    parts.push(&args[start..]);
    if parts.len() > Group::MAX {
        return Err(CMD.fail("Heterogeneous job cannot have more than 32 components"));
    }
    if parts.len() > 1 && parts.iter().any(|part| part.is_empty()) {
        return Err(CMD.fail("Empty heterogeneous job component specification"));
    }
    Ok(parts)
}

/// Parses `#SBATCH` / `#SLURM` directive lines before the first command, splitting stanzas at
/// `#SBATCH hetjob`.
pub(super) fn directive_stanzas(text: &[u8]) -> Result<Vec<Vec<Given>>, Halt> {
    let mut stanzas = vec![Vec::new()];
    let mut foreign = false;
    for (index, line) in String::from_utf8_lossy(text).lines().enumerate() {
        let rest = if let Some(rest) = line.strip_prefix("#SBATCH") {
            rest
        } else if let Some(rest) = line.strip_prefix("#SLURM") {
            CMD.complain(
                "Change from #SLURM to #SBATCH in your script and verify the options are valid \
                 in sbatch",
            );
            rest
        } else if line.trim().is_empty() || line.trim_start().starts_with('#') {
            foreign |= line.starts_with("#PBS") || line.starts_with("#BSUB");
            continue;
        } else {
            break;
        };
        let given_words = words(rest)
            .map_err(|why| CMD.usage(&format!("Invalid directive on line {}: {why}", index + 1)))?;
        if given_words.as_slice() == ["hetjob"] {
            if stanzas.len() >= Group::MAX {
                return Err(CMD.fail("Heterogeneous job cannot have more than 32 components"));
            }
            stanzas.push(Vec::new());
            continue;
        }
        let (options, operands) = read_args(CMD, Order::Any, given_words)?;
        if let Some(word) = operands.first() {
            let why = format!("Invalid directive found in batch script: {word}");
            return Err(CMD.usage(&why));
        }
        if let Some(current) = stanzas.last_mut() {
            current.extend(options);
        }
    }
    if foreign {
        CMD.say("warning: #PBS and #BSUB lines are ignored; write them as #SBATCH lines");
    }
    Ok(stanzas)
}

/// Sets or replaces `key=value` inside a NUL-terminated environment blob.
fn set_env_var(blob: &mut Vec<u8>, key: &str, value: &str) {
    let prefix = format!("{key}=");
    let prefix_bytes = prefix.as_bytes();
    let mut entries: Vec<Vec<u8>> = blob
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty() && !entry.starts_with(prefix_bytes))
        .map(<[u8]>::to_vec)
        .collect();
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by caller-supplied env key and value lengths
    let mut entry = Vec::with_capacity(prefix_bytes.len().saturating_add(value.len()));
    entry.extend_from_slice(prefix_bytes);
    entry.extend_from_slice(value.as_bytes());
    entries.push(entry);
    blob.clear();
    for item in entries {
        blob.extend_from_slice(&item);
        blob.push(0);
    }
}

/// Parses CLI options into a `Settings` snapshot for locating scripts and checking race flags.
fn cli_settings(cmd: Cmd, typed: &[Given]) -> Result<Settings, Halt> {
    let mut line = Settings::default();
    line.apply_all(cmd, Source::Cli, typed)?;
    if line.race_group.is_some() != line.cancel_losers_on.is_some() {
        return Err(cmd.fail("supply --race-group and --cancel-losers-on together"));
    }
    Ok(line)
}

/// Entry point for `sbatch`, routing single jobs directly and `:` or `#SBATCH hetjob`
/// submissions through `ClientMsg::Group`.
pub(super) fn run_sbatch(cmd: Cmd, args: &[String]) -> Result<i32, Halt> {
    plugins::load(cmd);
    let members = split_components(args)?;
    if members.len() == 1 {
        let (typed, operands) = read_options(cmd, args)?;
        let line = cli_settings(cmd, &typed)?;
        let loaded = script(&line, &operands)?;
        check(&loaded.text)?;
        let mut stanzas = directive_stanzas(&loaded.text)?;
        if stanzas.len() == 1 {
            let header = stanzas.pop().unwrap_or_default();
            let job =
                prepare_with_script(cmd, &typed, &operands, false, args, &line, loaded, header)?;
            return super::submit(cmd, &job);
        }
        // `#SBATCH hetjob` stanzas: CLI options before script apply to component 0.
        let empty_line = Settings::default();
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=directive_stanzas enforces 2..=Group::MAX (32)
        let mut jobs = Vec::with_capacity(stanzas.len());
        for (idx, header) in stanzas.into_iter().enumerate() {
            let (comp_typed, comp_words, comp_line) = if idx == 0 {
                (&typed[..], &operands[..], &line)
            } else {
                (&[][..], &operands[..], &empty_line)
            };
            let job = prepare_with_script(
                cmd,
                comp_typed,
                comp_words,
                false,
                args,
                comp_line,
                loaded.clone(),
                header,
            )?;
            jobs.push(job);
        }
        return submit_hetjob(cmd, jobs);
    }
    let jobs = prepare_cli_hetjob(cmd, &members, args)?;
    submit_hetjob(cmd, jobs)
}

struct ParsedMember {
    typed: Vec<Given>,
    operands: Vec<String>,
    line: Settings,
}

fn prepare_cli_hetjob(
    cmd: Cmd,
    members: &[&[String]],
    full_args: &[String],
) -> Result<Vec<Job>, Halt> {
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=split_components enforces 2..=Group::MAX (32)
    let mut parsed = Vec::with_capacity(members.len());
    for slice in members {
        let (typed, operands) = read_options(cmd, slice)?;
        let line = cli_settings(cmd, &typed)?;
        parsed.push(ParsedMember {
            typed,
            operands,
            line,
        });
    }
    let last_has_script = parsed
        .last()
        .is_some_and(|m| m.line.wrap.is_none() && !m.operands.is_empty());
    let any_has_script_or_wrap = parsed
        .iter()
        .any(|m| m.line.wrap.is_some() || !m.operands.is_empty());
    let shared: Option<(Script, Vec<String>, Vec<Vec<Given>>)> = if last_has_script {
        let last = parsed
            .last()
            .ok_or_else(|| cmd.fail("Empty heterogeneous job component specification"))?;
        let loaded = script(&last.line, &last.operands)?;
        check(&loaded.text)?;
        let stanzas = directive_stanzas(&loaded.text)?;
        Some((loaded, last.operands.clone(), stanzas))
    } else if !any_has_script_or_wrap {
        let first = parsed
            .first()
            .ok_or_else(|| cmd.fail("Empty heterogeneous job component specification"))?;
        let loaded = script(&first.line, &[])?;
        check(&loaded.text)?;
        let stanzas = directive_stanzas(&loaded.text)?;
        Some((loaded, Vec::new(), stanzas))
    } else {
        None
    };

    let needs_shared = parsed
        .iter()
        .any(|m| m.line.wrap.is_none() && m.operands.is_empty());
    if needs_shared
        && let Some((_, _, stanzas)) = &shared
        && stanzas.len() > 1
        && stanzas.len() != parsed.len()
    {
        return Err(cmd.fail("Number of #SBATCH hetjob stanzas does not match CLI component count"));
    }

    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=parsed.len() bounded by 2..=Group::MAX (32)
    let mut jobs = Vec::with_capacity(parsed.len());
    for (idx, member) in parsed.iter().enumerate() {
        let (loaded, words, header) = if member.line.wrap.is_some() || !member.operands.is_empty() {
            let loaded = script(&member.line, &member.operands)?;
            check(&loaded.text)?;
            let mut stanzas = directive_stanzas(&loaded.text)?;
            if stanzas.len() > 1 {
                if let Some((shared_script, shared_words, shared_stanzas)) = &shared
                    && loaded.text == shared_script.text
                    && member.operands == *shared_words
                {
                    let stanza = shared_stanzas.get(idx).cloned().unwrap_or_default();
                    jobs.push(prepare_with_script(
                        cmd,
                        &member.typed,
                        &member.operands,
                        false,
                        full_args,
                        &member.line,
                        loaded,
                        stanza,
                    )?);
                    continue;
                }
                return Err(
                    cmd.fail("#SBATCH hetjob cannot be combined with per-component scripts")
                );
            }
            let header = stanzas.pop().unwrap_or_default();
            (loaded, member.operands.as_slice(), header)
        } else if let Some((shared_script, shared_words, shared_stanzas)) = &shared {
            let stanza = if shared_stanzas.len() == parsed.len() {
                shared_stanzas.get(idx).cloned().unwrap_or_default()
            } else {
                shared_stanzas.first().cloned().unwrap_or_default()
            };
            (shared_script.clone(), shared_words.as_slice(), stanza)
        } else {
            return Err(cmd.fail("Each heterogeneous job component needs a script or --wrap"));
        };
        let job = prepare_with_script(
            cmd,
            &member.typed,
            words,
            false,
            full_args,
            &member.line,
            loaded,
            header,
        )?;
        jobs.push(job);
    }
    Ok(jobs)
}

fn submit_hetjob(cmd: Cmd, jobs: Vec<Job>) -> Result<i32, Halt> {
    let count = jobs.len() as u32;
    let first_set = jobs
        .first()
        .map(|j| j.set.clone())
        .ok_or_else(|| cmd.fail("Empty heterogeneous job component specification"))?;
    let requested_cluster = first_set.clusters.clone();
    for job in &jobs {
        if job.set.race_group.is_some() {
            return Err(cmd.fail("heterogeneous group components cannot use --race-group"));
        }
        if job.set.test_only {
            return Err(cmd.fail("heterogeneous group components do not accept --test-only"));
        }
        if job.set.clusters != requested_cluster {
            return Err(cmd.fail("heterogeneous group components must target the same cluster"));
        }
    }
    let target = requested_cluster
        .as_deref()
        .map(|list| multi::single(cmd.name(), Some(list)).map_err(Halt))
        .transpose()?;
    let connect = || {
        target
            .as_ref()
            .map_or_else(Controller::connect, Target::connect)
    };
    let mut ctl = connect().map_err(|e| launch::refused(cmd, &e.into(), false))?;
    cmd.warn_qos(&first_set, &mut ctl);

    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=jobs.len() bounded by 2..=Group::MAX (32)
    let mut components = Vec::with_capacity(jobs.len());
    for (idx, mut job) in jobs.into_iter().enumerate() {
        ctl.resolve_submission(&mut job.spec)
            .map_err(|e| launch::refused(cmd, &e.into(), false))?;
        set_env_var(&mut job.env, "SLURM_HET_SIZE", &count.to_string());
        set_env_var(&mut job.env, "SLURM_HET_GROUP", &idx.to_string());
        components.push(Component {
            spec: Box::new(job.spec),
            script: job.script,
            env: job.env,
        });
    }
    let reply = ctl
        .reply(&ClientMsg::Group(components))
        .map_err(|e| launch::refused(cmd, &e.into(), false))?;
    launch::pass_on(cmd, &mut ctl);
    let cluster = target.as_ref().map(|t| t.name.as_str());
    match reply {
        Reply::Submitted { job: first, .. } => {
            for id in (Group { first, count }).jobs() {
                plugins::submitted(cmd, id, None);
            }
            let mut out = std::io::stdout().lock();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=broken pipe on stdout after accepted submission is not a failure
            let _ = match cluster {
                _ if first_set.parsable => {
                    let suffix = cluster.map(|c| format!(";{c}")).unwrap_or_default();
                    writeln!(out, "{first}{suffix}")
                }
                _ if agent::speaks() => {
                    let line = Json::compact(|j| {
                        j.str("schema", agent::SCHEMA);
                        j.raw("job", first);
                        j.raw("het_size", count);
                        if let Some(cluster) = cluster {
                            j.str("cluster", cluster);
                        }
                        agent::notes(j);
                    });
                    out.write_all(line.as_bytes())
                }
                _ if first_set.quiet => Ok(()),
                Some(c) => writeln!(out, "Submitted batch job {first} on cluster {c}"),
                None => writeln!(out, "Submitted batch job {first}"),
            };
            drop(out);
            if first_set.wait {
                return Ok(wait(ctl, &connect, first, count));
            }
            Ok(0)
        }
        Reply::Refused(e) => Err(launch::refused(cmd, &CtlError::Refused(e).into(), false)),
        Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => Err(cmd.fail("Unexpected message received")),
    }
}

/// Submit a heterogeneous group to the current cluster.
#[must_use]
pub fn group(args: &[String]) -> i32 {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        crate::emit(HELP);
        return 0;
    }
    launch::status(submit(args))
}

fn submit(args: &[String]) -> Result<i32, Halt> {
    let json = args.first().is_some_and(|s| s == "--json");
    let args = &args[usize::from(json)..];
    let members: Vec<_> = args.split(|s| s == ":").collect();
    if !(2..=Group::MAX).contains(&members.len()) || members.iter().any(|m| m.is_empty()) {
        return Err(CMD.fail(HELP));
    }
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=checked bound 2..=Group::MAX (32 components)
    let mut components = Vec::with_capacity(members.len());
    for args in members {
        let job = read(CMD, args)?;
        if job.set.race_group.is_some() {
            return Err(CMD.fail("heterogeneous group components cannot use --race-group"));
        }
        if job.set.test_only || job.set.clusters.is_some() || job.set.wait || job.set.quiet {
            return Err(CMD.fail(
                "group components do not accept --test-only, --clusters, --wait or --quiet",
            ));
        }
        components.push(Component {
            spec: Box::new(job.spec),
            script: job.script,
            env: job.env,
        });
    }
    let count = components.len() as u32;
    let mut ctl = Controller::connect().map_err(|e| CMD.fail(&e.to_string()))?;
    for component in &mut components {
        ctl.resolve_submission(&mut component.spec)
            .map_err(|e| CMD.fail(&e.to_string()))?;
    }
    let reply = ctl
        .reply(&ClientMsg::Group(components))
        .map_err(|e| CMD.fail(&e.to_string()))?;
    launch::pass_on(CMD, &mut ctl);
    let first = match reply {
        Reply::Submitted { job, .. } => job,
        Reply::Refused(e) => return Err(CMD.fail(&e.to_string())),
        Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => return Err(CMD.fail("unexpected group reply")),
    };
    for JobId(id) in (Group { first, count }).jobs() {
        plugins::submitted(CMD, JobId(id), None);
        if json || agent::speaks() {
            crate::emit(&Json::compact(|j| {
                j.str("schema", agent::SCHEMA);
                j.raw("group", first.0);
                j.raw("component", id - first.0);
                j.raw("job", id);
            }));
        } else {
            crate::emit(&format!("{id}\n"));
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::Key;

    fn vecs(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn split_components_respects_double_dash_and_bounds() {
        let args = vecs(&["-N1", "-w", "a", ":", "-N1", "-w", "b", "het.sh", "arg1"]);
        let parts = split_components(&args).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], ["-N1", "-w", "a"]);
        assert_eq!(parts[1], ["-N1", "-w", "b", "het.sh", "arg1"]);

        // Stop splitting after `--` so later arguments remain intact.
        let args = vecs(&["-N1", ":", "-N1", "--", "het.sh", ":", "literal"]);
        let parts = split_components(&args).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1], ["-N1", "--", "het.sh", ":", "literal"]);

        // Reject empty components.
        for bad in [
            &[":", "-N1", "a.sh"][..],
            &["-N1", "a.sh", ":"][..],
            &["-N1", ":", ":", "-N1", "a.sh"][..],
        ] {
            assert!(split_components(&vecs(bad)).is_err(), "{bad:?}");
        }

        // Reject more than Group::MAX (32) components.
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
    fn directive_stanzas_splits_on_hetjob_and_enforces_limit() {
        let script = b"#!/bin/sh\n\
            #SBATCH -N1\n\
            #SBATCH -w alpha\n\
            #SBATCH hetjob # second component\n\
            #SBATCH -N1\n\
            #SBATCH -w beta\n\
            echo hi\n";
        let stanzas = directive_stanzas(script).unwrap();
        assert_eq!(stanzas.len(), 2);
        assert_eq!(
            stanzas[0],
            [
                (Key::Nodes, Some("1".to_owned())),
                (Key::Nodelist, Some("alpha".to_owned())),
            ]
        );
        assert_eq!(
            stanzas[1],
            [
                (Key::Nodes, Some("1".to_owned())),
                (Key::Nodelist, Some("beta".to_owned())),
            ]
        );

        // Single script with no hetjob yields one stanza.
        let plain = directive_stanzas(b"#!/bin/sh\n#SBATCH -N2\necho ok\n").unwrap();
        assert_eq!(plain.len(), 1);

        // Extra tokens on `#SBATCH hetjob` are rejected.
        assert!(directive_stanzas(b"#!/bin/sh\n#SBATCH hetjob extra\n").is_err());

        // More than 32 stanzas are rejected.
        let mut huge = String::from("#!/bin/sh\n");
        for _ in 0..Group::MAX {
            huge.push_str("#SBATCH hetjob\n");
        }
        assert!(directive_stanzas(huge.as_bytes()).is_err());
    }

    #[test]
    fn set_env_var_replaces_existing_and_appends_new() {
        let mut blob = b"FOO=1\0SLURM_HET_SIZE=99\0BAR=2\0".to_vec();
        set_env_var(&mut blob, "SLURM_HET_SIZE", "2");
        set_env_var(&mut blob, "SLURM_HET_GROUP", "0");
        let entries: Vec<&str> = blob
            .split(|&b| b == 0)
            .filter(|e| !e.is_empty())
            .map(|e| std::str::from_utf8(e).unwrap())
            .collect();
        assert_eq!(
            entries,
            ["FOO=1", "BAR=2", "SLURM_HET_SIZE=2", "SLURM_HET_GROUP=0"]
        );
    }

    #[test]
    fn cli_hetjob_shares_trailing_script_and_rejects_missing_script() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("het.sh");
        std::fs::write(&path, "#!/bin/sh\n#SBATCH -c1\necho $SLURM_HET_SIZE\n").unwrap();
        let script_path = path.display().to_string();
        let args = vecs(&[
            "-N1",
            "-w",
            "alpha",
            ":",
            "-N1",
            "-w",
            "beta",
            &script_path,
            "argA",
        ]);
        let parts = split_components(&args).unwrap();
        let jobs = prepare_cli_hetjob(CMD, &parts, &args).unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].spec.res.nodelist, ["alpha"]);
        assert_eq!(jobs[1].spec.res.nodelist, ["beta"]);
        assert_eq!(jobs[0].spec.argv, ["argA"]);
        assert_eq!(jobs[1].spec.argv, ["argA"]);
        assert_eq!(jobs[0].script, jobs[1].script);

        // Component 0 with no script and component 1 using --wrap must fail.
        let bad_args = vecs(&["-N1", ":", "-N1", "--wrap", "true"]);
        let bad_parts = split_components(&bad_args).unwrap();
        assert!(prepare_cli_hetjob(CMD, &bad_parts, &bad_args).is_err());
    }
}
