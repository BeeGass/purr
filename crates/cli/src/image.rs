//! Verified image fan-out through the node daemons of a live job.

use std::collections::{BTreeSet, HashMap};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use purr_core::fanout;
use purr_core::ids::Run;
use purr_core::msg::JobSel;
use purr_core::step::{FileSpec, Knock};
use purr_core::view::JobFilter;
use purr_net::layer;

use crate::ctl::Target;
use crate::facts::{Facts, People};
use crate::send::{BLOCK, Sender};

mod source;
mod worker;

const HELP: &str = "\
Usage: purr image stage --cache DIR [--fanout=N] [--avoid-relay=NODE]
                        [--layer SHA256 FILE]... [--oci LAYOUT MANIFEST_SHA256]
       purr image run   [same options] -- COMMAND [ARG ...]

Run in a batch job. Each node uses a private directory at the same absolute
path (%N expands to its node name). A launcher reads each required blob from
the source for the first node. Verified copies feed the other nodes. Only
after every node has verified every layer does run execute the command.
";

#[derive(Clone, Copy)]
struct Blob {
    digest: [u8; 32],
    size: u64,
}

impl Blob {
    fn send(self, run: Run, cache: &str, to: &str, from: &Path) -> Result<(), String> {
        let dest = worker::directory(cache, to)?.join(layer::hex(&self.digest));
        let spec = FileSpec {
            job: run.job,
            path: dest.display().to_string(),
            size: self.size,
            mode: 0o400,
            force: true,
            ..FileSpec::default()
        };
        let msg = Knock::Layer {
            run,
            file: Box::new(spec),
            digest: self.digest,
        };
        let sender = Sender {
            home: &Target::own(),
            block: BLOCK,
            patience: Duration::from_secs(30),
            compress: false,
        };
        sender
            .transfer(to, self.size, from, &msg)
            .map_err(|why| format!("layer for {to}: {why}"))
    }

    fn argument(self) -> String {
        format!("{},{}", layer::hex(&self.digest), self.size)
    }

    fn parse(arg: &str) -> Option<Self> {
        let (id, size) = arg.split_once(',')?;
        Some(Self {
            digest: layer::parse(id)?,
            size: size.parse().ok()?,
        })
    }
}

struct Spread {
    run: Run,
    cache: String,
    nodes: Vec<String>,
    width: usize,
    skip: String,
}

fn allocation(run: Run) -> Result<Vec<String>, String> {
    let sel = JobSel::job(run.job);
    let view = Target::own()
        .connect()
        .and_then(|mut ctl| {
            ctl.jobs(JobFilter {
                jobs: vec![sel.clone()],
                ..JobFilter::default()
            })
        })
        .map_err(|e| e.to_string())?;
    let job = crate::running::named(&view, &sel)?;
    if job.run() != run || job.ending.is_some() {
        return Err("stale allocation attempt".into());
    }
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let nodes = facts.node_names(job);
    if nodes.is_empty() || nodes.len() > 65536 {
        return Err("expected 1 to 65536 nodes".into());
    }
    Ok(nodes.into_iter().map(str::to_owned).collect())
}

#[derive(Default)]
struct Traffic {
    hits: usize,
    seeded: usize,
    peer: usize,
    repaired: usize,
    bytes: u128,
}

impl Spread {
    fn step(&self, op: &str) -> Command {
        let n = self.nodes.len();
        let mut step = Command::new(purr_sys::os::this_program());
        step.arg0("srun")
            .args(["--kill-on-bad-exit=0", "--wait=0", "--mpi=none"])
            .arg(format!("--nodes={n}"))
            .arg(format!("--ntasks={n}"))
            .args(["--ntasks-per-node=1", "purr", "image", op, &self.cache])
            .arg(self.run.to_string());
        step
    }

    fn inspect(&self, blobs: &[Blob]) -> Result<Vec<bool>, String> {
        let out = self
            .step("probe")
            .args(blobs.iter().map(|b| b.argument()))
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "cache probe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let lines = String::from_utf8(out.stdout).map_err(|_| "invalid cache response")?;
        let mut seen = HashMap::new();
        for line in lines.lines() {
            let Some((node, reply)) = line
                .strip_prefix("purr-layer ")
                .and_then(|s| s.split_once(' '))
            else {
                continue;
            };
            if !matches!(reply, "hit" | "miss") || seen.insert(node, reply == "hit").is_some() {
                return Err(format!("invalid cache report from {node}"));
            }
        }
        self.nodes
            .iter()
            .map(|node| {
                seen.get(node.as_str())
                    .copied()
                    .ok_or_else(|| format!("no cache report from {node}"))
            })
            .collect()
    }

    fn stage(&self, src: &source::Source, traffic: &mut Traffic) -> Result<(), String> {
        let blob = src.blob;
        let mut hits = self.inspect(&[blob])?;
        traffic.hits += hits.iter().filter(|v| **v).count();
        if !hits[0] {
            blob.send(self.run, &self.cache, &self.nodes[0], &src.path)?;
            traffic.seeded += 1;
            traffic.bytes += u128::from(blob.size);
            hits[0] = true;
        }
        if hits.iter().all(|v| *v) {
            return Ok(());
        }
        let known = hits
            .iter()
            .map(|v| if *v { '1' } else { '0' })
            .collect::<String>();
        let names = purr_core::hostlist::compress(
            &self.nodes.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let relayed = self
            .step("relay")
            .arg(blob.argument())
            .arg(self.width.to_string())
            .arg(&known)
            .arg(names)
            .arg(&self.skip)
            .status()
            .map_err(|e| e.to_string())?;
        // A lost response, a failed relay and a timed out subtree are all
        // repaired by re-reading the destinations. Never trust a send count.
        if !relayed.success() {
            eprintln!("purr image: a relay failed, checking receivers");
        }
        let arrived = self.inspect(&[blob])?;
        for (index, valid) in arrived.into_iter().enumerate() {
            if !valid {
                blob.send(self.run, &self.cache, &self.nodes[index], &src.path)?;
                traffic.repaired += 1;
            } else if hits[index] {
                continue;
            } else {
                traffic.peer += 1;
            }
            traffic.bytes += u128::from(blob.size);
        }
        Ok(())
    }
}

fn dispatch(op: &str, mut args: &[String]) -> Result<i32, String> {
    if op == "probe" || op == "relay" {
        return worker::run(op, args).map(|()| 0);
    }
    let mut sources = Vec::new();
    let mut cache = None;
    let mut width = 4;
    let mut skip = String::new();
    let mut manifest = None;
    while let Some((arg, rest)) = args.split_first() {
        args = rest;
        match (arg.as_str(), rest) {
            ("--", _) if op == "run" => break,
            ("--cache", [dir, more @ ..]) => {
                cache = Some(dir.clone());
                args = more;
            }
            ("--layer", [hash, path, more @ ..]) => {
                sources.push(source::Source::new(Path::new(path), hash, None)?);
                args = more;
            }
            ("--oci", [dir, hash, more @ ..]) if manifest.is_none() => {
                sources.extend(source::oci(dir, hash)?);
                manifest = Some(hash.strip_prefix("sha256:").unwrap_or(hash));
                args = more;
            }
            _ if arg.starts_with("--fanout=") => {
                width = arg[9..]
                    .parse()
                    .ok()
                    .filter(|n| (1..=fanout::MAX).contains(n))
                    .ok_or("fanout must be 1 to 16")?;
            }
            _ if arg.starts_with("--avoid-relay=") => arg[14..].clone_into(&mut skip),
            _ => return Err(HELP.into()),
        }
    }
    if !matches!(op, "run" | "stage")
        || (op == "run" && args.is_empty())
        || !(1..=256).contains(&sources.len())
    {
        return Err(HELP.into());
    }
    let run = crate::work::own()?;
    let nodes = allocation(run)?;
    if !skip.is_empty() && !nodes.contains(&skip) {
        return Err("unknown relay node".into());
    }
    let spread = Spread {
        run,
        cache: cache.ok_or(HELP)?,
        nodes,
        width,
        skip,
    };
    let mut traffic = Traffic::default();
    let mut seen = BTreeSet::new();
    sources.retain(|s| seen.insert(s.blob.digest));
    for source in &sources {
        spread.stage(source, &mut traffic)?;
    }
    let blobs = sources.iter().map(|s| s.blob).collect::<Vec<_>>();
    if !fanout::verified(spread.nodes.len(), &spread.inspect(&blobs)?)
        || allocation(run)? != spread.nodes
    {
        return Err("image verification failed or allocation changed".into());
    }
    let report = crate::json::Json::compact(|j| {
        j.raw("layers", blobs.len());
        j.raw("nodes", spread.nodes.len());
        j.raw("hits", traffic.hits);
        j.raw("seeds", traffic.seeded);
        j.raw("peer_copies", traffic.peer);
        j.raw("repairs", traffic.repaired);
        j.raw("verified_new_bytes", traffic.bytes);
    });
    if op == "stage" {
        crate::emit(&report);
        return Ok(0);
    }
    eprint!("{report}");
    let mut child = Command::new(&args[0]);
    child
        .args(&args[1..])
        .env("PURR_IMAGE_CACHE", &spread.cache)
        .env(
            "PURR_IMAGE_DIGESTS",
            seen.iter().map(layer::hex).collect::<Vec<_>>().join(","),
        )
        .env_remove("PURR_IMAGE_MANIFEST");
    if let Some(id) = manifest {
        child.env("PURR_IMAGE_MANIFEST", id);
    }
    if crate::agent::structured::enabled() {
        // The framing threads must outlive the user command.
        use std::os::unix::process::ExitStatusExt;
        let status = child.status().map_err(|e| {
            crate::agent::structured::problem(&crate::agent::Error::new("IO", e.to_string()));
            e.to_string()
        })?;
        return Ok(crate::agent::structured::application_exit(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
        ));
    }
    Err(child.exec().to_string())
}

/// Stage layer contents using only an existing allocation and its node links.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    if let Some((op, rest)) = args.split_first()
        && !matches!(op.as_str(), "-h" | "--help")
    {
        return dispatch(op, rest).unwrap_or_else(|why| {
            crate::complain!("purr image", "{why}");
            1
        });
    }
    crate::emit(HELP);
    i32::from(args.is_empty())
}
