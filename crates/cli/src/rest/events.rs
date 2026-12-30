//! `GET /events`: what happens in the cluster as server-sent events. The data of each is a
//! line of `purr events` and its id the position to go on from, which a browser's
//! `EventSource` sends back as `Last-Event-ID` when it connects again.

use std::fmt::Write;
use std::io::ErrorKind;
use std::time::Duration;

use purr_conf::grammar;
use purr_core::news::{NewsFilter, NewsView};
use purr_core::view::{Answer, Query};
use purr_net::http::Head;

use super::auth::Way;
use super::reply::{Failure, during};
use crate::ctl::CtlError;
use crate::facts::People;
use crate::{args, events, text};

/// Something is sent at least this often, so that a listener who has gone is noticed and no
/// proxy takes the stream for dead.
const BEAT: Duration = Duration::from_secs(15);

const START: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
    Cache-Control: no-store\r\nConnection: close\r\n\r\n";

/// A stream that is ready to be told.
#[derive(Debug)]
pub(super) struct Following {
    way: Way,
    filter: NewsFilter,
    first: NewsView,
    /// When the token is over, in seconds since 1970; so is the stream then.
    until: Option<i64>,
}

fn filter(head: &Head, params: &[(String, String)]) -> Result<NewsFilter, Failure> {
    let param = |name: &str| {
        let found = params.iter().rev().find(|p| p.0 == name);
        found.map(|p| p.1.as_str()).filter(|v| !v.is_empty())
    };
    let since = head.field("last-event-id").or_else(|| param("since"));
    let since = since.filter(|s| !s.is_empty()).map(|position| {
        let bad = |_| Failure::bad(format!("Invalid position: {position}"));
        position.parse::<u64>().map_err(bad)
    });
    let list = |name| param(name).into_iter().flat_map(|l| l.split(','));
    let jobs = list("jobs").map(|word| {
        grammar::job_sel(word).map_err(|_| Failure::bad(format!("Invalid job id: {word}")))
    });
    let uids = list("users")
        .map(|name| args::uid(name).ok_or_else(|| Failure::bad(format!("Invalid user: {name}"))));
    Ok(NewsFilter {
        since: since.transpose()?,
        jobs: jobs.collect::<Result<_, _>>()?,
        uids: uids.collect::<Result<_, _>>()?,
        scope: param("scope").map(str::to_owned),
    })
}

fn ask(way: &mut Way, filter: &NewsFilter) -> Result<NewsView, CtlError> {
    match way.ctl()?.ask(Query::News(filter.clone()))? {
        Answer::News(view) => Ok(view),
        Answer::Jobs(_)
        | Answer::Queue(_)
        | Answer::Cluster(_)
        | Answer::Config(_)
        | Answer::Stats(_)
        | Answer::History(_)
        | Answer::Script(_)
        | Answer::Pong { .. }
        | Answer::Explained(_)
        | Answer::Scopes(_, _)
        | Answer::Accounts(_)
        | Answer::Priorities(_)
        | Answer::Report(_)
        | Answer::Accounting(_)
        | Answer::Bundle(_)
        | Answer::ConfigFile(_, _, _)
        | Answer::Crontab(_)
        | Answer::Triggers(_)
        | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
    }
}

/// Asks to follow; a refusal can still be answered as one.
pub(super) fn open(
    mut way: Way,
    head: &Head,
    params: &[(String, String)],
) -> Result<Following, Failure> {
    let filter = filter(head, params)?;
    let first = ask(&mut way, &filter).map_err(during("events"))?;
    let until = way.who().until;
    Ok(Following {
        way,
        filter,
        first,
        until,
    })
}

/// What the controller told, as events.
fn frames(view: &NewsView, people: &People) -> String {
    let mut out = String::new();
    let mut frame = |position: u64, kind: &str, data: &str| {
        let data = data.trim_end();
        let _ = write!(out, "id: {position}\nevent: {kind}\ndata: {data}\n\n");
    };
    if let Some((from, to)) = view.gap {
        frame(to, "gap", &events::gap_line(from, to));
    }
    for news in &view.news {
        let line = events::line(news, people);
        frame(news.position, events::kind(&news.what), &line);
    }
    // Where to go on from, also when nothing passed the filter.
    if view.news.last().is_none_or(|n| n.position < view.position) {
        let _ = write!(out, "id: {}\n\n", view.position);
    }
    out
}

impl Following {
    /// Tells what happens until the listener goes; `send` says whether it is still there.
    pub(super) fn follow(mut self, send: &mut dyn FnMut(&[u8]) -> bool) {
        if !send(START.as_bytes()) {
            return;
        }
        let people = People::default();
        let mut view = std::mem::take(&mut self.first);
        loop {
            if !send(frames(&view, &people).as_bytes()) {
                return;
            }
            self.filter.since = Some(view.position);
            match self.next(send) {
                Some(next) => view = next,
                None => return,
            }
        }
    }

    /// The next thing the controller tells.
    fn next(&mut self, send: &mut dyn FnMut(&[u8]) -> bool) -> Option<NewsView> {
        loop {
            if self.until.is_some_and(|end| text::now().secs() >= end) {
                return None;
            }
            let ctl = self.way.ctl().ok()?;
            ctl.conn().stream().set_read_timeout(Some(BEAT)).ok()?;
            match ctl.answer() {
                Ok(Answer::News(view)) => return Some(view),
                Err(CtlError::Unreachable(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    if !send(b": nothing new\n\n") {
                        return None;
                    }
                }
                // It is being restarted, most likely.
                Err(CtlError::Unreachable(e)) if e.kind() != ErrorKind::InvalidData => {
                    self.way.hang_up();
                    return ask(&mut self.way, &self.filter).ok();
                }
                _ => return None,
            }
        }
    }
}
