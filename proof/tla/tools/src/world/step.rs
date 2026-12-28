//! One action of a history: what the daemons, the network, the clients and the operator do.

use std::collections::BTreeSet;

use purr_core::ids::{ConnId, JobId, NodeIdx};
use purr_core::job::{Exit, NodeEnd};
use purr_core::machine::Input;
use purr_core::msg::{JobSel, NodeTarget, Request, SignalScope};

use super::choice::Act;
use super::parts::{Client, Order, Up};
use super::{World, root, user};
use crate::tla::{R, set, tla_bool};
use crate::{Res, SILENT, interactive, watched};

impl World {
    pub(super) fn step(&mut self, act: Act) -> Res<()> {
        match act {
            Act::Release => {
                self.release();
                self.steps.push("[act |-> \"release\"]".into());
            }
            Act::Read(n) => self.read(n)?,
            Act::Lost(n) => {
                let Some(conn) = self.link(n) else {
                    return Err("no link to lose".into());
                };
                self.silent_due[n] = Some(self.now + SILENT);
                self.silent_queue.insert((self.now + SILENT, n));
                let node = NodeIdx(n as u32);
                let input = Input::NodeLost { conn, node };
                let head = format!("act |-> \"lost\", n |-> {}", n + 1);
                self.controller_step(&head, Some(input), None)?;
            }
            Act::Tick => self.tick()?,
            Act::Recv(n) => self.recv(n),
            Act::Start(n, r) => {
                self.node[n].todo.remove(&r);
                self.node[n].shep.insert(r);
                self.node_step("start", n, &format!(", r |-> {}", r.tla()));
            }
            Act::LaunchFail(n, r) => {
                self.left.badlaunch -= 1;
                self.node[n].todo.remove(&r);
                self.node[n].open.remove(&r);
                self.node[n].done.insert(r, (NodeEnd::BadNode, 0));
                self.node_step("launchfail", n, &format!(", r |-> {}", r.tla()));
            }
            Act::ClientLost(n, r) => {
                let node = &mut self.node[n];
                node.shep.remove(&r);
                node.open.remove(&r);
                node.frozen.remove(&r);
                node.killed.remove(&r);
                node.blamed.remove(&r);
                node.leaving.remove(&r);
                node.done.insert(r, (NodeEnd::ClientGone, 0));
                self.node_step("clientlost", n, &format!(", r |-> {}", r.tla()));
            }
            Act::Exit(n, r) => {
                let node = &mut self.node[n];
                let told = node.killed.remove(&r);
                // Left to themselves, processes sometimes fail.
                let fails = !told && self.rng.below(4) == 0;
                node.shep.remove(&r);
                node.open.remove(&r);
                node.frozen.remove(&r);
                let left = node.leaving.remove(&r);
                let end = if node.blamed.remove(&r) {
                    NodeEnd::ClientGone
                } else if left {
                    NodeEnd::Yielded
                } else {
                    NodeEnd::Ended
                };
                node.done.insert(r, (end, if fails { 5 } else { 0 }));
                let fails = tla_bool(fails);
                self.node_step(
                    "exit",
                    n,
                    &format!(", r |-> {}, fails |-> {fails}", r.tla()),
                );
            }
            Act::SendAway(n, r) => {
                let node = &mut self.node[n];
                node.shep.remove(&r);
                node.open.remove(&r);
                node.frozen.remove(&r);
                node.done.insert(r, (NodeEnd::Yielded, 0));
                self.node_step("sendaway", n, &format!(", r |-> {}", r.tla()));
            }
            Act::Send(n) => {
                let node = &self.node[n];
                let next = node.done.iter().find(|(r, _)| !node.sent.contains(*r));
                let Some((&r, &(end, code))) = next else {
                    return Err("nothing to send".into());
                };
                let link = &mut self.net[n];
                if !link.cut {
                    link.up.push_back((link.conn, Up::Report(r, end, code)));
                }
                self.node[n].sent.insert(r);
                self.node_step("send", n, "");
            }
            Act::Connect(n) => self.connect(n),
            Act::Notice(n) => {
                let net = &mut self.net[n];
                net.conn = 0;
                net.cut = false;
                net.down.clear();
                self.node[n].sent.clear();
                self.node_step("notice", n, "");
            }
            Act::DaemonStart(n) => self.daemon_start(n),
            Act::Break(n) => {
                self.left.cut -= 1;
                let net = &mut self.net[n];
                net.cut = true;
                let conn = net.conn;
                net.up.retain(|(c, _)| *c != conn);
                self.node_step("break", n, "");
            }
            Act::DaemonCrash(n) => {
                self.left.dcrash -= 1;
                let node = &mut self.node[n];
                node.up = false;
                node.todo.clear();
                node.sent.clear();
                self.drop_daemon_side("dcrash", n, "");
            }
            Act::Reboot(n) => {
                self.left.reboot -= 1;
                let node = &mut self.node[n];
                node.up = false;
                node.todo.clear();
                node.sent.clear();
                node.shep.clear();
                node.frozen.clear();
                node.killed.clear();
                node.blamed.clear();
                node.leaving.clear();
                node.boot += 1;
                // Of what was written shortly before, any part may be missing.
                let held: BTreeSet<R> = (node.open.iter().chain(node.done.keys()))
                    .copied()
                    .collect();
                let (mut gone, mut unwritten) = (BTreeSet::new(), BTreeSet::new());
                for r in held {
                    let exited = node.done.contains_key(&r);
                    match self.rng.below(if exited { 4 } else { 3 }) {
                        0 => {
                            node.open.remove(&r);
                            node.done.remove(&r);
                            gone.insert(r);
                        }
                        1 if exited => {
                            node.done.remove(&r);
                            node.open.insert(r);
                            unwritten.insert(r);
                        }
                        _ => {} // exhaustive-ok: match over integer rng outcome 0..3/4
                    }
                }
                let lost = format!(
                    ", gone |-> {}, unwritten |-> {}",
                    set(gone.iter().map(|r| r.tla())),
                    set(unwritten.iter().map(|r| r.tla()))
                );
                self.drop_daemon_side("reboot", n, &lost);
            }
            Act::Spool(n) => {
                self.left.spool -= 1;
                let node = &mut self.node[n];
                node.open.clear();
                node.done.clear();
                node.epoch += 1;
                self.node_step("spool", n, "");
            }
            Act::Crash => self.crash()?,
            other => self.client_step(other)?,
        }
        Ok(())
    }

    fn client_step(&mut self, act: Act) -> Res<()> {
        let jobs = |j| vec![JobSel::job(JobId(j))];
        match act {
            Act::Submit(j) => {
                self.client[j as usize - 1] = Client::Here;
                let spec = Box::new(self.spec_for(j));
                self.next_conn += 1;
                let conn = ConnId(1_000_000 + self.next_conn);
                if watched(j) {
                    self.owner.insert(j, conn);
                }
                let input = Input::Request {
                    conn,
                    caller: user(),
                    request: Request::Submit(spec),
                };
                let head = format!("act |-> \"submit\", j |-> {j}");
                self.controller_step(&head, Some(input), None)?;
            }
            Act::Cancel(j) => {
                self.left.cancel -= 1;
                let request = Request::Cancel {
                    jobs: jobs(j),
                    signal: None,
                    scope: SignalScope::Steps,
                };
                let head = format!("act |-> \"cancel\", j |-> {j}");
                self.request(&head, user(), request, ("cancel", j, self.attempt(j)))?;
            }
            Act::Requeue(j) => {
                self.left.requeue -= 1;
                let request = Request::Requeue {
                    jobs: jobs(j),
                    hold: false,
                    incomplete: false,
                };
                let head = format!("act |-> \"requeue\", j |-> {j}");
                self.request(&head, user(), request, ("requeue", j, self.attempt(j)))?;
            }
            Act::Suspend(j, on) => {
                self.left.suspend -= 1;
                let request = Request::Suspend { jobs: jobs(j), on };
                let head = format!("act |-> \"suspend\", j |-> {j}, on |-> {}", tla_bool(on));
                self.request(&head, root(), request, ("suspend", j, self.attempt(j)))?;
            }
            Act::Relinquish(j) => {
                // salloc goes once its command is over, answered or not.
                self.client[j as usize - 1] = Client::Gone;
                let request = Request::Relinquish {
                    job: JobId(j),
                    exit: Exit::default(),
                };
                let head = format!("act |-> \"relinquish\", j |-> {j}");
                self.request(&head, user(), request, ("relinquish", j, self.attempt(j)))?;
            }
            Act::Down(n) => self.set_node(n, "down", NodeTarget::Down)?,
            Act::Drain(n) => self.set_node(n, "drain", NodeTarget::Drain)?,
            Act::Resume(n) => self.set_node(n, "resume", NodeTarget::Resume)?,
            Act::Die(j) => {
                self.left.die -= 1;
                self.client[j as usize - 1] = Client::Gone;
                self.steps.push(format!("[act |-> \"die\", j |-> {j}]"));
            }
            Act::Closed(j) => {
                let Some(conn) = self.owner.remove(&j) else {
                    return Err("no connection to close".into());
                };
                let head = format!("act |-> \"closed\", j |-> {j}");
                self.controller_step(&head, Some(Input::Closed(conn)), None)?;
            }
            Act::Reattach(j) => {
                self.next_conn += 1;
                let conn = ConnId(1_000_000 + self.next_conn);
                if self.job(j).is_some_and(|job| job.end.is_none()) {
                    self.owner.insert(j, conn);
                }
                let input = Input::Request {
                    conn,
                    caller: user(),
                    request: Request::Reattach(JobId(j)),
                };
                let head = format!("act |-> \"reattach\", j |-> {j}");
                self.controller_step(&head, Some(input), Some(("reattach", j, 0)))?;
            }
            _ => return Err("not a client action".into()),
        }
        Ok(())
    }

    fn set_node(&mut self, n: usize, act: &str, target: NodeTarget) -> Res<()> {
        if target != NodeTarget::Resume {
            self.left.admin -= 1;
        }
        let request = Request::UpdateNode {
            nodes: vec![format!("n{}", n + 1)],
            state: Some(target),
            reason: (target != NodeTarget::Resume).then(|| "trace".into()),
        };
        let head = format!("act |-> \"{act}\", n |-> {}", n + 1);
        self.request(&head, root(), request, ("node", n as u32 + 1, 0))
    }

    fn node_step(&mut self, act: &str, n: usize, more: &str) {
        self.steps
            .push(format!("[act |-> \"{act}\", n |-> {}{more}]", n + 1));
    }

    /// The daemon's connection goes with it; what it had sent may still arrive.
    fn drop_daemon_side(&mut self, act: &str, n: usize, more: &str) {
        let keep = self.rng.flip();
        let net = &mut self.net[n];
        let conn = net.conn;
        net.conn = 0;
        net.cut = false;
        net.down.clear();
        if !keep {
            net.up.retain(|(c, _)| *c != conn);
        }
        let more = format!(", keep |-> {}{more}", tla_bool(keep));
        self.node_step(act, n, &more);
    }

    /// Whether the node speaks for the job when the controller tells it to make room: any
    /// node of a client's job, and where a batch script runs.
    fn speaks(&self, n: usize, r: R) -> bool {
        interactive(r.j) || self.alloc.get(&r).and_then(|a| a.iter().min()) == Some(&(n + 1))
    }

    fn recv(&mut self, n: usize) {
        let Some(order) = self.net[n].down.pop_front() else {
            return;
        };
        let speaks = matches!(order, Order::End(r, "yield") if self.speaks(n, r));
        let (net, node) = (&mut self.net[n], &mut self.node[n]);
        match order {
            Order::Launch(r) => {
                if !node.open.contains(&r) && !node.done.contains_key(&r) {
                    node.open.insert(r);
                    node.todo.insert(r);
                }
            }
            Order::End(r, cause) => {
                if node.open.contains(&r) {
                    if node.shep.contains(&r) {
                        // What is being ended already keeps the reason it was given first.
                        if node.killed.insert(r) {
                            if cause == "clientgone" {
                                node.blamed.insert(r);
                            }
                            if speaks {
                                node.leaving.insert(r);
                            }
                        }
                    } else {
                        node.todo.remove(&r);
                        node.open.remove(&r);
                        let end = match cause {
                            "clientgone" => NodeEnd::ClientGone,
                            _ if speaks => NodeEnd::Yielded, // exhaustive-ok: match over &str cause
                            _ => NodeEnd::Ended,             // exhaustive-ok: match over &str cause
                        };
                        node.done.insert(r, (end, 0));
                    }
                } else if !node.done.contains_key(&r) && !net.cut {
                    net.up
                        .push_back((net.conn, Up::Report(r, NodeEnd::Ended, 0)));
                }
            }
            Order::Freeze(r, on) => {
                if node.open.contains(&r) {
                    if on {
                        node.frozen.insert(r);
                    } else {
                        node.frozen.remove(&r);
                    }
                }
            }
            Order::Limit => {}
            Order::Confirm(r) => {
                if node.done.remove(&r).is_some() {
                    node.sent.remove(&r);
                }
            }
        }
        self.node_step("recv", n, "");
    }

    fn connect(&mut self, n: usize) {
        let node = &mut self.node[n];
        let net = &mut self.net[n];
        net.last += 1;
        net.conn = net.last;
        net.cut = false;
        net.down.clear();
        let hello = Up::Hello {
            epoch: node.epoch,
            boot: node.boot,
            running: node.open.iter().copied().collect(),
            finished: node
                .done
                .iter()
                .map(|(&r, &(e, code))| (r, e, code))
                .collect(),
        };
        node.sent = node.done.keys().copied().collect();
        net.up.push_back((net.conn, hello));
        self.node_step("connect", n, "");
    }

    fn daemon_start(&mut self, n: usize) {
        let node = &mut self.node[n];
        node.up = true;
        // Processes without a record are killed, records without a process are lost.
        let dead: Vec<R> = node.open.difference(&node.shep).copied().collect();
        node.shep = node.shep.intersection(&node.open).copied().collect();
        node.frozen = node.frozen.intersection(&node.shep).copied().collect();
        node.killed = node.killed.intersection(&node.shep).copied().collect();
        node.blamed = node.blamed.intersection(&node.shep).copied().collect();
        node.leaving = node.leaving.intersection(&node.shep).copied().collect();
        for r in dead {
            node.open.remove(&r);
            node.done.insert(r, (NodeEnd::Lost, 0));
        }
        self.node_step("dstart", n, "");
    }
}
