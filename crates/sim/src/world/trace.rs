//! Short forms of messages and events, for the trace.

use purr_core::event::Event;
use purr_core::msg::{CtlMsg, JobEvent, JobSel, NodeMsg, Reply, Request};

pub(super) fn event(event: &Event) -> String {
    match event {
        Event::Submitted {
            first,
            spec,
            tasks,
            limit,
            priority,
            ..
        } => {
            let r = &spec.res;
            format!(
                "Submitted {first} {:?} {:?} uid {} nodes {} tasks {:?}x{:?} mem {:?} gres {:?} limit {}s priority {priority} array {tasks:?} dep {:?} requeue {:?}",
                spec.kind,
                spec.name,
                spec.cred.uid,
                r.min_nodes,
                r.ntasks,
                r.cpus_per_task,
                r.mem,
                r.gres
                    .iter()
                    .map(|g| (&g.kind, g.count))
                    .collect::<Vec<_>>(),
                limit.secs(),
                spec.dependency.as_ref().map(|d| &d.terms),
                spec.requeue,
            )
        }
        Event::Started { run, alloc, .. } => {
            let on: Vec<String> = (alloc.nodes.iter())
                .map(|n| {
                    format!(
                        "{}:cores {:?} mem {} devices {:?}",
                        n.node,
                        n.cores.iter().collect::<Vec<_>>(),
                        n.mem_mb,
                        n.devices
                            .iter()
                            .map(|d| (d.device, d.units))
                            .collect::<Vec<_>>()
                    )
                })
                .collect();
            format!("Started {run} on {on:?}")
        }
        Event::Ending { run, cause, .. } => format!("Ending {run} {cause:?}"),
        Event::NodeDone { rank, report, .. } => format!(
            "NodeDone {} rank {rank} {:?} {}:{}",
            report.run, report.end, report.exit.code, report.exit.signal
        ),
        Event::Finished {
            run,
            state,
            exit,
            reason,
            ..
        } => format!(
            "Finished {run} {state:?} {}:{} {reason:?}",
            exit.code, exit.signal
        ),
        Event::Undone { run, .. } => format!("Undone {run}"),
        Event::Requeued {
            run, hold, reason, ..
        } => {
            format!("Requeued {run} hold {hold:?} {reason:?}")
        }
        Event::NodeSeen { node, .. } => format!("NodeSeen {node}"),
        Event::NodeSet { node, status, .. } => format!(
            "NodeSet {node} {:?} {:?}",
            status.admin,
            status.reason.as_ref().map(|r| &r.text)
        ),
        other => format!("{other:?}"),
    }
}

pub(super) fn order(msg: &CtlMsg) -> String {
    match msg {
        CtlMsg::Welcome { .. } => "Welcome".into(),
        CtlMsg::Launch(l) => format!(
            "Launch {} rank {} limit {}s",
            l.info.run,
            l.rank,
            l.info.limit.secs()
        ),
        other => format!("{other:?}"),
    }
}

pub(super) fn news(msg: &NodeMsg) -> String {
    match msg {
        NodeMsg::Report(r) => format!(
            "Report {} {:?} {}:{}",
            r.run, r.end, r.exit.code, r.exit.signal
        ),
        other => format!("{other:?}"),
    }
}

pub(super) fn ask(request: &Request) -> String {
    let sels = |jobs: &[JobSel]| jobs.iter().map(ToString::to_string).collect::<Vec<_>>();
    match request {
        Request::Submit(s) => format!("Submit {:?} {:?}", s.kind, s.name),
        Request::Group(specs) => format!("Group of {} components", specs.len()),
        Request::Service(id, _) => format!("Service {id}"),
        Request::TestSubmit(_) => "TestSubmit".into(),
        Request::Cancel {
            jobs,
            signal,
            scope,
        } => format!("Cancel {:?} signal {signal:?} {scope:?}", sels(jobs)),
        Request::Hold { jobs, as_user } => format!("Hold {:?} as_user {as_user}", sels(jobs)),
        Request::Release(jobs) => format!("Release {:?}", sels(jobs)),
        Request::Top(jobs) => format!("Top {:?}", sels(jobs)),
        Request::Undo(jobs) => format!("Undo {:?}", sels(jobs)),
        Request::Work { run, update } => format!("Work {run} {update:?}"),
        Request::Sweep { run, op } => format!("Sweep {run} {op:?}"),
        Request::Federation(_) => "Federation".to_owned(),
        Request::Requeue {
            jobs,
            hold,
            incomplete,
        } => format!(
            "Requeue {:?} hold {hold} incomplete {incomplete}",
            sels(jobs)
        ),
        Request::Suspend { jobs, on } => format!("Suspend {:?} {on}", sels(jobs)),
        Request::Update { jobs, changes } => format!("Update {jobs} {changes:?}"),
        other => format!("{other:?}"),
    }
}

pub(super) fn answer(reply: &Reply) -> String {
    match reply {
        Reply::Event(JobEvent::Started(i)) => format!("Started {}", i.run),
        Reply::Event(JobEvent::Finished(j)) => format!("Finished {} {:?}", j.run(), j.state),
        other => format!("{other:?}"),
    }
}
