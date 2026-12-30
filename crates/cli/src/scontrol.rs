//! scontrol: shows what the controller knows, and changes jobs, nodes and partitions.

use std::borrow::Cow;
use std::fmt::Display;
use std::io::{BufRead, IsTerminal};

use purr_net::ClientMsg;

use crate::agent;
use crate::args::Args;
use crate::ctl::{Controller, CtlError, Target};
use crate::multi;
use crate::text;

mod assoc_mgr;
mod control;
pub mod ecosystem;
mod part_update;
mod processes;
mod query;
#[cfg(target_os = "linux")]
pub(crate) use query::license;
pub(crate) mod reservations;
pub(crate) mod show;
mod token;
mod topology;
pub(crate) mod update;
mod wait;

const OPTIONS: &str = "all:a details:d oneliner:o quiet:Q verbose:v version:V help:h clusters=M \
json? yaml? federation: future:F local: sibling: +glob:";

const HELP: &str = "\
Usage: scontrol [options] [command]
  -a, --all             include hidden partitions
  -d, --details         more about jobs and nodes
  -M, --clusters=name   the cluster to talk to
  -o, --oneliner        one line for each record
  -Q, --quiet           no messages about failures
      --json            JSON (show job, show node, show partition, show licenses)
      --glob            expand wildcards for one explicit control command
  -h, --help            this text
  -V, --version         the version

Commands, which may be abbreviated:
  show job|node|partition|step [id]
  show config
  show reservation [name]
  show assoc_mgr [accounts=..] [users=..] [qos=..] [flags=users,assoc,qos]
  show bbstat|burstbuffer [name]
  show power [nodes]
  show hostnames|hostlist|hostlistsorted <list>
  create reservation key=value ...
  delete ReservationName=..
  hold|uhold|release|suspend|resume <job list>
  top <job,job,...>      move jobs to the front of their matching queue
  requeue|requeuehold [incomplete] <job list>
  update JobId=..|NodeName=..|PartitionName=..|ReservationName=.. key=value ...
  write batch_script <job> [file|-]
  write config [file]    save the active configuration with a timestamp
  wait_job <job>         wait for the current attempt on all its nodes
  listpids [job[.step]] [node]    list process IDs on one node
  pidinfo <pid>          job and scheduled end of a local process
  notify <job> <message> send one line to a running job
  ping, reconfigure, shutdown
  reboot [ASAP] [FORCE] [nextstate=RESUME|DOWN] [reason=TEXT] NODES
  cancel_reboot NODES
  token [username=name] [lifespan=seconds|infinite] [scope=path]
";

/// Commands, each with the shortest abbreviation it is known by.
const COMMANDS: &[(&str, usize)] = &[
    ("show", 2),
    ("token", 3),
    ("top", 3),
    ("update", 2),
    ("hold", 4),
    ("holdu", 5),
    ("uhold", 2),
    ("release", 3),
    ("requeue", 3),
    ("requeuehold", 8),
    ("suspend", 2),
    ("resume", 3),
    ("ping", 2),
    ("reconfigure", 3),
    ("shutdown", 5),
    ("reboot", 3),
    ("cancel_reboot", 7),
    ("write", 2),
    ("wait_job", 2),
    ("listpids", 4),
    ("pidinfo", 4),
    ("notify", 3),
    ("cluster", 2),
    ("create", 2),
    ("delete", 3),
    ("all", 3),
    ("details", 3),
    ("oneliner", 3),
    ("quiet", 4),
    ("help", 2),
    ("version", 4),
    ("quit", 4),
    ("exit", 4),
];

/// What `show` takes.
const ENTITIES: &[(&str, usize)] = &[
    ("jobs", 1),
    ("jobid", 4),
    ("nodes", 1),
    ("partitions", 1),
    ("steps", 2),
    ("configuration", 1),
    ("daemons", 2),
    ("aliases", 2),
    ("hostnames", 5),
    ("hostlist", 5),
    ("hostlistsorted", 9),
    ("reservations", 3),
    ("reservationname", 12),
    ("licenses", 2),
    ("assoc_mgr", 5),
    ("topology", 4),
    ("bbstat", 2),
    ("burstbuffer", 2),
    ("power", 3),
];

fn keyword(table: &[(&'static str, usize)], word: &str) -> Option<&'static str> {
    let word = word.to_ascii_lowercase();
    let mut all = table.iter();
    let found = all.find(|(name, least)| word.len() >= *least && name.starts_with(&word));
    found.map(|k| k.0)
}

/// The words of a typed line; quotes keep blanks together.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            None if c.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

/// The settings of a run, which typed commands can change.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal CLI flags (all, glob, details, oneliner, quiet, json, agent)
#[derive(Clone, Copy, Debug, Default)]
struct Options {
    all: bool,
    glob: bool,
    details: bool,
    oneliner: bool,
    quiet: bool,
    json: bool,
    /// Agent mode.
    agent: bool,
}

/// One run of scontrol.
struct Scontrol {
    options: Options,
    target: Target,
    /// The cluster was named with `-M` or `SLURM_CLUSTERS`.
    named: bool,
    status: i32,
    /// Something was asked to be changed.
    acted: bool,
}

impl Scontrol {
    fn fail(&mut self, message: impl Display) {
        self.status = 1;
        if !self.options.quiet {
            eprintln!("{message}");
        }
    }

    /// The controller could not be asked; `call` is Slurm's name for what was tried.
    fn lost(&mut self, call: &str, why: &CtlError) {
        self.status = 1;
        if self.named {
            multi::unreachable("scontrol", &self.target, why);
        } else {
            eprintln!("{call} error: {why}");
        }
    }

    fn ask<T>(
        &mut self,
        call: &str,
        question: impl FnOnce(&mut Controller) -> Result<T, CtlError>,
    ) -> Option<T> {
        match self.target.connect().and_then(|mut c| question(&mut c)) {
            Ok(found) => Some(found),
            Err(why) => {
                self.lost(call, &why);
                None
            }
        }
    }

    /// Agent mode, and no option asked for Slurm's own format.
    const fn answers_programs(&self) -> bool {
        self.options.agent && !self.options.json && !self.options.oneliner
    }

    /// Writes records, separated by empty lines unless each is a line.
    fn records(&self, records: &[Vec<String>]) {
        let (between, end) = if self.options.oneliner {
            (" ", "\n")
        } else {
            ("\n   ", "\n\n")
        };
        // A field such as JobName or Comment is free text the submitter chose; everybody who
        // runs `scontrol show` sees it, so it must not be able to move their cursor or write
        // to their terminal.
        let safe = |r: &Vec<String>| -> String {
            let fields: Vec<Cow<'_, str>> = r.iter().map(|f| text::safe(f)).collect();
            fields.join(between)
        };
        let each = records.iter().map(|r| format!("{}{end}", safe(r)));
        crate::emit(&each.collect::<String>());
    }

    /// Reads commands until the input ends or one of them says so.
    fn prompt(&mut self) {
        let terminal = std::io::stdin().is_terminal() && !self.options.agent;
        let mut lines = std::io::stdin().lock().lines();
        loop {
            if terminal {
                crate::emit("scontrol: ");
            }
            let Some(Ok(line)) = lines.next() else { break };
            if !self.execute(&words(&line)) {
                break;
            }
        }
    }

    /// Carries out one command. False ends the prompt.
    fn execute(&mut self, words: &[String]) -> bool {
        let Some((first, rest)) = words.split_first() else {
            return true;
        };
        let Some(verb) = keyword(COMMANDS, first) else {
            self.fail(format_args!("invalid keyword: {first}"));
            return true;
        };
        match verb {
            "show" => self.show(rest),
            "update" => self.update(rest),
            "create" => self.create(rest),
            "delete" => self.delete(rest),
            "ping" => self.ping(),
            "reconfigure" => self.order("slurm_reconfigure", &ClientMsg::Reconfigure),
            "shutdown" => self.order("slurm_shutdown", &ClientMsg::Shutdown),
            "reboot" | "cancel_reboot" => self.reboot(verb == "cancel_reboot", rest),
            "write" => self.write_script(rest),
            "wait_job" => self.wait_job(rest),
            "notify" => self.notify_job(rest),
            "listpids" | "pidinfo" => self.processes(verb, rest),
            "token" => self.token(rest),
            "cluster" => self.switch(rest),
            "all" => self.options.all = true,
            "details" => self.options.details = true,
            "oneliner" => self.options.oneliner = true,
            "quiet" => self.options.quiet = true,
            "help" => crate::emit(HELP),
            "version" => crate::emit(&format!("{}\n", text::VERSION)),
            "quit" | "exit" => return false,
            verb => self.control(verb, rest),
        }
        true
    }

    /// `cluster name` talks to another cluster from here on; `cluster` to the own one.
    fn switch(&mut self, words: &[String]) {
        let name = words.first().map(String::as_str);
        match multi::single("scontrol", name) {
            Ok(target) => {
                self.target = target;
                self.named = name.is_some();
            }
            Err(status) => self.status = status,
        }
    }
}

/// Runs `scontrol`.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let args = match Args::command("scontrol", OPTIONS, HELP, args, &[]) {
        Ok(args) => args,
        Err(stop) => return stop.report(),
    };
    if args.has("yaml") {
        crate::complain!("scontrol", "--yaml is not supported, use --json");
        return 1;
    }
    for name in ["federation", "local", "sibling"] {
        if args.has(name) {
            crate::complain!("scontrol", "--{name}: there are no federations");
        }
    }
    let list = args.get("clusters").map(str::to_owned);
    if args.has("glob") && args.operands.is_empty() {
        crate::complain!("scontrol", "--glob requires a command on the same line");
        return 1;
    }
    let list = multi::list(list, &|name| std::env::var(name).ok());
    let command = args.operands.first().and_then(|v| keyword(COMMANDS, v));
    let permitted = matches!(
        command,
        Some("show" | "ping" | "wait_job" | "listpids" | "pidinfo")
    ) || args.has("glob") && args.has("clusters");
    let target = match multi::select_one("scontrol", list.as_deref(), permitted) {
        Ok(target) => target,
        Err(status) => return status,
    };
    let mut scontrol = Scontrol {
        options: Options {
            all: args.has("all"),
            glob: args.has("glob"),
            details: args.has("details"),
            oneliner: args.has("oneliner"),
            quiet: args.has("quiet"),
            json: args.has("json"),
            agent: agent::on(),
        },
        target,
        named: list.is_some(),
        status: 0,
        acted: false,
    };
    // These options name a format.
    if !scontrol.answers_programs() {
        agent::as_slurm();
    }
    if args.operands.is_empty() {
        scontrol.prompt();
    } else {
        scontrol.execute(&args.operands);
    }
    if scontrol.answers_programs() && scontrol.acted && scontrol.status == 0 {
        agent::ok();
    }
    scontrol.status
}

#[cfg(test)]
mod tests;
