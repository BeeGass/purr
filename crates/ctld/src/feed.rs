//! Tells those who follow the cluster what happens.

use std::collections::{HashMap, VecDeque};

use purr_core::event::Event;
use purr_core::news::{News, NewsFilter, NewsView, What};
use purr_core::state::State;
use purr_core::time::Time;

/// How much of the past is kept for those who were away for a while.
const KEPT: usize = 16_384;

/// A follower whose filter lets nothing through is told where the cluster is after this many
/// events, so that it does not come back with a position that is forgotten.
const QUIET: u64 = KEPT as u64 / 2;

struct Follower {
    filter: NewsFilter,
    /// Whose connection it is.
    user: u32,
    /// It knows everything up to here, once it was told at all.
    told: Option<u64>,
    /// Looked through up to here: nothing between `told` and this is for it.
    seen: u64,
}

/// What happened lately, and who wants to know.
pub(crate) struct Feed {
    /// Oldest first.
    recent: VecDeque<News>,
    /// Nothing is known any more of what happened up to here.
    forgotten: u64,
    /// Everything up to here is stored and may be told.
    stored: u64,
    /// By connection.
    followers: HashMap<u64, Follower>,
}

impl Feed {
    /// `applied`: the events of the past, which are not known one by one.
    pub(crate) fn new(applied: u64) -> Self {
        Self {
            recent: VecDeque::new(),
            forgotten: applied,
            stored: applied,
            followers: HashMap::new(),
        }
    }

    /// Takes in events that have just led to the state `st`.
    pub(crate) fn note(&mut self, events: &[Event], st: &State, now: Time) {
        let before = st.applied - events.len() as u64;
        for (position, event) in (before + 1..).zip(events) {
            if let Some((what, at)) = What::of(event, st) {
                let at = at.unwrap_or(now);
                self.recent.push_back(News { position, at, what });
            }
        }
        while self.recent.len() > KEPT {
            if let Some(oldest) = self.recent.pop_front() {
                self.forgotten = oldest.position;
            }
        }
    }

    /// Everything up to this position has been stored.
    pub(crate) const fn stored(&mut self, position: u64) {
        self.stored = position;
    }

    /// False if the user has `at_most` followers already.
    pub(crate) fn follow(
        &mut self,
        conn: u64,
        user: u32,
        filter: NewsFilter,
        at_most: Option<usize>,
    ) -> bool {
        let theirs = || self.followers.values().filter(|f| f.user == user).count();
        if at_most.is_some_and(|most| theirs() >= most) {
            return false;
        }
        let follower = Follower {
            filter,
            user,
            told: None,
            seen: 0,
        };
        self.followers.insert(conn, follower);
        true
    }

    pub(crate) fn leave(&mut self, conn: u64) {
        self.followers.remove(&conn);
    }

    /// The connections that have not been told everything, and for whom there is something
    /// to look through.
    pub(crate) fn behind(&self) -> Vec<u64> {
        let behind = |f: &Follower| f.told.is_none() || f.seen < self.stored;
        let list = self.followers.iter().filter(|(_, f)| behind(f));
        list.map(|(conn, _)| *conn).collect()
    }

    /// What to tell a follower next, if anything.
    pub(crate) fn next(&mut self, conn: u64) -> Option<NewsView> {
        let follower = self.followers.get_mut(&conn)?;
        let known = follower.told.or(follower.filter.since);
        let known = known.unwrap_or(self.stored);
        // What it was not told of since had nothing for it.
        let reached = follower.told.map_or(known, |told| told.max(follower.seen));
        // A position from the future belongs to a state that was replaced by an older one.
        let from = if (self.forgotten..=self.stored).contains(&reached) {
            reached
        } else {
            self.forgotten
        };
        let start = self.recent.partition_point(|n| n.position <= from);
        let end = self.recent.partition_point(|n| n.position <= self.stored);
        let news = self.recent.range(start..end);
        let news = news.filter(|n| follower.filter.wants(&n.what));
        let view = NewsView {
            position: self.stored,
            gap: (from != reached).then_some((known, from)),
            news: news.cloned().collect(),
        };
        follower.seen = self.stored;
        let first = follower.told.is_none();
        let lately = self.stored.saturating_sub(known) < QUIET;
        if !first && view.gap.is_none() && view.news.is_empty() && lately {
            return None;
        }
        follower.told = Some(self.stored);
        Some(view)
    }
}

#[cfg(test)]
mod tests {
    use purr_core::cluster::NodeAdmin;
    use purr_core::ids::JobId;
    use purr_core::msg::JobSel;

    use super::*;

    /// Events that a follower of one job does not want.
    fn happen(feed: &mut Feed, up_to: u64) {
        for position in feed.stored + 1..=up_to {
            let what = What::Node {
                name: "n1".into(),
                admin: NodeAdmin::Up,
                reason: None,
            };
            let at = Time(0);
            feed.recent.push_back(News { position, at, what });
        }
        feed.stored(up_to);
    }

    fn one_job() -> NewsFilter {
        NewsFilter {
            jobs: vec![JobSel::job(JobId(1))],
            ..NewsFilter::default()
        }
    }

    #[test]
    fn what_holds_nothing_for_a_follower_is_looked_through_once() {
        let mut feed = Feed::new(0);
        assert!(feed.follow(7, 1000, one_job(), None));
        assert_eq!(feed.next(7).map(|v| v.position), Some(0));
        assert_eq!(feed.behind(), Vec::<u64>::new());
        happen(&mut feed, 100);
        assert_eq!(feed.behind(), [7]);
        assert!(feed.next(7).is_none());
        assert_eq!(feed.behind(), Vec::<u64>::new(), "looked through");
        // In time it is told where the cluster is, before it could miss anything.
        happen(&mut feed, QUIET);
        let view = feed.next(7).expect("a position");
        assert_eq!((view.position, view.gap, view.news), (QUIET, None, vec![]));
        assert!(feed.next(7).is_none());
    }

    #[test]
    fn one_user_has_only_so_many_followers() {
        let mut feed = Feed::new(0);
        for conn in 0..3 {
            assert!(feed.follow(conn, 1000, one_job(), Some(3)));
        }
        assert!(!feed.follow(3, 1000, one_job(), Some(3)));
        assert!(feed.follow(4, 1001, one_job(), Some(3)));
        assert!(feed.follow(5, 1000, one_job(), None));
        feed.leave(0);
        feed.leave(5);
        assert!(feed.follow(6, 1000, one_job(), Some(3)));
    }
}
