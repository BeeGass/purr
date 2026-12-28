//! What the controller is given and what comes of it: requests, reports, timers and crashes,
//! and the events and effects that follow.

use std::collections::BTreeSet;

use purr_core::cluster::NodeAdmin;
use purr_core::event::Event;
use purr_core::ids::{ConnId, JobId, NodeIdx};
use purr_core::job::Exit;
use purr_core::machine::{Caller, Core, Effect, Input};
use purr_core::msg::{CtlMsg, JobEvent, NodeMsg, Reply, Report, Request};
use purr_core::state::State;
use purr_core::time::Time;

use super::parts::{Batch, Client, Eff, Order, Sent, Up};
use super::{World, node_conn};
use crate::tla::{R, cause_name, how, seq, set, state_name, tla_bool};
use crate::{
    JOBS, NODES, ORPHAN, Res, SALLOC, SILENT, SMALL_SRUN, SRUN, TIED, interactive, is_srun,
};

impl World {
    /// Feeds the core an input, or lets it see the time, and collects the batch. `op`
    /// names the request a reply belongs to.
    pub(super) fn control(
        &mut self,
        input: Option<Input>,
        op: Option<(&'static str, u32, u32)>,
    ) -> Res<(Vec<String>, Vec<Eff>, Vec<String>)> {
        if let Some(input) = input {
            self.core.handle(Time(self.now), input);
        }
        self.core.settle(Time(self.now));
        let out = self.core.take();
        if let Some(e) = out.fatal {
            return Err(format!("the core contradicted itself: {e}"));
        }
        let mut events = Vec::new();
        let mut starts = Vec::new();
        for e in &out.events {
            events.extend(self.event(e, &mut starts)?);
        }
        let finished: BTreeSet<R> = out
            .events
            .iter()
            .filter_map(|e| match e {
                Event::Finished { run, .. } => Some(R::from(*run)),
                _ => None, // exhaustive-ok: tracegen extracts only Event::Finished runs
            })
            .collect();
        let mut effects = Vec::new();
        for f in &out.effects {
            Self::effect(f, op, &finished, &mut effects)?;
        }
        self.log.extend(out.events);
        if !events.is_empty() || !effects.is_empty() {
            self.pending.push_back(Batch {
                log: self.log.len(),
                eff: effects.clone(),
            });
        }
        let core = &self.core;
        self.owner.retain(|j, _| {
            core.state()
                .jobs
                .get(JobId(*j))
                .is_some_and(|job| job.end.is_none())
        });
        Ok((events, effects, starts))
    }

    fn event(&mut self, e: &Event, starts: &mut Vec<String>) -> Res<Option<String>> {
        Ok(Some(match e {
            Event::Submitted { first, .. } => {
                format!("[e |-> \"submitted\", j |-> {first}]")
            }
            Event::Started { run, alloc, .. } => {
                let r = R::from(*run);
                let nodes: Vec<usize> = alloc.nodes.iter().map(|a| a.node.idx() + 1).collect();
                let listed = set(nodes.iter());
                starts.push(format!("[j |-> {}, n |-> {listed}]", r.j));
                self.alloc.insert(r, nodes);
                format!(
                    "[e |-> \"started\", j |-> {}, a |-> {}, n |-> {listed}]",
                    r.j, r.a
                )
            }
            Event::Ending { run, cause, .. } => format!(
                "[e |-> \"ending\", j |-> {}, a |-> {}, c |-> \"{}\"]",
                run.job,
                run.attempt,
                cause_name(*cause)?
            ),
            Event::NodeDone { rank, report, .. } => {
                let r = R::from(report.run);
                let n = self
                    .alloc
                    .get(&r)
                    .and_then(|nodes| nodes.get(*rank as usize))
                    .ok_or_else(|| format!("no node for rank {rank} of {r:?}"))?;
                format!(
                    "[e |-> \"nodedone\", j |-> {}, a |-> {}, n |-> {n}, x |-> \"{}\"]",
                    r.j,
                    r.a,
                    how(report.end, report.exit.code)?
                )
            }
            Event::Finished { run, state, .. } => format!(
                "[e |-> \"finished\", j |-> {}, a |-> {}, s |-> \"{}\"]",
                run.job,
                run.attempt,
                state_name(*state)?
            ),
            Event::Requeued { run, .. } => format!(
                "[e |-> \"requeued\", j |-> {}, a |-> {}]",
                run.job, run.attempt
            ),
            Event::NodeSet { node, status, .. } => {
                let admin = match status.admin {
                    NodeAdmin::Up => "up",
                    NodeAdmin::Drain => "drain",
                    NodeAdmin::Down => "down",
                    NodeAdmin::Soak | NodeAdmin::Quarantine => {
                        return Err("qualification states belong to the Soak model".into());
                    }
                };
                let silent = status.reason.as_ref().is_some_and(|r| r.silent);
                format!(
                    "[e |-> \"nodeset\", n |-> {}, admin |-> \"{admin}\", silent |-> {}]",
                    node.idx() + 1,
                    tla_bool(silent)
                )
            }
            Event::NodeSeen {
                node,
                hardware,
                epoch,
                ..
            } => format!(
                "[e |-> \"nodeseen\", n |-> {}, epoch |-> {}, boot |-> {}]",
                node.idx() + 1,
                epoch[0],
                hardware.booted.0
            ),
            Event::Suspended { job, .. } => format!("[e |-> \"suspended\", j |-> {job}]"),
            Event::Resumed { job, .. } => format!("[e |-> \"resumed\", j |-> {job}]"),
            // Names and allocation layouts do not concern the protocol.
            Event::Named(..) | Event::Layouts(..) => return Ok(None),
            other => return Err(format!("the driver does not expect {other:?}")),
        }))
    }

    /// Core keeps growing: what the model has no name for fails the run, not the build.
    #[allow(unreachable_patterns, clippy::match_wildcard_for_single_variants)]
    fn effect(
        f: &Effect,
        op: Option<(&'static str, u32, u32)>,
        finished: &BTreeSet<R>,
        out: &mut Vec<Eff>,
    ) -> Res<()> {
        let reply = |ok| {
            op.map(|(op, j, a)| Eff::Reply { op, j, a, ok })
                .ok_or_else(|| format!("a reply nobody asked for: {f:?}"))
        };
        match f {
            Effect::Reply(_, answer) => match answer {
                Reply::Submitted { job, .. } => out.push(Eff::Submitted(job.0)),
                Reply::Failed(list) => out.push(reply(list.is_empty())?),
                Reply::Refused(_) => out.push(reply(false)?),
                Reply::Event(JobEvent::Finished(job)) => out.push(Eff::Finished {
                    r: R::from(job.run()),
                    s: state_name(job.state)?,
                }),
                Reply::Event(_) => {}
                other => return Err(format!("unexpected reply {other:?}")),
            },
            Effect::Accept(conn, node) => {
                out.push(Eff::Accept(node.idx(), (conn.0 % 1000) as u32));
            }
            Effect::ToNode(node, msg) => {
                let sent = match msg {
                    CtlMsg::Welcome { .. } => None,
                    CtlMsg::End { run, cause } => {
                        Some(Sent::End(R::from(*run), cause_name(*cause)?))
                    }
                    CtlMsg::Freeze { run, on } => Some(Sent::Freeze(R::from(*run), *on)),
                    CtlMsg::Limit { run, .. } => Some(Sent::Limit(R::from(*run))),
                    CtlMsg::Confirm(run) => Some(Sent::Confirm(R::from(*run))),
                    other => return Err(format!("unexpected message {other:?}")),
                };
                out.extend(sent.map(|m| Eff::Send(node.idx(), m)));
            }
            Effect::Launch { node, info, .. } => {
                out.push(Eff::Send(node.idx(), Sent::Launch(R::from(info.run))));
            }
            Effect::History(job) => {
                let r = R::from(job.run());
                out.push(Eff::Record {
                    r,
                    s: state_name(job.state)?,
                    last: finished.contains(&r),
                });
            }
            Effect::Log(_) | Effect::Prolog(_) | Effect::Epilog(_) | Effect::NodeHistory(_) => {}
            _ => return Err(format!("unexpected effect {f:?}")), // exhaustive-ok: tracegen fails closed on unexpected Effect variants
        }
        Ok(())
    }

    /// Syncs the oldest batch and carries out its effects.
    pub(super) fn release(&mut self) -> bool {
        let Some(batch) = self.pending.pop_front() else {
            return false;
        };
        self.durable = batch.log;
        for f in batch.eff {
            match f {
                Eff::Accept(n, c) => self.released[n] = c,
                Eff::Send(n, sent) => {
                    let net = &mut self.net[n];
                    if self.released[n] != 0 && self.released[n] == net.conn && !net.cut {
                        net.down.push_back(match sent {
                            Sent::Launch(r) => Order::Launch(r),
                            Sent::End(r, c) => Order::End(r, c),
                            Sent::Freeze(r, on) => Order::Freeze(r, on),
                            Sent::Limit(_) => Order::Limit,
                            Sent::Confirm(r) => Order::Confirm(r),
                        });
                    }
                }
                Eff::Record { r, last, .. } => {
                    if last {
                        self.told_end.insert(r.j);
                    }
                }
                Eff::Submitted(j) => {
                    self.acked.insert(j);
                }
                Eff::Finished { r, .. } => {
                    self.told_end.insert(r.j);
                }
                Eff::Reply { .. } => {}
            }
        }
        true
    }

    pub(super) fn controller_step(
        &mut self,
        head: &str,
        input: Option<Input>,
        op: Option<(&'static str, u32, u32)>,
    ) -> Res<()> {
        let (events, effects, starts) = self.control(input, op)?;
        let effects: Vec<String> = effects.iter().map(Eff::tla).collect();
        let step = format!(
            "[{head}, ev |-> {}, eff |-> {}, start |-> {}]",
            seq(&events),
            seq(&effects),
            seq(&starts)
        );
        self.steps.push(step);
        Ok(())
    }

    pub(super) fn request(
        &mut self,
        head: &str,
        caller: Caller,
        request: Request,
        op: (&'static str, u32, u32),
    ) -> Res<()> {
        self.next_conn += 1;
        let input = Input::Request {
            conn: ConnId(1_000_000 + self.next_conn),
            caller,
            request,
        };
        self.controller_step(head, Some(input), Some(op))
    }

    pub(super) fn attempt(&self, j: u32) -> u32 {
        self.job(j).map_or(0, |job| job.attempt)
    }

    pub(super) fn read(&mut self, n: usize) -> Res<()> {
        let Some((c, msg)) = self.net[n].up.pop_front() else {
            return Err("nothing to read".into());
        };
        let head = format!("act |-> \"read\", n |-> {}, m |-> {}", n + 1, msg.tla()?);
        let conn = node_conn(n, c);
        let input = match msg {
            Up::Hello {
                epoch,
                boot,
                running,
                finished,
            } => {
                self.silent_due[n] = None;
                let hello = Box::new(Self::hello_for(n, epoch, boot, &running, &finished));
                Input::Hello { conn, hello }
            }
            Up::Report(r, end, code) => {
                let report = Report {
                    run: r.run(),
                    end,
                    exit: Exit { code, signal: 0 },
                    ..Report::default()
                };
                Input::Node {
                    conn,
                    node: NodeIdx(n as u32),
                    msg: NodeMsg::Report(Box::new(report)),
                }
            }
        };
        self.controller_step(&head, Some(input), None)
    }

    pub(super) fn tick(&mut self) -> Res<()> {
        let due = self.timers();
        if due.is_empty() {
            return Err("no timer".into());
        }
        let pick = self.rng.below(due.len());
        self.now = self.now.max(due[pick].0);
        let mut fired = Vec::new();
        loop {
            let silent = self.silent_queue.first().map(|&(at, n)| (at, 0, n as u32));
            let orphan = self.orphan_due.iter().map(|(&j, &at)| (at, 1, j)).min();
            let next = silent.into_iter().chain(orphan).min();
            let Some((_, kind, id)) = next.filter(|next| next.0 <= self.now) else {
                break;
            };
            if kind == 1 {
                self.orphan_due.remove(&id);
                fired.push(format!("[t |-> \"orphan\", j |-> {id}]"));
                continue;
            }
            self.silent_queue.pop_first();
            let n = id as usize;
            match self.silent_due[n] {
                // The link came back.
                None => {}
                // Lost again since: the core puts the timer back for the later time.
                Some(due) if due > self.now => {
                    self.silent_queue.insert((due, n));
                }
                Some(_) => {
                    self.silent_due[n] = None;
                    fired.push(format!("[t |-> \"silent\", n |-> {}]", id + 1));
                }
            }
        }
        let head = format!("act |-> \"tick\", timers |-> {}", seq(&fired));
        self.controller_step(&head, None, None)
    }

    /// The controller dies and comes back with some whole batches more than were released.
    pub(super) fn crash(&mut self) -> Res<()> {
        self.left.crash -= 1;
        let mut points = vec![self.durable];
        points.extend(self.pending.iter().map(|b| b.log));
        let kept = self.rng.below(points.len()); // waiting batches that survive
        self.log.truncate(points[kept]);
        self.pending.clear();
        let mut state = State::default();
        for e in &self.log {
            state.apply(e).map_err(|e| format!("replay: {e}"))?;
        }
        self.core = Core::new(self.cfg.clone(), state, Time(self.now));
        self.core.settle(Time(self.now));
        let out = self.core.take();
        let mut starts = Vec::new();
        for e in &out.events {
            if self.event(e, &mut starts)?.is_some() {
                return Err(format!("recovery changed something: {e:?}"));
            }
        }
        if out.effects.iter().any(|f| !matches!(f, Effect::Log(_))) {
            return Err(format!("recovery asked for something: {:?}", out.effects));
        }
        self.log.extend(out.events);
        self.durable = self.log.len();
        self.released = [0; NODES];
        for net in &mut self.net {
            net.cut = net.conn != 0;
            net.up.clear();
        }
        self.owner.clear();
        for j in 1..=JOBS {
            let i = j as usize - 1;
            if self.client[i] == Client::Here && !self.acked.contains(&j) {
                self.client[i] = if self.job(j).is_none() {
                    Client::None
                } else {
                    Client::Gone
                };
            }
        }
        self.silent_due = [Some(self.now + SILENT); NODES];
        self.silent_queue = (0..NODES).map(|n| (self.now + SILENT, n)).collect();
        // The nodes of a running `srun` watch its client themselves. A tied job that was
        // queued again after it had ended is tied to nobody.
        self.orphan_due = [SALLOC, SRUN, SMALL_SRUN, TIED]
            .into_iter()
            .filter(|&j| {
                self.job(j).is_some_and(|job| {
                    job.end.is_none()
                        && (job.spec.tied
                            || interactive(j) && (!is_srun(j) || !job.holds_resources()))
                })
            })
            .map(|j| (j, self.now + ORPHAN))
            .collect();
        self.steps
            .push(format!("[act |-> \"crash\", k |-> {kept}]"));
        Ok(())
    }
}
