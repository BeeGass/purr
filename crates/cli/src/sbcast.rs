//! `sbcast`: a file from the place of the command to every node of a job.

#[cfg(test)]
mod tests;

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::step::FileSpec;
use purr_core::view::JobFilter;
use purr_net::bcast_tree::{self, BcastTreePlan, Treewidth};

use crate::args::Args;
use crate::ctl::Target;
use crate::facts::{Facts, People};
use crate::send::{self, Sender, TransferStats};
use crate::{Stop, complain, launch, running};

const OPTIONS: &str = "compress?C exclude= force:f help:h jobid=j preserve:p send-libs? \
size=s timeout=t treewidth=F usage:u verbose:v version:V nodelist=w no-allocation:Z +glob:";

const HELP: &str = "\
Usage: sbcast [options] SOURCE DEST
  -f, --force                  replace what is there
  -p, --preserve               keep the times of SOURCE, and all of its mode
  -j, --jobid=JOB              the job; by default the one around this command
  -w, --nodelist=NODES         only these nodes of the job
      --glob                   allow * and ? in the target list with --force
      --send-libs[=yes|no]     the shared libraries of SOURCE too, into DEST_libs
      --exclude=DIRS           libraries under these are not sent; NONE for all
  -s, --size=SIZE              how much each message carries, as in 1m
  -t, --timeout=SECONDS        how long a node may take to answer
  -C, --compress[=lz4|none]    compress blocks with LZ4 when smaller
  -F, --treewidth=N|off        fan-out tree width (default 16; off = flat)
  -v, --verbose                what is sent where
      --help, --usage          this text
  -V, --version                the version
";

/// How long a node may take unless said otherwise.
const PATIENCE: Duration = Duration::from_mins(1);

#[derive(Debug)]
struct Options {
    source: String,
    destination: String,
    job: JobId,
    force: bool,
    preserve: bool,
    nodes: Option<Vec<String>>,
    libraries: bool,
    exclude: String,
    block: usize,
    patience: Duration,
    compress: bool,
    treewidth: Treewidth,
    verbose: bool,
}

/// The options that environment variables stand for.
fn from_environment(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let flags = [("FORCE", "force"), ("PRESERVE", "preserve")];
    let values = [
        ("EXCLUDE", "exclude"),
        ("SIZE", "size"),
        ("TIMEOUT", "timeout"),
        ("FANOUT", "treewidth"),
    ];
    let mut out = Vec::new();
    for (name, option) in flags {
        if var(&format!("SBCAST_{name}")).is_some() {
            out.push(format!("--{option}"));
        }
    }
    for (name, option) in values {
        if let Some(value) = var(&format!("SBCAST_{name}")) {
            out.push(format!("--{option}={value}"));
        }
    }
    if var("SBCAST_EXCLUDE").is_none()
        && let Some(value) = var("SLURM_BCAST_EXCLUDE").or_else(|| var("BCAST_EXCLUDE"))
    {
        out.push(format!("--exclude={value}"));
    }
    if var("SBCAST_FANOUT").is_none()
        && let Some(value) = var("SLURM_TREEWIDTH")
    {
        out.push(format!("--treewidth={value}"));
    }
    if let Some(value) = var("SBCAST_COMPRESS").or_else(|| var("SLURM_COMPRESS")) {
        if value.is_empty() {
            out.push("--compress".to_owned());
        } else {
            out.push(format!("--compress={value}"));
        }
    }
    if let Some(value) = var("SBCAST_SEND_LIBS") {
        out.push(format!("--send-libs={value}"));
    }
    out
}

/// Parses `--compress[=lz4|none]`.
fn parse_compress(value: Option<&str>) -> Option<bool> {
    let raw = value?;
    if raw.is_empty()
        || raw.eq_ignore_ascii_case("lz4")
        || raw == "1"
        || raw.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else if raw.eq_ignore_ascii_case("none")
        || raw.eq_ignore_ascii_case("off")
        || raw == "0"
        || raw.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else {
        None
    }
}

/// Parses `--treewidth=N|off`.
fn parse_treewidth(text: &str) -> Option<Treewidth> {
    if text.eq_ignore_ascii_case("off") {
        return Some(Treewidth::Off);
    }
    let width = text.parse::<usize>().ok().filter(|&w| w >= 1)?;
    Some(Treewidth::Width(width))
}

/// A size such as `512`, `64k` or `1m`.
fn size(text: &str) -> Option<usize> {
    let bytes = usize::try_from(purr_conf::grammar::bytes(text)?).ok()?;
    (bytes <= send::BLOCKS.1).then_some(bytes)
}

fn parse(args: Vec<String>, var: impl Fn(&str) -> Option<String>) -> Result<Options, Stop> {
    let mut all = from_environment(&var);
    all.extend(args);
    let args = Args::command("sbcast", OPTIONS, HELP, all, &[])?;
    let fail = |what: &str| Stop::error("sbcast", what);
    let [source, destination] = &args.operands[..] else {
        let n = args.operands.len();
        return Err(Stop::Fail(format!(
            "Need two file names, have {n} names\nTry \"sbcast --help\" for more information\n"
        )));
    };
    if args.has("no-allocation") {
        return Err(fail("--no-allocation is not supported"));
    }
    let job = args
        .get("jobid")
        .map(str::to_owned)
        .or_else(|| var("SLURM_JOB_ID"));
    let job = job.ok_or_else(|| {
        fail(
            "Need a job id to run this command.  Run from within a Slurm job or use the \
             --jobid option.",
        )
    })?;
    // A step of the job may be named; the file goes to the job's nodes all the same.
    let number = job.split_once('.').map_or(job.as_str(), |(job, _)| job);
    let job = number
        .parse()
        .map(JobId)
        .map_err(|_| fail(&format!("Invalid job id specified: {job}")))?;
    let libraries = match args.has("send-libs").then(|| args.get("send-libs")) {
        None | Some(Some("no" | "NO")) => false,
        Some(None | Some("" | "yes" | "YES")) => true,
        Some(Some(other)) => return Err(fail(&format!("Invalid --send-libs value: {other}"))),
    };
    let compress = match args.has("compress").then(|| args.get("compress")) {
        None => false,
        Some(None) => true,
        Some(Some(other)) => parse_compress(Some(other))
            .ok_or_else(|| fail(&format!("Invalid --compress value: {other}")))?,
    };
    let treewidth = match args.get("treewidth") {
        None => Treewidth::Width(bcast_tree::DEFAULT_TREEWIDTH),
        Some(text) => parse_treewidth(text)
            .ok_or_else(|| fail(&format!("Invalid --treewidth value: {text}")))?,
    };
    let block = match args.get("size") {
        Some(text) => size(text).ok_or_else(|| fail(&format!("Invalid --size value: {text}")))?,
        None => send::BLOCK,
    };
    let patience = match args.get("timeout") {
        Some(text) => {
            let seconds = purr_conf::grammar::seconds(text).filter(|s| *s > 0);
            let bad = || fail(&format!("Invalid --timeout value: {text}"));
            Duration::from_secs(seconds.ok_or_else(bad)?)
        }
        None => PATIENCE,
    };
    let nodes = args
        .get("nodelist")
        .map(|list| {
            crate::glob::consent(list, !args.has("force") || args.has("glob"))
                .map_err(|e| fail(&e))?;
            crate::glob::nodes(list).map_err(|e| fail(&e))
        })
        .transpose()?;
    Ok(Options {
        source: source.clone(),
        destination: destination.clone(),
        job,
        force: args.has("force"),
        preserve: args.has("preserve"),
        nodes,
        libraries,
        exclude: args.get("exclude").unwrap_or(send::EXCLUDE).to_owned(),
        block,
        patience,
        compress,
        treewidth,
        verbose: args.has("verbose"),
    })
}

/// A file of this host, and what is to be made of it on each node.
struct Outgoing {
    source: PathBuf,
    spec: FileSpec,
}

fn outgoing(options: &Options, source: &Path, path: String) -> std::io::Result<Outgoing> {
    let meta = std::fs::metadata(source)?;
    if !meta.is_file() {
        return Err(std::io::Error::other("Not a regular file"));
    }
    let mode = if options.preserve {
        meta.mode() & 0o7777
    } else {
        meta.mode() & 0o777 & !launch::umask()
    };
    let nanos = |seconds: i64, more: i64| seconds.saturating_mul(1_000_000_000) + more;
    let times = options.preserve.then(|| {
        (
            nanos(meta.atime(), meta.atime_nsec()),
            nanos(meta.mtime(), meta.mtime_nsec()),
        )
    });
    Ok(Outgoing {
        source: source.to_owned(),
        spec: FileSpec {
            job: options.job,
            path,
            mode,
            size: meta.len(),
            times,
            force: options.force,
            make_dir: false,
            remove: false,
        },
    })
}

/// The program and, if asked for, its libraries, with where each of them goes.
fn files(options: &Options) -> Result<Vec<Outgoing>, String> {
    let source = Path::new(&options.source);
    let cannot = |path: &Path, e: std::io::Error| {
        let path = path.display();
        format!("Can't open `{path}`: {}", send::words(&e))
    };
    let destination = if options.destination.starts_with('/') {
        options.destination.clone()
    } else {
        let here = std::env::current_dir().map_err(|e| cannot(Path::new("."), e))?;
        here.join(&options.destination).display().to_string()
    };
    let first = outgoing(options, source, destination.clone()).map_err(|e| cannot(source, e))?;
    let mut files = vec![first];
    if options.libraries {
        for library in send::libraries(source, &options.exclude)? {
            let name = library.file_name().unwrap_or_default().to_string_lossy();
            let path = format!("{destination}_libs/{name}");
            let mut one = outgoing(options, &library, path).map_err(|e| cannot(&library, e))?;
            one.spec.make_dir = true;
            files.push(one);
        }
    }
    Ok(files)
}

/// The nodes that the files go to.
fn nodes(options: &Options, home: &Target) -> Result<Vec<String>, String> {
    let sel = purr_core::msg::JobSel::job(options.job);
    let view = home
        .connect()
        .and_then(|mut c| {
            c.jobs(JobFilter {
                jobs: vec![sel.clone()],
                ..JobFilter::default()
            })
        })
        .map_err(|e| e.to_string())?;
    let job = running::named(&view, &sel)?;
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let held = facts.node_names(job);
    let Some(wanted) = &options.nodes else {
        return Ok(held.into_iter().map(str::to_owned).collect());
    };
    if wanted.iter().any(|n| crate::glob::magic(n)) {
        return crate::glob::resolve(wanted, &held);
    }
    if let Some(other) = wanted.iter().find(|n| !held.contains(&n.as_str())) {
        return Err(format!("Node {other} is not one of job {}", job.id));
    }
    Ok(wanted.clone())
}

/// Sends the files in K-ary tree waves bounded by `--treewidth`. Returns what went wrong.
fn spread(options: &Options, home: &Target, nodes: &[String], files: &[Outgoing]) -> Vec<String> {
    let sender = Sender {
        home,
        block: options.block,
        patience: options.patience,
        compress: options.compress,
    };
    let to = |wave: usize, parent: Option<&str>, node: &str| -> (Option<String>, TransferStats) {
        let mut node_stats = TransferStats::default();
        for file in files {
            if options.verbose {
                match parent {
                    Some(from) => eprintln!(
                        "sbcast: wave={wave} parent={from} {} to {node}:{}",
                        file.source.display(),
                        file.spec.path
                    ),
                    None => eprintln!(
                        "sbcast: wave={wave} {} to {node}:{}",
                        file.source.display(),
                        file.spec.path
                    ),
                }
            }
            match sender.send_with_stats(node, &file.spec, &file.source) {
                Ok(one) => node_stats.merge(one),
                Err(why) => {
                    return (
                        Some(format!("REQUEST_FILE_BCAST({node}): {why}")),
                        node_stats,
                    );
                }
            }
        }
        (None, node_stats)
    };

    let plan = BcastTreePlan::build_with_mode(nodes, options.treewidth);
    let mut wrong = Vec::new();
    let mut total = TransferStats::default();
    let to = &to;

    if let Some(root) = plan.root.as_deref() {
        let (err, stats) = to(0, None, root);
        wrong.extend(err);
        total.merge(stats);
    }

    let max_workers = match options.treewidth {
        Treewidth::Off => nodes.len().max(1),
        Treewidth::Width(width) => width.max(1),
    };
    for (idx, wave) in plan.waves.iter().enumerate() {
        let wave_num = idx + 1;
        let edges: Vec<(&str, &str)> = wave
            .iter()
            .flat_map(|(parent, children)| {
                children
                    .iter()
                    .map(move |child| (parent.as_str(), child.as_str()))
            })
            .collect();
        for group in edges.chunks(max_workers) {
            std::thread::scope(|scope| {
                let sending: Vec<_> = group
                    .iter()
                    .map(|&(parent, node)| scope.spawn(move || to(wave_num, Some(parent), node)))
                    .collect();
                for one in sending {
                    match one.join() {
                        Ok((err, stats)) => {
                            wrong.extend(err);
                            total.merge(stats);
                        }
                        Err(_) => wrong.push("a sender failed".into()),
                    }
                }
            });
        }
    }

    if options.verbose {
        eprintln!(
            "sbcast: raw_bytes={} wire_bytes={} lz4_blocks={} raw_blocks={} ratio={:.2}x treewidth={} waves={}",
            total.raw_bytes,
            total.wire_bytes,
            total.lz4_blocks,
            total.raw_blocks,
            total.ratio(),
            plan.treewidth,
            plan.depth()
        );
    }
    wrong
}

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args, |name| std::env::var(name).ok()) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    let home = Target::own();
    let nodes = match nodes(&options, &home) {
        Ok(nodes) => nodes,
        Err(why) => {
            complain!("sbcast", "{why}");
            return 1;
        }
    };
    let files = match files(&options) {
        Ok(files) => files,
        Err(why) => {
            complain!("sbcast", "{why}");
            return 255;
        }
    };
    let wrong = spread(&options, &home, &nodes, &files);
    for why in &wrong {
        complain!("sbcast", "{why}");
    }
    i32::from(!wrong.is_empty())
}
