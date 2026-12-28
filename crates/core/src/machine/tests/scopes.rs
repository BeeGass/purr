//! Scopes: what they allow, and how they end.

mod access;
mod content;
mod endings;
mod keys;
mod limits;
mod races;
mod tenant;

use super::*;
use crate::msg::{ApiError, Remedy, ReserveSpec};
use crate::scope::{Cost, End, Limits, ScopeView};
use crate::view::ScopeFilter;

const HOUR: i64 = 3600;

impl World {
    fn open(&mut self, path: &str, limits: Limits) {
        assert_eq!(self.try_open(path, limits), OK);
    }

    fn try_open(&mut self, path: &str, limits: Limits) -> Reply {
        let limits = Box::new(limits);
        self.ask(
            USER,
            Request::OpenScope {
                path: path.into(),
                limits,
            },
        )
    }

    fn submit_to(&mut self, path: &str, spec: JobSpec) -> JobId {
        self.submit(within(path, spec))
    }

    /// Why a job cannot be submitted.
    fn refusal(&mut self, spec: JobSpec) -> ApiError {
        match self.ask(USER, Request::Submit(Box::new(spec))) {
            Reply::Refused(e) => e,
            other => panic!("accepted: {other:?}"),
        }
    }

    fn enter(&mut self, conn: u64, path: &str) {
        self.enter_from(conn, path, None);
    }

    fn enter_from(&mut self, conn: u64, path: &str, job: Option<JobId>) {
        self.input(Input::Entered {
            conn: ConnId(conn),
            uid: USER,
            path: path.into(),
            job,
        });
    }

    fn view(&self, path: &str) -> Option<ScopeView> {
        let within = Some(path.to_owned());
        let all = self.core.scopes(&ScopeFilter { uid: None, within });
        all.into_iter().find(|s| s.path == path)
    }

    /// Why a scope is over.
    fn over(&self, path: &str) -> Option<End> {
        Some(self.view(path).expect("known").scope.ended?.0)
    }

    fn fail(&mut self, job: JobId, code: u8) {
        self.report(0, job, NodeEnd::Ended, code, 0);
    }
}

fn within(path: &str, spec: JobSpec) -> JobSpec {
    JobSpec {
        scope: Some(path.into()),
        ..spec
    }
}

fn confined(path: &str) -> Caller {
    Caller {
        scope: Some(path.into()),
        ..cred(USER).into()
    }
}

fn hours(gpu: f64, cpu: f64) -> Cost {
    let span = |h: f64| Span((h * 3_600_000.0) as i64);
    Cost {
        gpu: span(gpu),
        cpu: span(cpu),
    }
}
