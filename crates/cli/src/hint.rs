//! A note after a submission, when the last runs of the same work used far less than is now
//! asked for.
//!
//! It is for a person at a terminal, comes at most once a day for the same work, and costs the
//! submission nothing: it is looked for once the job is accepted, and not for long.

mod book;
mod note;

#[cfg(test)]
mod tests;

use std::io::IsTerminal as _;
use std::sync::mpsc;
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::job::Job;
use purr_core::msg::JobSel;
use purr_core::spec::{JobSpec, MemReq};
use purr_core::time::{Span, Time};
use purr_core::view::HistoryFilter;

use self::book::Book;
use crate::ctl::Target;
use crate::facts::{Facts, People};
use crate::{agent, text};

/// `PURR_HINTS=0` switches the notes off.
const SWITCH: &str = "PURR_HINTS";
/// How long looking may keep the command from ending.
const PATIENCE: Duration = Duration::from_millis(300);
/// Runs further back say less about the work as it is now.
const LATELY: Span = Span::from_secs(30 * 86_400);

/// Whether a person is there to be told something: not a program in agent mode, a script that
/// reads what is printed, or a job.
fn wanted() -> bool {
    let off = |v: String| matches!(&*v.to_ascii_lowercase(), "0" | "no" | "off" | "false");
    std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
        && !agent::on()
        && std::env::var_os("SLURM_JOB_ID").is_none()
        && !std::env::var(SWITCH).is_ok_and(off)
}

/// The memory the job holds on a node, or asks for there, in MB. `None` if that is all a node
/// has, or depends on the GPUs it gets.
fn asked_memory(facts: &Facts<'_>, job: &Job) -> Option<u64> {
    let held = job.alloc.iter().flat_map(|a| &a.nodes).map(|n| n.mem_mb);
    if let Some(most) = held.max() {
        return Some(most).filter(|&m| m > 0);
    }
    let asked = facts.asked(job);
    let cpus = asked.cpus.div_ceil(asked.nodes.max(1));
    let memory = match asked.mem? {
        MemReq::PerNode(m) => m,
        MemReq::PerCpu(m) => m.saturating_mul(cpus.into()),
        MemReq::PerGpu(_) | MemReq::WholeNode => return None,
    };
    Some(memory).filter(|&m| m > 0)
}

/// Asks the controller about the new job and the runs before it.
fn look(target: Option<Target>, id: JobId, name: String, now: Time) -> Option<String> {
    let target = target.unwrap_or_else(Target::own);
    let mut controller = target.try_connect().ok()?;
    let view = controller.look_up(vec![JobSel::job(id)]).ok()?;
    let job = view.jobs.iter().find(|j| j.id == id)?;
    let config = controller.config().ok()?;
    let filter = HistoryFilter {
        uids: vec![job.spec.cred.uid],
        names: vec![name],
        since: Some(now - LATELY),
        ..HistoryFilter::default()
    };
    let runs = controller.history(filter).ok()?.jobs;
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: Some(&config),
        people: &people,
    };
    note::about(job, asked_memory(&facts, job), &runs)
}

/// Says, after a job was accepted, if the last runs of the same work used far less than it asks
/// for. `named` says that the name was given and not made up.
pub(crate) fn after_submit(target: Option<&Target>, id: JobId, spec: &JobSpec, named: bool) {
    // Scripts without a name are all called the same, whatever they do.
    let anonymous = !named && matches!(&*spec.name, "wrap" | "sbatch");
    if anonymous || !wanted() {
        return;
    }
    let cluster = target.map_or("", |t| &t.name);
    let asked = format!("{:?} {:?}", spec.res.mem, spec.limit);
    let now = text::now();
    let Some(mut book) = Book::open() else {
        return;
    };
    if !book.due(cluster, &spec.name, &asked, now) {
        return;
    }
    // Written down first: submissions that follow at once need not look too.
    book.looked(cluster, &spec.name, &asked, now);
    let (send, receive) = mpsc::channel();
    let (target, name) = (target.cloned(), spec.name.clone());
    std::thread::spawn(move || send.send(look(target, id, name, now)));
    if let Ok(Some(said)) = receive.recv_timeout(PATIENCE) {
        eprintln!("purr: note: {said}; see purr fit");
        book.told(cluster, &spec.name, now);
    }
}
