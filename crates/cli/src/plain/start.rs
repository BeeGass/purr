//! `purr run` and `purr batch`: a command and what it needs.

use std::collections::HashSet;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use purr_conf::grammar;
use purr_core::hostlist;
use purr_core::spec::Per;
use purr_core::view::{Answer, JobFilter, ME, Query};

use crate::args::Args;
use crate::ctl::Controller;
use crate::launch::{self, Cmd, Given, Halt, Key, plugins};
use crate::{Stop, agent, sbatch, srun, text};

pub(super) const OPTIONS: &str = "after= begin= clusters=M cpus=c deadline= gpu: gpus= help:h mem=m name=J \
gpu-sharing= io-mibps= network-mbps= metadata-ops= nvme-mib= dataset= partition=p power-watts= shards= time=t time-min= version:V +indexed-logs: +save-and-yield: +stall-after= +spot: +max-credits= +hca-bind= +hardware-profile=";

macro_rules! options {
    () => {
        "\
What it needs; these three are required
  -c, --cpus=N          hardware threads. Cores are given as a whole, so even numbers use
                        them best
  -m, --mem=SIZE        memory, as in 8G or 512M; a job that uses more is ended
  -t, --time=DURATION   how long it may run, as in 30m, 2h, 1h30m or 2d, counted from its
                        start and not while it waits
      --time-min=TIME   accept at least this much run time to start earlier
GPUs
      --gpu, --gpus=N   a whole GPU, or N of them; MODEL:N for those of one model
      --shards=N        N shares of a GPU, so that other jobs can use the rest of it
      --hca-bind=HOW    closest, verbose,closest or none for IB/RoCE ports
      --gpu-sharing=CLASS  share for inference, dev, eval or backfill
Capacity for the whole job
      --hardware-profile=NAME  site hardware profile on an exclusive partition
      --power-watts=N   power in watts
      --io-mibps=N      storage I/O in MiB per second
      --network-mbps=N  network in megabits per second
      --metadata-ops=N  storage metadata operations per second
      --nvme-mib=N      reserved NVMe scratch space in MiB
      --dataset=TAG     prefer a cached dataset
When, where and as what
      --begin=TIME      not before 04:30, tomorrow, 2027-01-11T13:00 or now+2h
      --deadline=TIME   latest finish that still allows the job to start
      --spot            defer until the next cheap UTC window
      --max-credits=N   upper limit on the credit reservation
      --after=JOBS      once these jobs or array tasks (12_[1-3]) have succeeded
                        cancelled if one of them fails
  -p, --partition=NAME  in this partition
  -M, --clusters=NAME   on this cluster
  -J, --name=NAME       what to call it, instead of what the program is called
      --indexed-logs    retain rank logs of this run or of srun steps in a batch
  -h, --help            this text
"
    };
}

const RUN: &str = concat!(
    "\
Usage: purr run --cpus=N --mem=SIZE --time=DURATION [options] [--] COMMAND [ARGUMENT]...

Runs a command in a job with what it needs and waits for it, as if it ran here: with this
terminal, environment and directory, and its exit status is returned. A job that is ended
because it runs out of time or memory returns 124 or 137, and it is said what would help.

",
    options!(),
    "\
Examples
  purr run --cpus 8 --mem 16G --time 1h -- pytest tests/
  purr run --cpus 8 --mem 16G --time 30m --gpu -- nvidia-smi
"
);

const BATCH: &str = concat!(
    "\
Usage: purr batch --cpus=N --mem=SIZE --time=DURATION [options] [--] COMMAND [ARGUMENT]...

Runs a command in a job of its own and prints the id of the job. It has this environment and
directory and goes on when you log out. What it prints is kept for two weeks: see purr logs.

      --save-and-yield  require a checkpoint to resume after a yield
      --stall-after=T   request a checkpoint after T without progress

",
    options!(),
    "\
Examples
  job=$(purr batch --cpus 16 --mem 32G --time 1d --gpu -- python train.py)
  purr logs -f $job
  purr wait $job && echo done
  purr batch --cpus 4 --mem 8G --time 1h --after $job -- python eval.py
"
);

/// What a command line asks for.
#[derive(Debug, PartialEq)]
pub(super) struct Call {
    /// In the options of `srun` and `sbatch`.
    pub(super) typed: Vec<Given>,
    pub(super) command: Vec<String>,
}

pub(super) fn read(cmd: Cmd, args: &Args) -> Result<Call, Stop> {
    let name = cmd.name();
    let missing: Vec<&str> = ["--cpus", "--mem", "--time"]
        .into_iter()
        .filter(|option| !args.has(&option[2..]))
        .collect();
    if !missing.is_empty() {
        let missing = missing.join(", ");
        return Err(Stop::Fail(format!(
            "{name}: error: A job has to say what it needs. Missing: {missing}\n\
             For example: {name} --cpus 4 --mem 8G --time 30m -- make\n"
        )));
    }
    if args.operands.is_empty() {
        return Err(Stop::error(
            name,
            "What should it run? A command is missing",
        ));
    }
    if cmd != Cmd::Batch && (args.has("save-and-yield") || args.has("stall-after")) {
        return Err(Stop::error(name, "checkpoint options require purr batch"));
    }
    let typed = options(args).map_err(|why| Stop::error(name, why))?;
    Ok(Call {
        typed,
        command: args.operands.clone(),
    })
}

/// The options in the words of `srun` and `sbatch`, or what is wrong with one.
fn options(args: &Args) -> Result<Vec<Given>, String> {
    let mut typed: Vec<Given> = vec![
        // One command, whatever a job around this one was given.
        (Key::Nodes, Some("1".into())),
        (Key::Ntasks, Some("1".into())),
    ];
    let mut put = |key: Key, value: &str| typed.push((key, Some(value.to_owned())));
    let count = |option: &str| {
        let Some(value) = args.get(option) else {
            return Ok(None);
        };
        match value.parse::<u32>() {
            Ok(n) if n > 0 => Ok(Some(value)),
            _ => Err(format!(
                "--{option} takes a number above zero, not \"{value}\""
            )),
        }
    };
    // A bare number would mean minutes and megabytes to Slurm, and something else to
    // everybody else.
    let measured = |option: &str, such: &str, fits: &dyn Fn(&str) -> bool| {
        let value = args.get(option).unwrap_or_default();
        if value.parse::<f64>().is_ok() {
            return Err(format!("--{option} {value} needs a unit, as in {such}"));
        }
        if fits(value) {
            Ok(value)
        } else {
            Err(format!(
                "--{option} is written as in {such}, not as \"{value}\""
            ))
        }
    };
    // One that is named by its model is `MODEL:N`.
    let gpus = args.get("gpus");
    let some = |v: &str| grammar::gpus(v, Per::Job).is_ok_and(|gpus| !gpus.is_empty());
    if let Some(value) = gpus.filter(|v| !some(v)) {
        return Err(format!(
            "--gpus is written as in 2 or a100:2, not as \"{value}\""
        ));
    }
    if let Some(n) = count("cpus")? {
        put(Key::CpusPerTask, n);
    }
    if let Some(profile) = args.get("hardware-profile") {
        put(Key::HardwareProfile, profile);
    }
    if let Some(value) = args.get("hca-bind") {
        put(Key::HcaBind, value);
    }
    for (name, key) in [
        ("power-watts", Key::PowerWatts),
        ("io-mibps", Key::IoMibps),
        ("network-mbps", Key::NetworkMbps),
        ("metadata-ops", Key::MetadataOps),
        ("nvme-mib", Key::NvmeMib),
        ("dataset", Key::Dataset),
        ("gpu-sharing", Key::GpuSharing),
    ] {
        if let Some(value) = args.get(name) {
            if grammar::capacity(name, value, false).is_none_or(|n| n == 0) {
                return Err(format!("invalid --{name} capacity: {value}"));
            }
            put(key, value);
        }
    }
    let size = |v: &str| grammar::memory_mb(v).is_ok_and(|mb| mb > 0);
    put(Key::Mem, measured("mem", "16G or 512M", &size)?);
    let duration = |v: &str| grammar::duration(v).is_ok();
    put(Key::Time, measured("time", "30m, 2h or 1h30m", &duration)?);
    if args.has("time-min") {
        put(
            Key::TimeMin,
            measured("time-min", "30m, 2h or 1h30m", &duration)?,
        );
    }

    match (args.has("gpu"), gpus, count("shards")?) {
        (false, None, None) => {}
        (true, None, None) => put(Key::Gpus, "1"),
        (false, Some(n), None) => put(Key::Gpus, n),
        (false, None, Some(n)) => put(Key::Gres, &format!("shard:{n}")),
        _ => return Err("Only one of --gpu, --gpus and --shards can be used".to_owned()),
    }
    if let Some(at) = args.get("begin") {
        grammar::instant(at, text::now(), false).map_err(|_| {
            format!("--begin is written as in 04:30, tomorrow, 2027-01-11T13:00 or now+2h, not as \"{at}\"")
        })?;
        put(Key::Begin, at);
    }
    if let Some(at) = args.get("deadline") {
        grammar::instant(at, text::now(), false)
            .map_err(|_| format!("invalid --deadline time {at:?}"))?;
        put(Key::Deadline, at);
    }
    let after = hostlist::split(args.get("after").unwrap_or_default());
    if !after.is_empty() {
        let succeeded = format!("afterok:{}", after.join(":"));
        if succeeded.contains('?') {
            return Err("--after waits for all jobs, use commas between ids".to_owned());
        }
        grammar::dependency(&succeeded)
            .map_err(|why| format!("--after takes job ids, as in 12,15 or 12_[1-3]\n{why}"))?;
        put(Key::Dependency, &succeeded);
        // Without this it would wait for ever once one of them has failed.
        put(Key::KillOnInvalidDep, "yes");
    }
    for (option, key) in [("partition", Key::Partition), ("clusters", Key::Clusters)] {
        if let Some(value) = args.get(option) {
            put(key, value);
        }
    }
    let called = args.get("name").map(str::to_owned);
    put(
        Key::JobName,
        &called.unwrap_or_else(|| named(&args.operands)),
    );
    if let Some(after) = args.get("stall-after") {
        put(Key::StallAfter, after);
    }
    if let Some(max) = args.get("max-credits") {
        put(Key::MaxCredits, max);
    }
    if args.has("spot") {
        typed.push((Key::Spot, None));
    }
    if args.has("save-and-yield") {
        typed.push((Key::SaveAndYield, None));
    }
    if args.has("indexed-logs") {
        typed.push((Key::IndexedLogs, None));
    }
    Ok(typed)
}

/// Programs whose name says nothing about what they run.
const LAUNCHERS: [&str; 14] = [
    "bash", "env", "exec", "fish", "nice", "node", "nohup", "run", "sh", "stdbuf", "time", "uv",
    "uvx", "zsh",
];

/// What to call a job if nobody says it: after its program, or after what that is there to
/// start: `train.py` for `env SEED=1 python train.py`.
pub(super) fn named(command: &[String]) -> String {
    let base = |word: &str| {
        let name = Path::new(word).file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    };
    let launches = |word: &str| {
        let name = base(word);
        LAUNCHERS.contains(&name.as_str()) || name.starts_with("python")
    };
    let mut words = command.iter().map(String::as_str).peekable();
    let mut name = words.next().map(base).unwrap_or_default();
    let mut found = launches(&name);
    let mut after_option = false;
    while let Some(word) = words.next().filter(|_| found) {
        let option = word.starts_with('-');
        // `--extra cuda python train.py`: what stands before a launcher belongs to the option.
        let value = after_option && words.peek().is_some_and(|next| launches(next));
        after_option = option && !word.contains('=');
        if option || value || word.contains('=') {
            continue;
        }
        // Not a name, but a whole script, as after `bash -c`.
        if word.contains(char::is_whitespace) {
            break;
        }
        name = base(word);
        found = launches(word);
    }
    name
}

/// Reads the command line, or says why not and returns the status.
fn asked(cmd: Cmd, help: &str, args: &[String]) -> Result<(Args, Call), i32> {
    use std::fmt::Write as _;
    plugins::load(cmd);
    let mut extra = Vec::new();
    plugins::add_to(&mut extra);
    let mut options = crate::args::table(OPTIONS);
    let mut text = std::borrow::Cow::Borrowed(help);
    // A site's option must never change the meaning of a built-in one.
    extra.retain(|site| !options.iter().any(|o| o.long == site.long));
    for site in &extra {
        options.push(crate::opts::Opt {
            long: site.long,
            short: None,
            takes: site.takes,
            id: site.long,
            own: true,
        });
    }
    if !extra.is_empty() && args.iter().any(|a| a == "-h" || a == "--help") {
        text.to_mut()
            .push_str("\nOptions that plugins of this cluster add:\n");
        for (name, value, description) in plugins::help() {
            if extra.iter().any(|o| o.long == name) {
                let suffix = value.map_or_else(String::new, |v| format!("={v}"));
                let _ = writeln!(text.to_mut(), "      --{name}{suffix}  {description}");
            }
        }
    }
    let args = Args::before_command_with(cmd.name(), &options, &text, args.to_vec())
        .map_err(|stop| stop.report())?;
    let mut call = read(cmd, &args).map_err(|stop| stop.report())?;
    for site in extra.into_iter().filter(|o| args.has(o.long)) {
        call.typed
            .push((site.id, args.get(site.long).map(str::to_owned)));
    }
    Ok((args, call))
}

/// `purr run`.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    match asked(Cmd::Run, RUN, &args) {
        Ok((_, call)) => launch::status(srun::launch(Cmd::Run, &call.typed, call.command, &args)),
        Err(status) => status,
    }
}

/// `purr batch`.
#[must_use]
pub fn batch(args: Vec<String>) -> i32 {
    match asked(Cmd::Batch, BATCH, &args) {
        Ok((read, call)) => launch::status(submit(&read, call, &args)),
        Err(status) => status,
    }
}

fn submit(read: &Args, mut call: Call, args: &[String]) -> Result<i32, Halt> {
    let home = super::cluster(Cmd::Batch.name(), read).map_err(Halt)?;
    let mut ctl = home
        .connect()
        .map_err(|why| launch::refused(Cmd::Batch, &why.into(), false))?;
    let dir = kept(&mut ctl).map_err(|why| Cmd::Batch.fail(&why))?;
    drop(ctl);
    let pattern = format!("{}/%j.out", dir.display().to_string().replace('%', "%%"));
    call.typed.push((Key::Output, Some(pattern)));
    let job = sbatch::prepare(Cmd::Batch, &call.typed, &call.command, true, args)?;
    sbatch::submit(Cmd::Batch, &job)
}

/// How long what a job printed is kept.
const KEPT: Duration = Duration::from_hours(14 * 24);

/// The directory for what jobs print, `~/.local/state/purr/logs/CLUSTER`: clusters often share the
/// home directories, and each of them has a job 1.
fn kept(ctl: &mut Controller) -> Result<PathBuf, String> {
    let Ok(Answer::Pong { cluster, .. }) = ctl.ask(Query::Ping) else {
        return Err("The controller does not say which cluster this is".to_owned());
    };
    let var = |name| {
        let value = std::env::var_os(name).map(PathBuf::from);
        value.filter(|path| path.is_absolute())
    };
    let state = var("XDG_STATE_HOME").or_else(|| Some(var("HOME")?.join(".local/state")));
    let state = state.ok_or("HOME is not set, so there is no place for what the job prints")?;
    let dir = state.join("purr/logs").join(cluster);
    // What jobs print may be nobody else's business.
    let made = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir);
    made.map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    sweep(&dir, ctl);
    Ok(dir)
}

/// True if a file was written to within this time.
fn fresh(path: &Path, within: Duration) -> bool {
    let changed = path.metadata().and_then(|m| m.modified());
    changed.is_ok_and(|at| at.elapsed().map_or(true, |age| age < within))
}

/// Removes, once a day, what jobs printed that have been over for long. Failing to is no reason
/// not to submit.
fn sweep(dir: &Path, ctl: &mut Controller) {
    let last = dir.join(".swept");
    // From within a scope only its own jobs can be seen.
    if fresh(&last, Duration::from_hours(24)) || agent::scope().is_some() {
        return;
    }
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort sweep marker update; failure does not block submission
    let _ = std::fs::write(&last, "");
    // One that has printed nothing for two weeks may still be running.
    let filter = JobFilter {
        uids: vec![ME],
        brief: true,
        ..JobFilter::default()
    };
    let Ok(view) = ctl.jobs(filter) else { return };
    let there: HashSet<String> = view.jobs.iter().map(|j| format!("{}.out", j.id)).collect();
    let removed = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let removed = removed.filter(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        let id = name.strip_suffix(".out").map(str::parse::<u32>);
        matches!(id, Some(Ok(_)))
            && !there.contains(&name)
            && !fresh(&entry.path(), KEPT)
            && std::fs::remove_file(entry.path()).is_ok()
    });
    let removed = removed.count();
    if removed > 0 && !agent::on() {
        let job = if removed == 1 { "job" } else { "jobs" };
        eprintln!("purr batch: removed what {removed} {job} printed more than two weeks ago");
    }
}
