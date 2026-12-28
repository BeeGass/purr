//! Programs that work in scopes: they open one, stay in it, submit jobs, some with keys or
//! tied to themselves, open scopes within it, end and resume them, and go away. Other people
//! name scopes and keys from outside as well.

use purr_core::ids::JobId;
use purr_core::job::JobState;
use purr_core::msg::{JobSel, Reply, Request, SignalScope};
use purr_core::scope::{Limits, Race};
use purr_core::spec::{JobKind, JobSpec};
use purr_core::time::Span;

use super::client::{Role, Session, USERS};
use super::{Action, Msg, World};

#[derive(Debug)]
pub(super) struct Agent {
    pub(super) path: String,
    limits: Limits,
    pub(super) stage: Stage,
    /// How many more things it does before it leaves.
    left: u32,
    /// Jobs it submitted.
    jobs: Vec<JobId>,
}

/// Where it is on its way into its scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    /// The scope is yet to be opened.
    Opening,
    /// Asked to be let in.
    Entering,
    Inside,
}

/// Names of scopes, few enough that they meet.
const NAMES: [&str; 4] = ["s0", "s1", "s2", "s3"];

impl World<'_> {
    /// Somebody starts working in a scope, or joins one.
    pub(super) fn new_agent(&mut self, uid: u32, path: Option<String>) {
        let path = path.unwrap_or_else(|| self.new_path(uid));
        let agent = Agent {
            path,
            limits: self.limits(),
            stage: Stage::Opening,
            left: 1 + self.rng.below(12) as u32,
            jobs: Vec::new(),
        };
        self.add_client(uid, Role::Agent(Box::new(agent)));
    }

    /// The path of a new scope: within one that is there, or at the top.
    fn new_path(&mut self, uid: u32) -> String {
        let name = *self.rng.pick(&NAMES).unwrap_or(&NAMES[0]);
        let open: Vec<String> = (self.books.open_scopes())
            .filter(|(u, _)| *u == uid)
            .map(|(_, p)| p.to_owned())
            .collect();
        match self.rng.pick(&open) {
            Some(outer) if self.rng.percent(45) => format!("{outer}/{name}"),
            _ => name.to_owned(),
        }
    }

    fn limits(&mut self) -> Limits {
        let partitions = if self.rng.percent(12) {
            let list: &[&str] = match self.rng.below(3) {
                0 => &["main"],
                1 => &["agents", "debug"],
                _ => &["agents", "main", "spare"],
            };
            let known = |p: &&&str| self.config.partitions.iter().any(|c| c.name == **p);
            list.iter().filter(known).map(|p| (*p).to_owned()).collect()
        } else {
            Vec::new()
        };
        Limits {
            gpu: (self.rng.percent(20)).then(|| Span(self.rng.range(0, 200_000))),
            cpu: (self.rng.percent(25)).then(|| Span(self.rng.range(0, 3_000_000))),
            jobs: (self.rng.percent(30)).then(|| self.rng.below(6) as u32),
            rate: (self.rng.percent(20)).then(|| 1 + self.rng.below(5) as u32),
            failures: (self.rng.percent(30)).then(|| 1 + self.rng.below(2) as u32),
            lease: (self.rng.percent(40)).then(|| Span(self.rng.range(1_000, 90_000))),
            race: match self.rng.below(100) {
                0..5 => Race::FirstMatch(vec![self.condition()]),
                5..15 => Race::FirstSuccess,
                _ => Race::None,
            },
            partitions,
        }
    }

    /// An open scope of a user, if there is one.
    pub(super) fn some_scope(&mut self, uid: u32) -> Option<String> {
        let open: Vec<String> = (self.books.open_scopes())
            .filter(|(u, _)| *u == uid)
            .map(|(_, p)| p.to_owned())
            .collect();
        self.rng.pick(&open).cloned()
    }

    /// Any scope the state knows, over or not, mostly one of the user's.
    fn any_scope(&mut self, uid: u32) -> Option<String> {
        let all: Vec<(u32, String)> = (self.disk.state.scopes.iter())
            .map(|(u, p, _)| (u, p.to_owned()))
            .collect();
        let own: Vec<&String> = (all.iter())
            .filter(|(u, _)| *u == uid)
            .map(|(_, p)| p)
            .collect();
        if self.rng.percent(90)
            && let Some(path) = self.rng.pick(&own)
        {
            return Some((*path).clone());
        }
        self.rng.pick(&all).map(|(_, p)| p.clone())
    }

    /// Gives a job a key at times. Whoever uses a key again mostly means the same job.
    pub(super) fn with_key(&mut self, uid: u32, spec: &mut JobSpec) {
        if spec.kind != JobKind::Batch || !self.rng.percent(30) {
            return;
        }
        let key = format!("k{}", self.rng.below(5));
        if self.rng.percent(75)
            && let Some(before) = self.keyed.get(&(uid, key.clone()))
        {
            let scope = spec.scope.take();
            let tied = spec.tied;
            *spec = before.clone();
            (spec.scope, spec.tied) = (scope, tied);
            return;
        }
        spec.key = Some(key.clone());
        self.keyed.insert((uid, key), spec.clone());
    }

    /// The connection of an agent is there, or it must be made again.
    pub(super) fn agent_wake(&mut self, id: usize) {
        let Some(c) = self.clients.get(id).filter(|c| !c.done) else {
            return;
        };
        let cred = c.cred.clone();
        let Role::Agent(agent) = &c.role else {
            return;
        };
        let (path, stage, limits) = (agent.path.clone(), agent.stage, agent.limits.clone());
        let Some(conn) = c.conn else {
            let Some(conn) = self.connect(super::Peer::Client(id)) else {
                let again = Span(self.rng.range(200, 3_000));
                return self.later(again, Action::Client(id));
            };
            self.clients[id].conn = Some(conn);
            if stage == Stage::Opening {
                let limits = Box::new(limits);
                let open = Request::OpenScope { path, limits };
                return self.send(conn, true, Msg::Request(cred, open));
            }
            self.set_stage(id, Stage::Entering);
            let job = self.runs_in(cred.uid);
            return self.send(conn, true, Msg::Enter(cred, path, job));
        };
        if stage != Stage::Inside {
            return;
        }
        if self.calm.is_some() {
            return self.client_leaves(id);
        }
        self.agent_acts(id, conn);
    }

    /// A job of the user that the agent says it runs in, at times.
    fn runs_in(&mut self, uid: u32) -> Option<JobId> {
        if !self.rng.percent(15) {
            return None;
        }
        let running: Vec<JobId> = (self.disk.state.jobs.iter())
            .filter(|j| j.spec.cred.uid == uid && j.spec.scope.is_some() && j.holds_resources())
            .map(|j| j.id)
            .collect();
        self.rng.pick(&running).copied()
    }

    fn set_stage(&mut self, id: usize, stage: Stage) {
        if let Some(Role::Agent(a)) = self.clients.get_mut(id).map(|c| &mut c.role) {
            a.stage = stage;
        }
    }

    pub(super) fn agent_reply(&mut self, id: usize, reply: Reply) {
        let Some(c) = self.clients.get_mut(id).filter(|c| !c.done) else {
            return;
        };
        let (cred, conn) = (c.cred.clone(), c.conn);
        let Role::Agent(agent) = &mut c.role else {
            return;
        };
        let done = matches!(&reply, Reply::Failed(list) if list.is_empty());
        match agent.stage {
            Stage::Opening if done => {
                agent.stage = Stage::Entering;
                let path = agent.path.clone();
                let job = self.runs_in(cred.uid);
                if let Some(conn) = conn {
                    self.send(conn, true, Msg::Enter(cred, path, job));
                }
            }
            Stage::Entering if done => {
                agent.stage = Stage::Inside;
                self.count("agents let into a scope");
                let soon = Span(self.rng.range(0, 8_000));
                self.later(soon, Action::Client(id));
            }
            Stage::Opening | Stage::Entering => self.client_leaves(id),
            Stage::Inside => {
                if let Reply::Submitted { job, .. } = reply {
                    agent.jobs.push(job);
                }
            }
        }
    }

    /// One thing that somebody does who is in a scope.
    fn agent_acts(&mut self, id: usize, conn: purr_core::ids::ConnId) {
        let next = Span(self.rng.range(0, 10_000));
        let Some(c) = self.clients.get_mut(id) else {
            return;
        };
        let cred = c.cred.clone();
        let uid = cred.uid;
        let Role::Agent(agent) = &mut c.role else {
            return;
        };
        if agent.left == 0 {
            return self.client_leaves(id);
        }
        agent.left -= 1;
        let (path, jobs) = (agent.path.clone(), agent.jobs.clone());
        let request = match self.rng.weighted(&[40, 6, 10, 4, 6, 5, 14, 6, 3, 9]) {
            // Its own scope, which it must not open: it could end it, wait until it is
            // forgotten, and open it again without limits.
            8 => Some(Request::OpenScope {
                path: path.clone(),
                limits: Box::default(),
            }),
            0 => {
                let mut spec = self.spec(JobKind::Batch);
                spec.scope = (self.rng.percent(8)).then(|| self.any_scope(uid)).flatten();
                spec.tied = spec.array.is_none() && self.rng.percent(30);
                self.with_key(uid, &mut spec);
                Some(Request::Submit(Box::new(spec)))
            }
            1 => {
                let kind = if self.rng.percent(60) {
                    JobKind::Run
                } else {
                    JobKind::Alloc
                };
                let mut spec = self.spec(kind);
                spec.scope = Some(path.clone());
                self.add_client(uid, Role::Session(Box::new(Session::new(spec))));
                None
            }
            2 => {
                let name = *self.rng.pick(&NAMES).unwrap_or(&NAMES[0]);
                let depth = path.split('/').count();
                let deeper = if depth < 8 {
                    format!("{path}/{name}")
                } else {
                    path.clone()
                };
                self.new_agent(uid, Some(deeper));
                None
            }
            3 => {
                self.new_agent(uid, Some(path.clone()));
                None
            }
            4 => {
                let target = if self.rng.percent(60) {
                    path.clone()
                } else {
                    self.any_scope(uid).unwrap_or_else(|| path.clone())
                };
                Some(Request::EndScope(target))
            }
            5 => {
                let target = self.any_scope(uid).unwrap_or_else(|| path.clone());
                Some(Request::ResumeScope(target))
            }
            6 => {
                let job = match self.rng.pick(&jobs) {
                    Some(job) if self.rng.percent(85) => *job,
                    _ => self.some_job(),
                };
                let jobs = vec![JobSel::job(job)];
                Some(match self.rng.below(3) {
                    0 => Request::Cancel {
                        jobs,
                        signal: None,
                        scope: SignalScope::Steps,
                    },
                    1 => Request::Requeue {
                        jobs,
                        hold: self.rng.percent(10),
                        incomplete: false,
                    },
                    _ => Request::Hold {
                        jobs,
                        as_user: true,
                    },
                })
            }
            7 => {
                // Mostly a job with a key, which others may wait for too.
                let keyed: Vec<JobId> = (self.disk.state.jobs.iter())
                    .filter(|j| j.spec.key.is_some() && j.state != JobState::Completed)
                    .map(|j| j.id)
                    .collect();
                let job = match self.rng.pick(&keyed) {
                    Some(job) => *job,
                    None => self.some_job(),
                };
                Some(Request::Watch(job))
            }
            _ => return self.client_leaves(id),
        };
        if let Some(request) = request {
            self.send(conn, true, Msg::Request(cred, request));
        }
        self.later(next, Action::Client(id));
    }

    /// What somebody who is not in any scope asks about scopes.
    pub(super) fn scope_request(&mut self) {
        let uid = *self.rng.pick(&USERS).unwrap_or(&USERS[0]);
        let Some(path) = self.any_scope(uid) else {
            return;
        };
        let request = match self.rng.weighted(&[35, 65]) {
            0 => Request::EndScope(path),
            _ => Request::ResumeScope(path),
        };
        self.add_client(uid, Role::Once(Box::new(request)));
    }

    /// An operator resumes what has stopped, so that all jobs come to an end.
    pub(super) fn resume_scopes(&mut self) {
        let stopped: Vec<(u32, String)> = (self.books.stopped_scopes())
            .map(|(uid, path)| (uid, path.to_owned()))
            .collect();
        for (uid, path) in stopped {
            let request = Request::ResumeScope(path);
            self.add_client(uid, Role::Once(Box::new(request)));
        }
    }
}
