//! The people and programs that use the cluster. They submit batch jobs, run interactive
//! ones and keep them company, and change, watch or cancel jobs at random, including
//! jobs that do not exist or are not theirs.

mod requests;

use std::sync::Arc;

use purr_core::ids::{ConnId, JobId, Run};
use purr_core::job::Exit;
use purr_core::msg::{JobEvent, Reply, Request, RunInfo};
use purr_core::spec::{Cred, JobKind, JobSpec};
use purr_core::time::{Span, Time};

use super::agent::Agent;
use super::{Action, Msg, Peer, World};

pub(super) const USERS: [u32; 3] = [1000, 1001, 1002];
const ROOT: u32 = 0;

#[derive(Debug)]
pub(super) struct Client {
    pub(super) cred: Cred,
    pub(super) conn: Option<ConnId>,
    pub(super) role: Role,
    /// It has finished, crashed or given up.
    pub(super) done: bool,
}

#[derive(Debug)]
pub(super) enum Role {
    /// Sends one request and reads the answer.
    Once(Box<Request>),
    /// `srun` or `salloc`: submits an interactive job and stays with it.
    Session(Box<Session>),
    /// Waits to hear how a job ends.
    Watch(JobId),
    /// Works in a scope.
    Agent(Box<Agent>),
}

#[derive(Debug)]
pub(super) struct Session {
    pub(super) spec: JobSpec,
    pub(super) job: Option<JobId>,
    /// The run it was last told about.
    pub(super) info: Option<Arc<RunInfo>>,
    /// When the command of an `salloc` ends and it gives the allocation back.
    leaves_at: Option<Time>,
    /// The status its command ends with, decided once.
    exit: Option<Exit>,
}

impl Session {
    pub(super) fn new(spec: JobSpec) -> Self {
        Self {
            spec,
            job: None,
            info: None,
            leaves_at: None,
            exit: None,
        }
    }
}

pub(super) fn cred(uid: u32) -> Cred {
    Cred {
        uid,
        gid: uid,
        groups: Vec::new(),
    }
}

impl World<'_> {
    /// Somebody new turns up.
    pub(super) fn arrive(&mut self) {
        if self.setup.reservations && self.rng.percent(12) {
            return self.reservation_request();
        }
        if self.setup.accounting && self.rng.percent(10) {
            return self.accounting_request();
        }
        if self.setup.scopes && self.rng.percent(30) {
            if self.rng.percent(80) {
                let uid = *self.rng.pick(&USERS).unwrap_or(&USERS[0]);
                return self.new_agent(uid, None);
            }
            return self.scope_request();
        }
        let what = self.rng.weighted(&[30, 14, 7, 42, 5]);
        let user = *self.rng.pick(&USERS).unwrap_or(&USERS[0]);
        let (uid, role) = match what {
            0 => {
                let mut spec = self.spec(JobKind::Batch);
                self.name_from_outside(user, &mut spec);
                (user, Role::Once(Box::new(Request::Submit(Box::new(spec)))))
            }
            1 | 2 => {
                let kind = if what == 1 {
                    JobKind::Run
                } else {
                    JobKind::Alloc
                };
                let mut spec = self.spec(kind);
                self.name_from_outside(user, &mut spec);
                (user, Role::Session(Box::new(Session::new(spec))))
            }
            3 => {
                let (uid, request) = self.request();
                (uid, Role::Once(Box::new(request)))
            }
            _ => (user, Role::Watch(self.some_job())),
        };
        self.add_client(uid, role);
    }

    pub(super) fn add_client(&mut self, uid: u32, role: Role) {
        let id = self.clients.len();
        self.clients.push(Client {
            cred: cred(uid),
            conn: None,
            role,
            done: false,
        });
        self.later(Span(0), Action::Client(id));
    }

    /// With scopes about, somebody outside of them names one at times, or a key.
    fn name_from_outside(&mut self, uid: u32, spec: &mut JobSpec) {
        if !self.setup.scopes {
            return;
        }
        if self.rng.percent(20) {
            spec.scope = self.some_scope(uid);
        }
        self.with_key(uid, spec);
    }

    /// The client connects if it must, and says what it has to say.
    pub(super) fn client_wake(&mut self, id: usize) {
        let Some(c) = self.clients.get(id).filter(|c| !c.done) else {
            return;
        };
        if matches!(c.role, Role::Agent(_)) {
            return self.agent_wake(id);
        }
        if let Some(conn) = c.conn {
            return self.client_leaving(id, conn);
        }
        let Some(conn) = self.connect(Peer::Client(id)) else {
            let again = Span(self.rng.range(200, 3_000));
            return self.later(again, Action::Client(id));
        };
        let Some(c) = self.clients.get_mut(id) else {
            return;
        };
        c.conn = Some(conn);
        let cred = c.cred.clone();
        let request = match &c.role {
            Role::Once(r) => (**r).clone(),
            Role::Watch(job) => Request::Watch(*job),
            Role::Session(s) => match s.job {
                None => Request::Submit(Box::new(s.spec.clone())),
                Some(job) => Request::Reattach(job),
            },
            Role::Agent(_) => return,
        };
        self.send(conn, true, Msg::Request(cred, request));
    }

    /// An `salloc` whose command has ended gives the allocation back.
    fn client_leaving(&mut self, id: usize, conn: ConnId) {
        let fresh = if self.rng.percent(70) {
            Exit::default()
        } else {
            Exit { code: 3, signal: 0 }
        };
        let now = self.now;
        let Some(c) = self.clients.get_mut(id) else {
            return;
        };
        let cred = c.cred.clone();
        let Role::Session(s) = &mut c.role else {
            return;
        };
        let Some(job) = s.job.filter(|_| s.leaves_at.is_some_and(|t| t <= now)) else {
            return;
        };
        s.leaves_at = None;
        let exit = *s.exit.get_or_insert(fresh);
        self.released.entry(job).or_default().push(exit);
        let request = Request::Relinquish { job, exit };
        self.send(conn, true, Msg::Request(cred, request));
    }

    pub(super) fn client_reply(&mut self, id: usize, reply: Reply) {
        if (self.clients.get(id)).is_some_and(|c| matches!(c.role, Role::Agent(_))) {
            return self.agent_reply(id, reply);
        }
        let now = self.now;
        let leaves = Span(self.rng.range(0, 60_000));
        let Some(c) = self.clients.get_mut(id).filter(|c| !c.done) else {
            return;
        };
        let mut attach = Vec::new();
        let over = match (&mut c.role, reply) {
            (Role::Watch(_), Reply::Event(e)) => matches!(e, JobEvent::Finished(_)),
            (Role::Once(_) | Role::Watch(_), _) | (_, Reply::Refused(_)) => true,
            (Role::Session(s), Reply::Submitted { job, .. }) => {
                s.job = Some(job);
                false
            }
            (Role::Session(s), Reply::Event(e)) => match e {
                JobEvent::Started(info) => {
                    match s.spec.kind {
                        JobKind::Alloc => {
                            s.leaves_at = s.leaves_at.or(Some(now + leaves));
                        }
                        JobKind::Batch | JobKind::Run => {
                            attach = info.peers.iter().map(|p| p.node.idx()).collect();
                        }
                    }
                    s.info = Some(info);
                    false
                }
                JobEvent::Finished(_) => true,
                JobEvent::Waiting(_) | JobEvent::Requeued => false,
            },
            // The answer to giving the allocation back.
            (Role::Session(_), Reply::Failed(list)) => !list.is_empty(),
            (
                Role::Session(_),
                Reply::Reserved(_)
                | Reply::Service(_)
                | Reply::Estimate { .. }
                | Reply::Accounted(_)
                | Reply::Sweep(_)
                | Reply::Artifact(..)
                | Reply::Undone { .. }
                | Reply::Federation(_)
                | Reply::Dispatch(_)
                | Reply::TriggerSet(_),
            )
            | (Role::Agent(_), _) => false,
        };
        let run = match &c.role {
            Role::Session(s) => s.info.as_ref().map(|i| i.run),
            Role::Once(_) | Role::Watch(_) | Role::Agent(_) => None,
        };
        let wake = match &c.role {
            Role::Session(s) => s.leaves_at.filter(|_| !over),
            Role::Once(_) | Role::Watch(_) | Role::Agent(_) => None,
        };
        if over {
            return self.client_leaves(id);
        }
        if let Some(at) = wake {
            self.at(at.max(now), Action::Client(id));
        }
        if let Some(run) = run {
            for node in attach {
                let soon = Span(self.rng.range(0, 500));
                self.later(
                    soon,
                    Action::Attach {
                        client: id,
                        node,
                        run,
                    },
                );
            }
        }
    }

    /// The tasks of an interactive run start on a node when its client asks for them.
    pub(super) fn attach(&mut self, client: usize, node: usize, run: Run) {
        let current = |c: &Client| match &c.role {
            Role::Session(s) => !c.done && s.info.as_ref().is_some_and(|i| i.run == run),
            Role::Once(_) | Role::Watch(_) | Role::Agent(_) => false,
        };
        if !self.clients.get(client).is_some_and(current) {
            return;
        }
        let reachable = self
            .nodes
            .get(node)
            .is_some_and(|n| n.running && !n.cut_off);
        if !reachable {
            let again = Span(self.rng.range(500, 3_000));
            return self.later(again, Action::Attach { client, node, run });
        }
        let mut out = Vec::new();
        self.nodes[node].attach(run, self.now, &mut out);
        self.node_out(node, out);
    }

    /// The connection is gone from under the client.
    pub(super) fn client_notice(&mut self, id: usize) {
        let again = Span(self.rng.range(100, 4_000));
        let gives_up = self.rng.percent(10);
        let Some(c) = self.clients.get_mut(id).filter(|c| !c.done) else {
            return;
        };
        c.conn = None;
        match &c.role {
            // An `srun` that knows its job comes back for it.
            Role::Session(s) if s.job.is_some() && !gives_up => {
                self.later(again, Action::Client(id));
            }
            Role::Agent(_) if !gives_up => {
                self.later(again, Action::Client(id));
            }
            Role::Once(_) | Role::Watch(_) | Role::Session(_) | Role::Agent(_) => {
                self.client_leaves(id);
            }
        }
    }

    /// The client is over, for whatever reason: its connection closes, and nodes on which
    /// its tasks run find out a little later.
    pub(super) fn client_leaves(&mut self, id: usize) {
        let Some(c) = self.clients.get_mut(id).filter(|c| !c.done) else {
            return;
        };
        c.done = true;
        let conn = c.conn.take();
        let tasks = match &c.role {
            Role::Session(s) if s.spec.kind == JobKind::Run => s.info.clone(),
            Role::Once(_) | Role::Watch(_) | Role::Session(_) | Role::Agent(_) => None,
        };
        if let Some(conn) = conn {
            self.peer_closes(conn);
        }
        if let Some(info) = tasks {
            for peer in &info.peers {
                let soon = Span(self.rng.range(1, 2_000));
                let node = peer.node.idx();
                self.later(
                    soon,
                    Action::ClientGone {
                        node,
                        run: info.run,
                    },
                );
            }
        }
    }
}
