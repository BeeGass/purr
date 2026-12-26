//! `sbatch`. What it reads and sends also serves `purr batch` and `purr agent run`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::job::Exit;
use purr_core::msg::{JobEvent, JobSel, Reply, Request};
use purr_core::spec::{JobKind, JobSpec};
use purr_core::view::HistoryFilter;
use purr_net::ServerMsg;

use crate::agent;
use crate::ctl::{Controller, CtlError, Target};
use crate::json::Json;
use crate::launch::{
    self, Cmd, Environment, Failure, Given, Halt, Key, Settings, Source, print, read_args, read_env,
};
use crate::opts::Order;

const CMD: Cmd = Cmd::Sbatch;

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    launch::status(read(CMD, &args).and_then(|job| submit(CMD, &job)))
}

struct Script {
    text: Vec<u8>,
    /// What the job is called unless `--job-name` says otherwise.
    name: String,
    /// The file, if the script came from one.
    path: String,
    args: Vec<String>,
}

/// The wrapped command, the script file, or standard input.
fn script(set: &Settings, operands: &[String]) -> Result<Script, Halt> {
    if let Some(command) = &set.wrap {
        if !operands.is_empty() {
            return Err(CMD.fail("Script arguments not permitted with --wrap option"));
        }
        let text = format!("#!/bin/sh\n# This script was created by sbatch --wrap.\n\n{command}\n");
        return Ok(Script {
            text: text.into_bytes(),
            name: "wrap".into(),
            path: String::new(),
            args: Vec::new(),
        });
    }
    let Some((file, args)) = operands.split_first() else {
        let mut text = Vec::new();
        std::io::stdin()
            .read_to_end(&mut text)
            .map_err(|_| CMD.fail("Unable to read the batch script"))?;
        return Ok(Script {
            text,
            name: "sbatch".into(),
            path: String::new(),
            args: Vec::new(),
        });
    };
    let (_, dir) = set.directories(CMD)?;
    let mut path = std::path::Path::new(&dir).join(file);
    if !path.exists() && !file.contains('/') {
        let search = std::env::var_os("PATH").unwrap_or_default();
        let found = std::env::split_paths(&search)
            .map(|d| d.join(file))
            .find(|p| p.is_file());
        path = found.unwrap_or(path);
    }
    let text =
        std::fs::read(&path).map_err(|_| CMD.fail(&format!("Unable to open file {file}")))?;
    let name = path.file_name().unwrap_or_default();
    Ok(Script {
        text,
        name: name.to_string_lossy().into_owned(),
        // An entry of PATH may be relative.
        path: std::path::Path::new(&dir)
            .join(&path)
            .to_string_lossy()
            .into_owned(),
        args: args.to_vec(),
    })
}

/// The words as the system passed them, which need not be text. They are the last ones.
fn raw(words: &[String]) -> Vec<OsString> {
    let mut all: Vec<OsString> = std::env::args_os().collect();
    let tail = all.split_off(all.len().saturating_sub(words.len()));
    let same = tail.len() == words.len()
        && tail
            .iter()
            .zip(words)
            .all(|(raw, word)| raw.to_string_lossy() == *word);
    if same {
        tail
    } else {
        words.iter().map(OsString::from).collect()
    }
}

/// A script that runs a command with exactly these words.
fn exec(words: &[OsString]) -> Vec<u8> {
    let mut text = b"#!/bin/sh\nexec".to_vec();
    for word in words {
        text.extend_from_slice(b" '");
        for byte in word.as_bytes() {
            match byte {
                b'\'' => text.extend_from_slice(b"'\\''"),
                byte => text.push(*byte),
            }
        }
        text.push(b'\'');
    }
    text.push(b'\n');
    text
}

fn check(text: &[u8]) -> Result<(), Halt> {
    let lines: &[&str] = if text.is_empty() {
        &["Batch script is empty!"]
    } else if text.iter().all(u8::is_ascii_whitespace) {
        &["Batch script contains only whitespace!"]
    } else if !text.starts_with(b"#!") {
        &[
            "This does not look like a batch script.  The first",
            "line must start with #! followed by the path to an interpreter.",
            "For instance: #!/bin/sh",
        ]
    } else if text.contains(&0) {
        &[
            "The Slurm controller does not allow scripts that",
            "contain a NULL character '\\0'.",
        ]
    } else if text.windows(2).any(|w| w == b"\r\n") {
        &[
            "Batch script contains DOS line breaks (\\r\\n)",
            "instead of expected UNIX line breaks (\\n).",
        ]
    } else {
        return Ok(());
    };
    for line in lines {
        CMD.complain(line);
    }
    Err(Halt(launch::exit_error()))
}

/// Splits a directive at blanks. Quotes group, a backslash takes a blank or quote as it is,
/// and an unquoted `#` starts a comment.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        let special = |n: &char| n.is_whitespace() || matches!(n, '"' | '\'' | '\\');
        match c {
            '\\' if chars.peek().is_some_and(special) => {
                word.get_or_insert_default().extend(chars.next());
            }
            _ if Some(c) == quote => quote = None,
            _ if quote.is_some() => word.get_or_insert_default().push(c),
            '"' | '\'' => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            '#' => break,
            _ if c.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

/// The options in the `#SBATCH` lines before the first command of the script.
fn directives(text: &[u8]) -> Result<Vec<Given>, Halt> {
    let mut given = Vec::new();
    let mut foreign = false;
    for line in String::from_utf8_lossy(text).lines() {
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
        let (options, operands) = read_args(CMD, Order::Any, words(rest))?;
        if let Some(word) = operands.first() {
            let why = format!("Invalid directive found in batch script: {word}");
            return Err(CMD.usage(&why));
        }
        given.extend(options);
    }
    if foreign {
        CMD.say("warning: #PBS and #BSUB lines are ignored; write them as #SBATCH lines");
    }
    Ok(given)
}

/// The environment of the job.
fn environment(set: &Settings, scope: Option<&str>) -> Result<Environment, Halt> {
    let mut caller: Environment = std::env::vars_os().collect();
    if launch::lookup(&caller, "SLURM_JOB_ID").is_some() {
        launch::drop_outer_job(&mut caller);
    }
    let export = set.export.as_deref();
    let mut env = launch::exported(caller, export);
    set.add_export_file(CMD, &mut env)?;
    set.describe(CMD, &mut env)?;
    if let Some(export) = export.filter(|e| *e != "ALL") {
        launch::put(&mut env, "SLURM_EXPORT_ENV", export);
    }
    let niceness = rustix::process::getpriority_process(None).unwrap_or(0);
    launch::put(&mut env, "SLURM_PRIO_PROCESS", niceness.to_string());
    launch::put_scope(&mut env, scope);
    Ok(env)
}

/// Where `purr agent run` puts the output of its jobs, in their working directory, which the
/// nodes have if they have anything.
const ASIDE: &str = ".purr";

/// Makes that directory, which git is told to pass over, as test runners do with their caches.
/// False if there can be none.
fn make_aside(cwd: &Path) -> bool {
    let dir = cwd.join(ASIDE);
    match std::fs::create_dir(&dir) {
        Ok(()) => {
            let _ = std::fs::write(dir.join(".gitignore"), "*\n");
            true
        }
        Err(_) => dir.is_dir(),
    }
}

/// A job that is ready to be submitted.
pub(crate) struct Job {
    pub(crate) set: Settings,
    pub(crate) spec: JobSpec,
    script: Vec<u8>,
    env: Vec<u8>,
}

/// What the cluster said to a submission.
pub(crate) struct Submitted {
    pub(crate) ctl: Controller,
    /// The cluster of `-M`.
    pub(crate) cluster: Option<Target>,
    pub(crate) reply: Reply,
}

impl Job {
    fn send(&self, cmd: Cmd, ctl: &mut Controller, test: bool) -> Result<Reply, Failure> {
        let script = Some(&self.script[..]);
        launch::try_submit(cmd, ctl, &self.spec, script, &self.env, test)
    }

    /// Submits the job to its cluster, or only has it checked there.
    pub(crate) fn submit(&self, cmd: Cmd) -> Result<Submitted, Halt> {
        let choose = |list| launch::choose_cluster(cmd, list, |ctl| self.send(cmd, ctl, true));
        let cluster = self.set.clusters.as_deref().map(choose).transpose()?;
        let test = self.set.test_only;
        let connected = cluster
            .as_ref()
            .map_or_else(Controller::connect, Target::connect);
        let mut ctl = connected.map_err(|e| launch::refused(cmd, &e.into(), test))?;
        let reply = self
            .send(cmd, &mut ctl, test)
            .map_err(|f| launch::refused(cmd, &f, test))?;
        Ok(Submitted {
            ctl,
            cluster,
            reply,
        })
    }
}

/// Reads the options and the script and puts the job together. For `purr agent run` what
/// follows `--` is the command the job runs.
pub(crate) fn read(cmd: Cmd, args: &[String]) -> Result<Job, Halt> {
    let (typed, operands) = read_args(cmd, Order::OptionsFirst, args.iter().cloned())?;
    let after = args
        .iter()
        .position(|a| a == "--")
        .map(|at| &args[at + 1..]);
    let command = cmd == Cmd::AgentRun && after == Some(&operands[..]);
    if cmd == CMD && typed.iter().any(|g| g.0 == Key::Parsable) {
        agent::as_slurm();
    }
    prepare(cmd, &typed, &operands, command, args)
}

/// Puts a job together. The words are a script with its arguments or, if `command`, what the
/// job runs. `args` is the whole command line, for the record.
pub(crate) fn prepare(
    cmd: Cmd,
    typed: &[Given],
    words: &[String],
    command: bool,
    args: &[String],
) -> Result<Job, Halt> {
    // The command line alone decides where the script comes from.
    let mut line = Settings::default();
    line.apply_all(cmd, Source::Cli, typed)?;
    let script = if command {
        let Some(program) = words.first().filter(|_| line.wrap.is_none()) else {
            return Err(cmd.fail("A command after -- or a script is needed, not both"));
        };
        let name = Path::new(program).file_name().unwrap_or_default();
        Script {
            text: exec(&raw(words)),
            name: name.to_string_lossy().into_owned(),
            path: String::new(),
            args: words.to_vec(),
        }
    } else {
        let script = script(&line, words)?;
        check(&script.text)?;
        script
    };

    let mut set = Settings::default();
    set.apply_all(CMD, Source::Script, &directives(&script.text)?)?;
    let var = |name: &str| std::env::var(name).ok();
    set.apply_all(CMD, Source::Env, &read_env(CMD, var))?;
    set.apply_all(cmd, Source::Cli, typed)?;
    launch::check_values(cmd, &set)?;
    cmd.warn_ignored(&set);
    set.place();

    let name = set.name.clone().unwrap_or(script.name);
    let mut spec = set.job_spec(cmd, JobKind::Batch, name, script.args, args)?;
    spec.script_path = script.path;
    if spec.stdio.stdout.is_none() {
        let default = if spec.array.is_some() {
            "slurm-%A_%a.out"
        } else {
            "slurm-%j.out"
        };
        // A program that runs many jobs is not to fill the checkout with their output.
        let aside = cmd == Cmd::AgentRun && !set.test_only && make_aside(Path::new(&spec.cwd));
        spec.stdio.stdout = Some(if aside {
            format!("{ASIDE}/{default}")
        } else {
            default.into()
        });
    }
    let interpreter = script.text.split(|b| *b == b'\n').next();
    let interpreter = interpreter.and_then(|line| line.strip_prefix(b"#!"));
    let interpreter = interpreter.and_then(|line| std::str::from_utf8(line).ok());
    let interpreter = interpreter.and_then(|line| line.split_whitespace().next());
    let program = words.first().filter(|_| command).map(String::as_str);
    let program = program.or(interpreter);
    launch::foresee(cmd, &set, &spec.cwd, Some(&spec.name), program);
    // Which code a result belongs to, without the program having to say it.
    let unlabelled = !spec.labels.iter().any(|l| l.0 == "commit");
    if unlabelled && (cmd == Cmd::AgentRun || agent::on()) {
        let commit = agent::head(Path::new(&spec.cwd));
        spec.labels.extend(commit.map(|id| ("commit".into(), id)));
    }
    let env = launch::blob(&environment(&set, spec.scope.as_deref())?);
    Ok(Job {
        set,
        spec,
        script: script.text,
        env,
    })
}

/// Submits a job and says which one it is, or what `--test-only` found out.
pub(crate) fn submit(cmd: Cmd, job: &Job) -> Result<i32, Halt> {
    let set = &job.set;
    let Submitted {
        ctl,
        cluster: target,
        reply,
    } = job.submit(cmd)?;
    // What a shell can catch: `job=$(purr batch ...)`.
    let bare = set.parsable || cmd == Cmd::Batch && !agent::speaks();
    let connect = || {
        target
            .as_ref()
            .map_or_else(Controller::connect, Target::connect)
    };
    let cluster = target.as_ref().map(|t| t.name.as_str());
    match reply {
        Reply::Submitted { job, tasks, known } if !set.test_only => {
            let mut out = std::io::stdout().lock();
            let _ = match cluster {
                _ if bare => {
                    let cluster = cluster.map(|c| format!(";{c}")).unwrap_or_default();
                    writeln!(out, "{job}{cluster}")
                }
                _ if agent::speaks() => {
                    let line = Json::compact(|j| {
                        j.str("schema", agent::SCHEMA);
                        j.raw("job", job);
                        if tasks > 1 {
                            j.raw("tasks", tasks);
                        }
                        if known {
                            j.raw("known", true);
                        }
                        if let Some(cluster) = cluster {
                            j.str("cluster", cluster);
                        }
                    });
                    out.write_all(line.as_bytes())
                }
                _ if set.quiet => Ok(()),
                Some(c) => writeln!(out, "Submitted batch job {job} on cluster {c}"),
                None => writeln!(out, "Submitted batch job {job}"),
            };
            drop(out);
            if set.wait {
                return Ok(wait(ctl, &connect, job, tasks));
            }
            Ok(0)
        }
        Reply::Estimate {
            start,
            ref partition,
            ref nodes,
            cost,
            left,
            ..
        } if set.test_only && agent::speaks() => {
            let quote = |j: &mut Json| agent::quote(j, start, partition, nodes, cost, left);
            crate::emit(&Json::compact(quote));
            Ok(0)
        }
        reply @ Reply::Estimate { .. } if set.test_only => {
            launch::estimate(cmd, &reply, cluster);
            Ok(0)
        }
        _ => Err(cmd.fail("Unexpected message received")),
    }
}

/// Follows the job, or every task of an array, to its end. Returns the highest exit code,
/// where a task that was killed by a signal counts as one.
fn wait(
    mut ctl: Controller,
    connect: &impl Fn() -> Result<Controller, CtlError>,
    job: JobId,
    tasks: u32,
) -> i32 {
    let mut open: BTreeSet<JobId> = (job.0..job.0 + tasks.max(1)).map(JobId).collect();
    let mut worst = 0;
    loop {
        match watch(&mut ctl, connect, &mut open, &mut worst) {
            Ok(()) => return worst,
            // Upgraded: nothing this command understands will come any more.
            Err(e @ CtlError::Version(_)) => {
                print(&format!("sbatch: error: {e}"));
                return launch::exit_error();
            }
            // The controller went away. It comes back knowing the job.
            Err(_) => {
                ctl = loop {
                    std::thread::sleep(Duration::from_millis(500));
                    if let Ok(ctl) = connect() {
                        break ctl;
                    }
                };
            }
        }
    }
}

/// How a job that ended like this counts.
fn counts(exit: Exit) -> i32 {
    if exit.signal > 0 { 1 } else { exit.code.into() }
}

/// Watches the jobs that are still open until none is left.
fn watch(
    ctl: &mut Controller,
    connect: &impl Fn() -> Result<Controller, CtlError>,
    open: &mut BTreeSet<JobId>,
    worst: &mut i32,
) -> Result<(), CtlError> {
    let finished = |reply: Reply, open: &mut BTreeSet<JobId>, worst: &mut i32| {
        if let Reply::Event(JobEvent::Finished(job)) = reply {
            *worst = (*worst).max(counts(job.exit));
            open.remove(&job.id);
        }
    };
    let mut forgotten = false;
    for job in open.clone() {
        match ctl.request(Request::Watch(job))? {
            Reply::Refused(_) => forgotten = true,
            reply => finished(reply, open, worst),
        }
    }
    if forgotten {
        // On a connection of its own: news of other jobs may still be on the way on this one,
        // and then it is not even certain which job was refused.
        settle(&mut connect()?, open, worst)?;
    }
    while !open.is_empty() {
        if let ServerMsg::Reply(reply) = ctl.receive()? {
            finished(reply, open, worst);
        }
    }
    Ok(())
}

/// The controller has purged some of these jobs, of which nothing more will be heard: their
/// records say how they went.
fn settle(
    ctl: &mut Controller,
    open: &mut BTreeSet<JobId>,
    worst: &mut i32,
) -> Result<(), CtlError> {
    let filter = HistoryFilter {
        jobs: open.iter().map(|&job| JobSel::job(job)).collect(),
        ..HistoryFilter::default()
    };
    let records = ctl.history(filter)?.jobs;
    for job in open.clone() {
        match records.iter().rfind(|record| record.id == job) {
            // Still there, so its end will be told.
            Some(record) if record.end.is_none() => {}
            Some(record) => {
                *worst = (*worst).max(counts(record.exit));
                open.remove(&job);
            }
            None => {
                print(&format!(
                    "sbatch: error: the result of job {job} is not known"
                ));
                *worst = (*worst).max(launch::exit_error());
                open.remove(&job);
            }
        }
    }
    Ok(())
}
