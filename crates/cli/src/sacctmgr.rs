//! sacctmgr: accounts, users, QOS and their limits. The controller keeps them itself; there
//! is no database daemon.

use std::io::{BufRead, IsTerminal};
use std::time::Duration;

use purr_core::acct::op::Op;
use purr_core::acct::{Outcome, PreemptMode, Preempted};
use purr_core::cluster::ClusterConfig;
use purr_core::msg::{Reply, Request};
use purr_core::view::accounting::AccountsView;
use purr_core::view::{Answer, ClusterView, Query};

use crate::ctl::Controller;
use crate::text;

mod change;
mod fields;
mod file;
mod list;
mod words;

#[cfg(target_os = "linux")]
pub(crate) use list::tres_id;
pub(crate) use list::{table, tree};
use words::{Subject, Verb};

const HELP: &str = "\
sacctmgr [OPTIONS] [COMMAND]
  -i, --immediate     commit changes without asking
  -n, --noheader      no header lines
  -p, --parsable      output delimited by '|', with one at the end
  -P, --parsable2     the same without the one at the end
  -r, --readonly      change nothing
  -s, --associations  show associations with accounts and users
      --json          JSON output for show commands
  -Q, --quiet         no messages
  -V, --version       the version
  -h, --help          this text
Commands:
  add|create      account|user|qos|coordinator|cluster|resource ...
  delete|remove   account|user|qos|coordinator|cluster|resource where ...
  modify          account|user|qos|cluster|resource where ... set ...
  show|list       account|association|cluster|configuration|problem|qos|reservations|resource|tres|user|wckey [where ...] [format=...]
  dump CLUSTER    [file=NAME]
  load FILE       [clean] [cluster=NAME]
Without a command, commands are read from standard input.
";

/// How long the question before a change waits for an answer.
const DECIDE: Duration = Duration::from_secs(30);

/// How a QOS says what happens to a job it preempts.
pub(crate) fn preempt_mode(mode: PreemptMode) -> String {
    let action = match mode.action {
        Preempted::Cluster => "cluster",
        Preempted::Cancel => "cancel",
        Preempted::Requeue => "requeue",
        Preempted::Suspend => "suspend",
    };
    let gang = if mode.gang { ",gang" } else { "" };
    let within = if mode.within { ",within" } else { "" };
    format!("{action}{gang}{within}")
}

/// What the options say, and what is learnt of the cluster along the way.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal CLI/session flags (immediate, header, associations, readonly, interactive, tree, json)
#[derive(Debug, Default)]
struct Session {
    immediate: bool,
    header: bool,
    /// `-p` with a trailing `|`, `-P` without.
    parsable: Option<bool>,
    associations: bool,
    readonly: bool,
    /// Commands come from standard input.
    interactive: bool,
    /// The account column is indented by depth.
    tree: bool,
    /// Emit JSON for `show` commands.
    json: bool,
    nodes: Vec<String>,
    cluster_tres: Vec<(String, u64)>,
}

impl Session {
    fn connect() -> Result<Controller, i32> {
        Controller::connect().map_err(|why| {
            eprintln!("sacctmgr: error: {why}");
            1
        })
    }

    /// The accounts as they are.
    fn view() -> Result<Box<AccountsView>, i32> {
        match Self::connect()?.ask(Query::Accounts) {
            Ok(Answer::Accounts(view)) => Ok(view),
            Ok(_) => Err(1),
            Err(why) => {
                eprintln!("sacctmgr: error: {why}");
                Err(1)
            }
        }
    }

    /// Asks for a change, or with `commit` false what it would be. Returns the name of the
    /// cluster with the outcome.
    fn account(op: &Op, commit: bool) -> Result<Result<(String, Outcome), String>, i32> {
        let mut controller = Self::connect()?;
        let failed = |why| {
            eprintln!("sacctmgr: error: {why}");
            1
        };
        let cluster = controller.config().map_err(failed)?.name;
        let request = Request::Account {
            op: Box::new(op.clone()),
            commit,
        };
        match controller.request(request).map_err(failed)? {
            Reply::Accounted(Ok(outcome)) => Ok(Ok((cluster, outcome))),
            Reply::Accounted(Err(why)) => Ok(Err(why)),
            Reply::Refused(why) => {
                eprintln!("sacctmgr: error: {why}");
                Err(1)
            }
            Reply::Submitted { .. }
            | Reply::Estimate { .. }
            | Reply::Reserved(_)
            | Reply::Failed(_)
            | Reply::Event(_)
            | Reply::Undone { .. }
            | Reply::Service(_)
            | Reply::Sweep(_)
            | Reply::Dispatch(_)
            | Reply::Federation(_)
            | Reply::Artifact(_, _)
            | Reply::TriggerSet(_) => {
                eprintln!("sacctmgr: error: Unexpected message received");
                Err(1)
            }
        }
    }

    /// The active cluster configuration, via `Query::Config`.
    fn config() -> Result<Box<ClusterConfig>, i32> {
        Self::connect()?.config().map_err(|why| {
            eprintln!("sacctmgr: error: {why}");
            1
        })
    }

    /// Nodes, partitions and reservations, via `Query::Cluster`.
    fn cluster() -> Result<ClusterView, i32> {
        Self::connect()?.cluster().map_err(|why| {
            eprintln!("sacctmgr: error: {why}");
            1
        })
    }

    /// Takes in what `show cluster` needs besides the accounts.
    fn load_cluster(&mut self) -> bool {
        let Ok(cluster) = Self::cluster() else {
            return false;
        };
        self.nodes = cluster
            .nodes
            .iter()
            .map(|n| n.config.name.clone())
            .collect();
        let cpus: u64 = cluster
            .nodes
            .iter()
            .map(|n| u64::from(n.config.cpus()))
            .sum();
        let mem: u64 = cluster.nodes.iter().map(|n| n.config.mem_mb).sum();
        let nodes = cluster.nodes.len() as u64;
        self.cluster_tres = [
            ("cpu", cpus),
            ("mem", mem),
            ("node", nodes),
            ("billing", cpus),
        ]
        .map(|(n, v)| (n.to_owned(), v))
        .into();
        true
    }

    /// Asks a yes or no question; anything but yes, and no answer in time, is no.
    fn ask(&self, question: &str) -> bool {
        crate::emit(question);
        let line = if self.interactive {
            let mut line = String::new();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=EOF/IO error leaves line empty, failing closed to no
            let _ = std::io::stdin().lock().read_line(&mut line);
            line
        } else {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut line = String::new();
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=EOF/IO error leaves line empty, failing closed to no
                let _ = std::io::stdin().lock().read_line(&mut line);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reply; timed receiver may have dropped after DECIDE
                let _ = sender.send(line);
            });
            receiver.recv_timeout(DECIDE).unwrap_or_default()
        };
        crate::emit("\n");
        line.trim_start().starts_with(['y', 'Y'])
    }

    fn confirmed(&self) -> bool {
        self.ask("Would you like to commit changes? (You have 30 seconds to decide)\n(N/y): ")
    }

    fn confirmed_without_where(&self) -> bool {
        self.ask(
            "You didn't set any conditions with 'WHERE'.\nAre you sure you want to continue? \
             (You have 30 seconds to decide)\n(N/y): ",
        )
    }
}

/// The words of a line, which quotes keep together.
fn split(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for c in line.chars() {
        match quote {
            Some(q) => {
                word.push(c);
                if c == q {
                    quote = None;
                }
            }
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                word.push(c);
            }
            None if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            None => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Takes the options out of the arguments.
fn options(session: &mut Session, args: Vec<String>) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    for arg in args {
        let option = arg.len() > 1
            && arg.starts_with('-')
            && !arg[1..].starts_with(|c: char| c.is_ascii_digit());
        if !option {
            words.push(arg);
            continue;
        }
        let long = match arg.as_str() {
            "--immediate" => "i",
            "--noheader" => "n",
            "--parsable" => "p",
            "--parsable2" => "P",
            "--quiet" => "Q",
            "--readonly" => "r",
            "--associations" => "s",
            "--verbose" => "v",
            "--version" => "V",
            "--help" | "--usage" => "h",
            "--json" => {
                session.json = true;
                continue;
            }
            "--yaml" => return Err("--yaml is not supported, use --json".to_owned()),
            _ if arg.starts_with("--") => return Err(format!("unrecognized option '{arg}'")),
            _ => &arg[1..],
        };
        for letter in long.chars() {
            match letter {
                'i' => session.immediate = true,
                'n' => session.header = false,
                'p' => session.parsable = Some(true),
                'P' => session.parsable = Some(false),
                'r' => session.readonly = true,
                's' => session.associations = true,
                'Q' | 'v' => {}
                'V' => words.insert(0, "version".to_owned()),
                'h' => words.insert(0, "help".to_owned()),
                _ => return Err(format!("invalid option -- '{letter}'")),
            }
        }
    }
    Ok(words)
}

/// How one command went: the exit status, or the end of an interactive session.
enum Flow {
    Status(i32),
    Quit,
}

fn command(session: &mut Session, words: &[String]) -> Flow {
    let Some((first, rest)) = words.split_first() else {
        return Flow::Status(0);
    };
    let Some(verb) = words::verb(first) else {
        eprintln!("invalid keyword: {first}");
        return Flow::Status(1);
    };
    if session.json && !matches!(verb, Verb::Show | Verb::Help | Verb::Version | Verb::Quit) {
        eprintln!("sacctmgr: error: --json is only supported for show commands");
        return Flow::Status(1);
    }
    match verb {
        Verb::Help => {
            crate::emit(HELP);
            return Flow::Status(0);
        }
        Verb::Version => {
            crate::emit(&format!("{}\n", text::VERSION));
            return Flow::Status(0);
        }
        Verb::Quit => return Flow::Quit,
        Verb::Dump => return Flow::Status(file::run_dump(&words::items(rest))),
        Verb::Load => return Flow::Status(file::run_load(session, &words::items(rest))),
        Verb::Add | Verb::Delete | Verb::Modify | Verb::Show => {}
    }
    let subject = rest.first().and_then(|w| words::subject(w));
    let Some(subject) = subject else {
        let valid = if verb == Verb::Show {
            "\"Account\", \"Association\", \"Cluster\", \"Configuration\", \"Problem\", \
             \"QOS\", \"Reservations\", \"Resource\", \"TRES\", \"User\" or \"WCKey\""
        } else {
            "\"Account\", \"Association\", \"Cluster\", \"Coordinator\", \"QOS\", \"Resource\", \
             \"TRES\" or \"User\""
        };
        eprintln!("No valid entity in {first} command\nInput line must include {valid}");
        return Flow::Status(1);
    };
    let items = words::items(rest.get(1..).unwrap_or_default());
    if verb == Verb::Show && subject == Subject::Other("wckey") {
        return Flow::Status(show_wckey(session, &items));
    }
    if verb == Verb::Show {
        return Flow::Status(list::run(session, subject, &items));
    }
    if subject == Subject::Other("wckey") {
        eprintln!("sacctmgr: error: purr keeps no wckeys");
        return Flow::Status(1);
    }
    let expected_cluster = change::add_resource_cluster(verb, subject, &items);
    match change::operation(verb, subject, &items) {
        Ok(op) => Flow::Status(change::run(session, &op, expected_cluster.as_deref())),
        Err(why) => {
            eprintln!(" {why}");
            Flow::Status(1)
        }
    }
}

fn show_wckey(session: &Session, items: &[words::Item]) -> i32 {
    let opts = match crate::scontrol::ecosystem::parse_wckey_pairs(
        items
            .iter()
            .map(|i| (i.key.as_str(), i.value.as_str(), i.set)),
    ) {
        Ok(opts) => opts,
        Err(why) => {
            eprintln!("sacctmgr: error: {why}");
            return 1;
        }
    };
    let Ok(config) = Session::config() else {
        return 1;
    };
    // Controller queries do not yet carry a live WckeyBook snapshot; render an empty table
    // with validated column/filter/parsable semantics.
    let book = purr_core::acct::wckey::WckeyBook::default();
    let rendered = if session.json {
        crate::scontrol::ecosystem::format_sacctmgr_wckeys_json(
            &book,
            &config.name,
            &[],
            &opts,
            &["sacctmgr", "show", "wckey"],
        )
    } else {
        crate::scontrol::ecosystem::format_sacctmgr_wckeys(
            &book,
            &config.name,
            &[],
            &opts,
            session.header,
            session.parsable,
        )
    };
    match rendered {
        Ok(out) => {
            crate::emit(&out);
            0
        }
        Err(why) => {
            eprintln!("sacctmgr: error: {why}");
            1
        }
    }
}

/// Runs `sacctmgr` and returns the exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let mut session = Session {
        header: true,
        ..Session::default()
    };
    let words = match options(&mut session, args) {
        Ok(words) => words,
        Err(why) => {
            eprintln!("sacctmgr: {why}\nTry \"sacctmgr --help\" for more information");
            return 1;
        }
    };
    if !words.is_empty() {
        return match command(&mut session, &words) {
            Flow::Status(status) => status,
            Flow::Quit => 0,
        };
    }
    session.interactive = true;
    let prompt = std::io::stdin().is_terminal();
    let mut status = 0;
    loop {
        if prompt {
            crate::emit("sacctmgr: ");
        }
        let mut line = String::new();
        match std::io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => return status,
            Ok(_) => {}
        }
        match command(&mut session, &split(&line)) {
            Flow::Status(failed) if failed != 0 => status = failed,
            Flow::Status(_) => {}
            Flow::Quit => return status,
        }
    }
}

#[cfg(test)]
mod tests;
