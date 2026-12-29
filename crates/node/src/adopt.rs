//! `purr adopt`: what `pam_slurm_adopt` does, as a program that `pam_exec` runs. Somebody who
//! logs in to a compute node with ssh is let in if they have a job there, and the login
//! becomes part of that job: it gets what the job has, and it ends with the job.
//!
//! It runs as root inside sshd's PAM stack and takes into the job the process that called
//! PAM, from which the whole session is forked. Nothing of its environment decides where it
//! connects: that only its arguments do, which the PAM configuration holds.

use std::ffi::OsString;
use std::io::Write;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::step::{FromStep, Knock, Resident};
use purr_net::{Conn, paths};
use purr_sys::user::User;

use crate::procfs;

/// How long a daemon may take to answer: a login is waiting.
const PATIENCE: Duration = Duration::from_secs(10);

const USAGE: &str = "\
usage: purr adopt [OPTION]...
Run by pam_exec for a login over ssh (docs/operations.md). Exits 0 to let it in, 1 to refuse.
  action_no_jobs=deny|ignore      the user has no job here (deny)
  action_unknown=newest|allow|deny
                                  several jobs, and which one the login comes from is not
                                  known (newest)
  action_adopt_failure=allow|deny the login cannot be made part of a job (allow)
  action_generic_failure=ignore|allow|deny
                                  anything else goes wrong, such as no answer from the node
                                  daemon (ignore)
  service=NAME|*                  the PAM service it acts for (sshd)
  allow=USER,@GROUP,...           who is let in without a job; root always is
  warn_only                       say what would be refused, and let it in
  run_dir=DIR                     the node daemon's sockets (/run/purr)
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unknown {
    Newest,
    Allow,
    Deny,
}

// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal flags (refuse_without_job, refuse_unadopted, refuse_on_failure, warn_only)
#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    /// Refuse who has no job here.
    refuse_without_job: bool,
    unknown: Unknown,
    /// Refuse what cannot be taken into a job.
    refuse_unadopted: bool,
    /// Refuse when something else goes wrong.
    refuse_on_failure: bool,
    service: String,
    allowed: Vec<String>,
    warn_only: bool,
    run_dir: PathBuf,
    /// The process to take; the one that started us unless said otherwise.
    pid: Option<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            refuse_without_job: true,
            unknown: Unknown::Newest,
            refuse_unadopted: false,
            refuse_on_failure: false,
            service: "sshd".to_owned(),
            allowed: Vec::new(),
            warn_only: false,
            run_dir: paths::SYSTEM_RUN_DIR.into(),
            pid: None,
        }
    }
}

fn read(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    for arg in args {
        let (name, value) = arg.split_once('=').unwrap_or((arg, ""));
        let wrong = || format!("{name} does not take \"{value}\"");
        let refuses = |other: &str| match value {
            "deny" => Ok(true),
            v if v == other => Ok(false),
            _ => Err(wrong()),
        };
        match name {
            "action_no_jobs" => options.refuse_without_job = refuses("ignore")?,
            "action_unknown" => {
                options.unknown = match value {
                    "newest" => Unknown::Newest,
                    "allow" => Unknown::Allow,
                    "deny" => Unknown::Deny,
                    _ => return Err(wrong()),
                };
            }
            "action_adopt_failure" => options.refuse_unadopted = refuses("allow")?,
            "action_generic_failure" => {
                options.refuse_on_failure = match value {
                    "deny" => true,
                    "allow" | "ignore" => false,
                    _ => return Err(wrong()),
                };
            }
            "service" => value.clone_into(&mut options.service),
            "allow" => {
                let names = value.split(',').filter(|n| !n.is_empty());
                options.allowed.extend(names.map(str::to_owned));
            }
            "warn_only" => options.warn_only = true,
            "run_dir" => options.run_dir = value.into(),
            "pid" => match value.parse() {
                Ok(pid) => options.pid = Some(pid),
                Err(_) => return Err(wrong()),
            },
            // What `pam_slurm_adopt` also takes, for things purr does not have or need.
            "disable_x11" | "join_container" | "log_level" | "nodename" => {}
            _ => return Err(format!("there is no option {name}")),
        }
    }
    Ok(options)
}

/// Whether a login is let in, and why not.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Verdict {
    /// Let in; the words are for the log.
    Let(String),
    Refuse(String),
}

/// What is told to the daemons, or to whatever stands for them in a test.
trait Daemons {
    /// Asks the daemon of this node, or of another one through the gate.
    fn ask(&self, node: Option<&str>, knock: Knock) -> Result<FromStep, String>;
}

struct Sockets<'a> {
    run_dir: &'a PathBuf,
}

impl Daemons for Sockets<'_> {
    fn ask(&self, node: Option<&str>, knock: Knock) -> Result<FromStep, String> {
        let asked = || -> std::io::Result<Option<FromStep>> {
            let mut conn = match node {
                None => Conn::connect(&paths::node(self.run_dir))?,
                Some(name) => {
                    let mut conn = Conn::connect(&paths::gate(self.run_dir))?;
                    conn.queue(name);
                    conn
                }
            };
            conn.stream().set_read_timeout(Some(PATIENCE))?;
            conn.stream().set_write_timeout(Some(PATIENCE))?;
            conn.send(&knock)?;
            conn.recv()
        };
        match asked() {
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => Err("the node daemon hung up".to_owned()),
            Err(e) => Err(format!("cannot ask the node daemon: {e}")),
        }
    }
}

/// The login that PAM is asked about.
struct Login {
    user: User,
    /// The process to take into the job.
    pid: u32,
    /// The connection it came over: the end of whoever connected, and ours.
    ends: Option<(SocketAddr, SocketAddr)>,
}

/// The connection of the process `pid`, which is sshd's, from where the login comes if PAM
/// says so with an address.
fn connection(pid: u32, from: Option<IpAddr>) -> Option<(SocketAddr, SocketAddr)> {
    let mine = procfs::sockets(pid);
    let all = procfs::connections();
    let theirs = || {
        all.iter()
            .filter(|c| c.established && mine.contains(&c.inode))
    };
    let found = theirs()
        .find(|c| Some(c.remote.ip()) == from)
        .or_else(|| theirs().next())?;
    Some((found.remote, found.local))
}

/// Whether the address of a node is this one.
fn is_at(address: &str, ip: IpAddr) -> bool {
    let found = (address, 0).to_socket_addrs();
    found.is_ok_and(|mut all| all.any(|a| a.ip().to_canonical() == ip))
}

/// The job among `jobs` that the login comes from, if the nodes can tell.
fn source(jobs: &[Resident], login: &Login, daemons: &impl Daemons) -> Option<JobId> {
    let (from, to) = login.ends?;
    let holder = |node: Option<&str>| match daemons.ask(node, Knock::Holder { from, to }) {
        Ok(FromStep::Holder(job)) => job.filter(|job| jobs.iter().any(|j| j.job == *job)),
        _ => None,
    };
    if from.ip().is_loopback() || from.ip() == to.ip() {
        return holder(None);
    }
    let mut asked: Vec<&str> = Vec::new();
    let mut there = Vec::new();
    for resident in jobs {
        for (name, address) in &resident.nodes {
            if !is_at(address, from.ip()) {
                continue;
            }
            there.push(resident.job);
            if !asked.contains(&name.as_str()) {
                asked.push(name);
                if let Some(job) = holder(Some(name)) {
                    return Some(job);
                }
            }
        }
    }
    // Only one of the jobs has a node where the login comes from.
    there.dedup();
    (there.len() == 1).then(|| there[0])
}

fn decide(options: &Options, login: &Login, daemons: &impl Daemons) -> Verdict {
    let user = &login.user;
    let listed = |name: &String| match name.strip_prefix('@') {
        Some(group) => {
            let gid = purr_sys::user::group_id(group);
            gid.is_some_and(|gid| purr_sys::user::groups_of(user).contains(&gid))
        }
        None => *name == user.name,
    };
    if user.uid == 0 || options.allowed.iter().any(listed) {
        return Verdict::Let(format!("{} may always log in", user.name));
    }
    let failed = |why: String| {
        if options.refuse_on_failure {
            Verdict::Refuse(why)
        } else {
            Verdict::Let(why)
        }
    };
    let jobs = match daemons.ask(None, Knock::Residents(user.uid)) {
        Ok(FromStep::Residents(jobs)) => jobs,
        Ok(FromStep::Refused(why)) | Err(why) => return failed(why),
        Ok(other) => return failed(format!("the node daemon answered {other:?}")),
    };
    let newest = jobs.iter().max_by_key(|j| (j.came, j.job)).map(|j| j.job);
    let Some(newest) = newest else {
        let why = "you have no active jobs on this node".to_owned();
        return if options.refuse_without_job {
            Verdict::Refuse(why)
        } else {
            Verdict::Let(format!("{} has no job here", user.name))
        };
    };
    let from = if jobs.len() == 1 {
        Some(newest)
    } else {
        source(&jobs, login, daemons)
    };
    let chosen = match (from, options.unknown) {
        (Some(job), _) => job,
        (None, Unknown::Newest) => newest,
        (None, Unknown::Allow) => {
            return Verdict::Let(format!("{}: the job is not known", user.name));
        }
        (None, Unknown::Deny) => {
            let why = "which of your jobs you come from is not known".to_owned();
            return Verdict::Refuse(why);
        }
    };
    let take = |job| {
        let knock = Knock::Adopt {
            job,
            pid: login.pid,
        };
        match daemons.ask(None, knock) {
            Ok(FromStep::Adopted) => Ok(format!("{} into job {job}", user.name)),
            Ok(FromStep::Refused(why)) | Err(why) => Err(why),
            Ok(other) => Err(format!("the node daemon answered {other:?}")),
        }
    };
    // Where the job that was found cannot take it, the newest may.
    let taken = take(chosen).or_else(|why| match chosen {
        job if job != newest && options.unknown == Unknown::Newest => take(newest),
        _ => Err(why),
    });
    match taken {
        Ok(said) => Verdict::Let(said),
        Err(why) => {
            let why = format!("the login cannot be made part of job {chosen}: {why}");
            if options.refuse_unadopted {
                Verdict::Refuse(why)
            } else {
                Verdict::Let(why)
            }
        }
    }
}

/// What `pam_exec` says of the call under `name`. Its environment also has whatever else is
/// in PAM's, which a user may have had a say in: a name that is there twice, saying two
/// things, is not to be believed.
fn item(environment: &[(OsString, OsString)], name: &str) -> Result<String, String> {
    let mut values = environment
        .iter()
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v);
    let first = values.next();
    if values.any(|value| Some(value) != first) {
        return Err(format!("{name} is set twice"));
    }
    Ok(first.map_or_else(String::new, |v| v.to_string_lossy().into_owned()))
}

/// Writes to the system log, as PAM modules do.
fn log(message: &str) {
    // Facility `authpriv`, severity `info`.
    let line = format!("<86>purr-adopt[{}]: {message}", std::process::id());
    if let Ok(socket) = UnixDatagram::unbound() {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort syslog datagram to /dev/log
        let _ = socket.send_to(line.as_bytes(), "/dev/log");
    }
}

/// Says something to whoever logs in; `pam_exec` with `stdout` passes it on.
fn tell(message: &str) {
    let _ = writeln!(std::io::stdout(), "{message}");
}

/// Runs for one PAM call and returns the exit status.
#[must_use]
pub fn main(args: Vec<String>) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        tell(USAGE.trim_end());
        return 0;
    }
    let environment: Vec<_> = std::env::vars_os().collect();
    let options = match read(&args) {
        Ok(options) => options,
        // A mistake in the configuration keeps everyone but root out, rather than letting all in.
        Err(why) => {
            log(&why);
            let name = item(&environment, "PAM_USER").ok();
            let user = name.and_then(|name| purr_sys::user::by_name(&name));
            if user.is_some_and(|user| user.uid == 0) {
                return 0;
            }
            tell(&format!("purr adopt: {why}"));
            return 1;
        }
    };
    let items = ["PAM_SERVICE", "PAM_TYPE", "PAM_USER", "PAM_RHOST"];
    let items = items.map(|name| item(&environment, name));
    let [Ok(service), Ok(kind), Ok(name), Ok(from)] = items else {
        let why = items.into_iter().find_map(Result::err).unwrap_or_default();
        return refuse(&options, "", &why);
    };
    if kind == "close_session" || options.service != "*" && service != options.service {
        return 0;
    }
    let parent = rustix::process::getppid();
    let pid = options.pid.or_else(|| {
        let parent = parent.map(|p| p.as_raw_nonzero().get());
        parent.and_then(|p| u32::try_from(p).ok())
    });
    // 1 is where a process lands whose parent is gone: that is no login.
    let pid = pid.filter(|pid| *pid > 1);
    let from = from.parse::<IpAddr>().ok();
    let login = purr_sys::user::by_name(&name)
        .zip(pid)
        .map(|(user, pid)| Login {
            user,
            pid,
            ends: connection(pid, from.map(|ip| ip.to_canonical())),
        });
    let daemons = Sockets {
        run_dir: &options.run_dir,
    };
    let verdict = if let Some(login) = login {
        decide(&options, &login, &daemons)
    } else {
        let why = format!("there is no login of a user {name:?} to ask about");
        if options.refuse_on_failure {
            Verdict::Refuse(why)
        } else {
            Verdict::Let(why)
        }
    };
    match verdict {
        Verdict::Let(said) => {
            log(&said);
            0
        }
        Verdict::Refuse(why) => refuse(&options, &name, &why),
    }
}

/// Keeps a login out, or with `warn_only` says that it would.
fn refuse(options: &Options, name: &str, why: &str) -> i32 {
    log(&format!("{name}: {why}"));
    if options.warn_only {
        tell(&format!("purr adopt would refuse this login: {why}"));
        return 0;
    }
    tell(&format!("Access denied by purr adopt: {why}"));
    1
}

#[cfg(test)]
mod tests;
