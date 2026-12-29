//! Hand-written cases: who gets in when, mostly on one node that is in all three partitions.

use super::*;

/// A job on one node that needs these cores, GB, and units of a GPU.
fn small(part: PartIdx, cores: u32, mem_gb: u64, units: u32, limit_s: i64) -> Wish {
    Wish {
        part,
        nodes: 1,
        cpus: cores * 2,
        mem_gb,
        gpus: Err(units),
        exclusive: false,
        limit: limit_s * 1000,
    }
}

/// One node in all partitions, and jobs that are submitted to it.
struct Inn {
    s: Scheduler,
    now: i64,
}

impl Inn {
    fn new() -> Self {
        let mut s = cluster(1);
        s.set_usable(NodeIdx(1), false);
        Self { s, now: 0 }
    }

    /// Only the second GPU is left. A job that lends holds this many units of it, and guests can
    /// have `offer` units together.
    fn lending(units: u32, offer: u32) -> Self {
        let mut inn = Self::new();
        let other = small(MAIN, 1, 1, UNITS, 1000);
        assert_eq!(inn.submit(100, &[MAIN], other), [100]);
        let lender = small(LENDING, 1, 1, units, 1000);
        assert_eq!(inn.submit(101, &[LENDING], lender), [101]);
        assert_eq!(inn.lend(offer), []);
        inn
    }

    /// The node measures how many units of its second GPU guests can have together.
    fn lend(&mut self, offer: u32) -> Vec<u32> {
        self.s.set_offers(NodeIdx(0), &[(0, false), (offer, true)]);
        self.run()
    }

    fn queue(&mut self, id: u32, parts: &[PartIdx], wish: Wish) {
        let (id, res, limit) = (JobId(id), wish.resources(), Span(wish.limit));
        (self.s).enqueue(
            id,
            1,
            parts,
            &res,
            limit,
            false,
            None,
            Time(0),
            &gres,
            &node_name,
        );
    }

    /// Submits a job and says which jobs start.
    fn submit(&mut self, id: u32, parts: &[PartIdx], wish: Wish) -> Vec<u32> {
        self.queue(id, parts, wish);
        self.run()
    }

    fn run(&mut self) -> Vec<u32> {
        let starts = run(&mut self.s, self.now);
        starts.iter().map(|s| s.job.0).collect()
    }

    fn end(&mut self, id: u32) -> Vec<u32> {
        self.s.free_node(JobId(id), NodeIdx(0), Time(self.now));
        self.run()
    }

    fn sent_away(&mut self) -> Vec<u32> {
        self.s.take_evicted().iter().map(|j| j.0).collect()
    }

    fn explain(&self, id: u32, part: PartIdx, wish: Wish) -> Explanation {
        let (res, limit, lookups) = (wish.resources(), Span(wish.limit), (&gres, &node_name));
        let lookups: Lookups<'_> = (lookups.0, lookups.1);
        let told = (self.s).explain(JobId(id), &res, limit, false, lookups, Time(self.now));
        told.into_iter().find(|e| e.part == part).unwrap()
    }
}

#[test]
fn only_guests_whose_leaving_helps_are_sent_away() {
    let mut inn = Inn::new();
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 30, 0, 100)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 1, 0, 100)), [2]);
    assert_eq!(inn.submit(3, &[SPARE], small(SPARE, 1, 1, 40, 100)), [3]);
    // The youngest guest that matters goes first.
    assert_eq!(inn.submit(4, &[MAIN], small(MAIN, 1, 17, 0, 100)), []);
    assert_eq!(inn.sent_away(), [3]);
    assert_eq!(inn.end(3), [4]);
    // Job 2 would have to go first, but without job 1 it may as well stay.
    assert_eq!(inn.submit(5, &[MAIN], small(MAIN, 1, 20, 0, 100)), []);
    assert_eq!(inn.sent_away(), [1]);
    assert_eq!(inn.end(1), [5]);
    // Nobody is in the way of a job that needs nothing they hold.
    assert_eq!(inn.submit(6, &[MAIN], small(MAIN, 2, 1, 96, 100)), [6]);
    assert_eq!(inn.sent_away(), []);
}

#[test]
fn cores_are_in_the_way_only_of_jobs_that_do_not_lend() {
    let mut inn = Inn::new();
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 10, 1, 0, 100)), [1]);
    assert_eq!(inn.submit(2, &[LENDING], small(LENDING, 8, 1, 0, 100)), [2]);
    assert_eq!(inn.submit(3, &[MAIN], small(MAIN, 8, 1, 0, 100)), []);
    assert_eq!(inn.sent_away(), [1]);
    assert_eq!(inn.end(1), [3]);
    // All cores are taken, half of them by a job that lends them.
    assert_eq!(inn.submit(4, &[SPARE], small(SPARE, 9, 1, 0, 100)), []);
    assert_eq!(inn.submit(5, &[SPARE], small(SPARE, 8, 1, 0, 100)), [5]);
}

#[test]
fn guests_stay_away_from_what_is_about_to_be_used() {
    for (left, starts) in [(59, vec![]), (61, vec![3])] {
        let mut inn = Inn::new();
        assert_eq!(inn.submit(1, &[MAIN], small(MAIN, 1, 20, 0, left)), [1]);
        assert_eq!(inn.submit(2, &[MAIN], small(MAIN, 16, 40, 0, 100)), []);
        let guest = small(SPARE, 1, 20, 0, 1000);
        assert_eq!(inn.submit(3, &[SPARE], guest), starts, "{left} s before");
    }
}

#[test]
fn guests_start_as_soon_as_they_can() {
    let mut inn = Inn::new();
    inn.s.set_offers(NodeIdx(0), &[(50, false), (0, false)]);
    let half = |part| small(part, 1, 1, 90, 1000);
    assert_eq!(inn.submit(1, &[LENDING], half(LENDING)), [1]);
    assert_eq!(inn.submit(2, &[MAIN], half(MAIN)), [2]);
    // Nobody holds 6 units of the first device, but its owner is using it.
    assert_eq!(inn.submit(3, &[SPARE], small(SPARE, 1, 1, 6, 10)), []);
    assert_eq!(inn.submit(4, &[SPARE], small(SPARE, 1, 1, 40, 10)), []);
    assert_eq!(inn.submit(5, &[SPARE], small(SPARE, 1, 1, 40, 10)), []);
    assert_eq!(inn.run(), []);
    inn.s.set_offers(NodeIdx(0), &[(50, true), (0, false)]);
    assert_eq!(inn.run(), [3, 4], "what is lent shrinks with every guest");
    assert_eq!(inn.end(2), [5]);
    assert_eq!(inn.sent_away(), []);
}

#[test]
fn a_job_with_two_partitions_can_start_in_either() {
    let mut inn = Inn::new();
    let both = [MAIN, SPARE];
    assert_eq!(
        inn.submit(1, &[LENDING], small(LENDING, 16, 20, 0, 1000)),
        [1]
    );
    assert_eq!(
        inn.submit(2, &both, small(MAIN, 1, 20, 0, 100)),
        [2],
        "as a guest"
    );
    assert!(!inn.s.is_queued(JobId(2)));
    inn.end(1);
    // Now it waits as an owner for a guest to leave. There is room for it as a guest.
    assert_eq!(inn.submit(3, &[SPARE], small(SPARE, 14, 1, 0, 100)), [3]);
    assert_eq!(inn.submit(4, &[LENDING], small(LENDING, 1, 1, 0, 100)), [4]);
    assert_eq!(inn.submit(5, &both, small(MAIN, 1, 1, 0, 100)), []);
    assert_eq!(inn.sent_away(), [3]);
    assert_eq!(inn.end(3), [5]);
}

/// A job that starts ahead of its turn has to be over in time for the first one even if guests
/// take as long as they may to leave its place.
#[test]
fn a_job_ahead_of_its_turn_allows_for_guests_to_leave() {
    let mut inn = Inn::new();
    inn.s.set_patience(Span::from_secs(90));
    let half = |part, limit_s| small(part, 8, 1, 0, limit_s);
    assert_eq!(inn.submit(1, &[MAIN], half(MAIN, 600)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], half(SPARE, 3600)), [2]);
    assert_eq!(inn.submit(3, &[MAIN], small(MAIN, 16, 1, 0, 60)), []);
    let first = (JobId(3), Time::from_secs(600));
    assert_eq!(inn.s.planned(), [first]);
    assert_eq!(inn.submit(4, &[MAIN], half(MAIN, 511)), []);
    assert_eq!(inn.sent_away(), [], "it would be over too late");
    let mut other = Inn {
        s: inn.s.clone(),
        now: 0,
    };
    assert_eq!(other.end(2), [4], "the guest has left by itself");
    assert_eq!(inn.submit(5, &[MAIN], half(MAIN, 510)), []);
    assert_eq!(inn.sent_away(), [2]);
    inn.now = 90_000;
    assert_eq!(inn.end(2), [5]);
    assert_eq!(
        inn.s.planned()[0],
        first,
        "though the guest took all its time"
    );
    // Beside guests there is no need for that.
    inn.end(5);
    assert_eq!(inn.submit(6, &[SPARE], small(SPARE, 1, 1, 0, 100)), [6]);
    assert_eq!(inn.submit(7, &[MAIN], small(MAIN, 7, 1, 0, 510)), [7]);
}

/// If there is no time to wait for guests, that does not concern those who need not wait.
#[test]
fn a_job_without_the_time_to_wait_for_guests_is_planned_for_later() {
    let mut inn = Inn::new();
    inn.s.compare_above = 0;
    inn.s.set_patience(Span::from_secs(90));
    let half = |part, limit_s| small(part, 8, 1, 0, limit_s);
    let whole = |limit_s| small(MAIN, 16, 1, 0, limit_s);
    assert_eq!(inn.submit(1, &[MAIN], half(MAIN, 600)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], half(SPARE, 3600)), [2]);
    assert_eq!(inn.submit(3, &[MAIN], whole(60)), []);
    let hasty = half(MAIN, 590);
    assert_eq!(inn.submit(4, &[MAIN], hasty), []);
    assert_eq!(inn.submit(5, &[MAIN], whole(10)), []);
    let at = |id, s| (JobId(id), Time::from_secs(s));
    // It may have to wait for guests there as well.
    let plans = [at(3, 600), at(4, 660), at(5, 660 + 90 + 590)];
    assert_eq!(inn.s.planned(), plans);
    let told = inn.explain(4, MAIN, hasty);
    assert_eq!(told.changes, [Change::Limit(Span::from_secs(510))]);
    assert_eq!(inn.submit(6, &[LENDING], half(LENDING, 590)), [6]);
    assert_eq!(inn.sent_away(), []);
}

/// Its time begins when it starts, and nobody knows when that is if guests overstay.
#[test]
fn a_job_behind_one_that_waits_for_guests_is_planned_after_it() {
    // When the guest leaves, and for when the job behind is planned until then and afterwards.
    for (left, before, after) in [(10, 130, 110), (50, 150, 150)] {
        let mut inn = Inn::new();
        inn.s.set_patience(Span::from_secs(30));
        let whole = small(MAIN, 16, 1, 0, 100);
        assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 1, 0, 100)), [1]);
        assert_eq!(inn.submit(2, &[MAIN], whole), []);
        assert_eq!(inn.submit(3, &[MAIN], whole), []);
        let first = |inn: &Inn| (JobId(2), Time(inn.now) + INSTANT);
        let behind = |s| (JobId(3), Time::from_secs(s));
        assert_eq!(inn.s.planned(), [first(&inn), behind(130)]);
        inn.now = left * 1000;
        inn.s.pass.valid = false;
        assert_eq!(inn.run(), []);
        assert_eq!(inn.s.planned(), [first(&inn), behind(before)]);
        assert_eq!(inn.end(1), [2]);
        assert_eq!(inn.s.planned(), [behind(after)]);
    }
}

#[test]
fn a_guest_that_wants_the_node_to_itself_shares_no_core() {
    let mut inn = Inn::new();
    let mut alone = small(SPARE, 1, 1, 0, 100);
    alone.exclusive = true;
    assert_eq!(inn.submit(1, &[LENDING], small(LENDING, 1, 1, 0, 100)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], alone), []);
    assert_eq!(inn.end(1), [2]);
}

/// Owners fill the nodes that are in use already, and heavier ones last.
#[test]
fn guests_go_where_owners_go_last() {
    for (heavy, first) in [(2, 1), (1, 1)] {
        let mut s = cluster(heavy);
        let mut submit = |id, wish: Wish| {
            let (res, limit, one) = (wish.resources(), Span(wish.limit), false);
            let part = &[wish.part];
            s.enqueue(
                JobId(id),
                1,
                part,
                &res,
                limit,
                one,
                None,
                Time(0),
                &gres,
                &node_name,
            );
            run(&mut s, 0)[0].alloc.nodes[0].node.0
        };
        assert_eq!(submit(1, small(MAIN, 4, 1, 0, 100)), 0);
        assert_eq!(submit(2, small(SPARE, 4, 1, 0, 100)), first);
        assert_eq!(submit(3, small(MAIN, 4, 1, 0, 100)), 0, "side by side");
    }
}

/// A small job is in nobody's way, although a guest is still leaving for a large one.
#[test]
fn a_small_job_starts_beside_a_guest_that_is_leaving_for_a_large_one() {
    let mut inn = Inn::new();
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 30, 0, 100)), [1]);
    assert_eq!(inn.submit(2, &[MAIN], small(MAIN, 1, 40, 0, 100)), []);
    assert_eq!(inn.sent_away(), [1]);
    assert_eq!(inn.submit(3, &[MAIN], small(MAIN, 1, 2, 0, 100)), [3]);
    assert_eq!(inn.end(1), [2]);
}

/// 3 needs only guest 2 gone. Guest 1 leaves for 4, so 5, which comes after 4, may count on
/// that, but 3 may not: 5 must not take what 3 needs while guest 1 is there.
#[test]
fn nobody_counts_on_guests_that_leave_for_a_later_owner_than_the_one_they_would_delay() {
    let mut inn = Inn::new();
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 26, 0, 100)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 14, 0, 100)), [2]);
    assert_eq!(inn.submit(3, &[MAIN], small(MAIN, 1, 20, 0, 100)), []);
    assert_eq!(inn.sent_away(), [2]);
    assert_eq!(inn.submit(4, &[MAIN], small(MAIN, 1, 4, 0, 100)), []);
    assert_eq!(inn.sent_away(), [1]);
    assert_eq!(inn.submit(5, &[MAIN], small(MAIN, 1, 4, 0, 100)), []);
    assert_eq!(inn.sent_away(), []);
    assert_eq!(inn.end(2), [3], "3 does not wait for guest 1");
    assert_eq!(inn.end(1), [4, 5]);
}

/// The owner that got its place first also gets in first, although there is room for the later
/// one at once.
#[test]
fn a_later_owner_does_not_make_an_earlier_one_wait_longer() {
    let mut inn = Inn::new();
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 16, 0, 100)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 16, 0, 100)), [2]);
    assert_eq!(inn.submit(3, &[MAIN], small(MAIN, 1, 20, 0, 100)), []);
    assert_eq!(inn.sent_away(), [2]);
    assert_eq!(inn.submit(4, &[MAIN], small(MAIN, 1, 14, 0, 100)), []);
    assert_eq!(inn.sent_away(), [1]);
    assert_eq!(inn.end(2), [3], "3 only ever waited for guest 2");
    assert_eq!(inn.end(1), [4]);
}

/// There would be room for 6 beside 4 or beside 5, but not beside both.
#[test]
fn an_owner_leaves_room_for_all_who_are_ahead_of_it() {
    let mut inn = Inn::new();
    let mem = |part, gb| small(part, 1, gb, 0, 100);
    for (guest, gb) in [(1, 10), (2, 10), (3, 20)] {
        assert_eq!(inn.submit(guest, &[SPARE], mem(SPARE, gb)), [guest]);
    }
    for (owner, gb, leaves) in [(4, 20, 3), (5, 15, 2), (6, 5, 1)] {
        assert_eq!(inn.submit(owner, &[MAIN], mem(MAIN, gb)), []);
        assert_eq!(inn.sent_away(), [leaves]);
    }
    for (guest, owner) in [(3, 4), (2, 5), (1, 6)] {
        assert_eq!(inn.end(guest), [owner]);
    }
}

/// 3 counts on what is lent. That is over once 4 is there, so 3 goes first.
#[test]
fn nobody_ends_lending_before_those_ahead_of_them_are_there() {
    let mut inn = Inn::lending(60, 80);
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 1, 20, 100)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 40, 0, 100)), [2]);
    assert_eq!(
        inn.submit(3, &[LENDING], small(LENDING, 1, 10, 30, 100)),
        []
    );
    assert_eq!(inn.sent_away(), [2]);
    assert_eq!(inn.submit(4, &[MAIN], small(MAIN, 1, 1, 6, 100)), []);
    assert_eq!(inn.sent_away(), [1]);
    assert_eq!(inn.end(2), [3], "guest 1 is not in its way");
    assert_eq!(inn.end(1), [4]);
}

#[test]
fn more_guests_leave_if_less_is_lent_than_before() {
    let mut inn = Inn::lending(90, 50);
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 1, 20, 100)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 1, 30, 100)), [2]);
    let owner = small(LENDING, 1, 1, 6, 100);
    assert_eq!(inn.submit(3, &[LENDING], owner), []);
    assert_eq!(inn.sent_away(), [2]);
    assert_eq!(inn.lend(26), []);
    assert_eq!(inn.sent_away(), [], "that is enough for guest 1 and job 3");
    assert_eq!(inn.lend(25), []);
    assert_eq!(inn.sent_away(), [1], "at once, not when guest 2 has left");
    assert_eq!(inn.end(2), []);
    assert_eq!(inn.end(1), [3]);
}

/// The same, with less than two owners need that wait already, but enough for one.
#[test]
fn what_is_lent_has_to_do_for_all_who_wait() {
    let mut inn = Inn::lending(56, 80);
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 1, 20, 100)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 1, 30, 100)), [2]);
    assert_eq!(inn.submit(3, &[SPARE], small(SPARE, 1, 40, 0, 100)), [3]);
    for (owner, units) in [(4, 20), (5, 10)] {
        let owner_wish = small(LENDING, 1, 10, units, 100);
        assert_eq!(inn.submit(owner, &[LENDING], owner_wish), []);
    }
    assert_eq!(inn.sent_away(), [3], "both only lack memory");
    assert_eq!(inn.lend(70), []);
    assert_eq!(inn.sent_away(), [2]);
    assert_eq!(inn.end(3), [4]);
    assert_eq!(inn.end(2), [5]);
}

/// Guests can hold more of a GPU than nobody holds, because it is lent. An owner that does not
/// lend needs all of that back at once; one that wants nothing there does not care.
#[test]
fn guests_give_back_what_they_were_lent() {
    let owner = |gb, units| small(MAIN, 1, gb, units, 100);
    for (wish, leave) in [(owner(1, 6), vec![1, 2]), (owner(20, 0), vec![1])] {
        let mut inn = Inn::lending(90, 60);
        assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 30, 20, 100)), [1]);
        assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 1, 20, 100)), [2]);
        assert_eq!(inn.submit(3, &[MAIN], wish), []);
        assert_eq!(inn.sent_away(), leave);
    }
}

#[test]
fn guests_of_an_array_obey_its_limit() {
    let mut inn = Inn::new();
    let wish = small(SPARE, 1, 1, 0, 100);
    for id in 11..15 {
        let (res, limit, array) = (wish.resources(), Span(wish.limit), Some((JobId(10), 2)));
        (inn.s).enqueue(
            JobId(id),
            1,
            &[SPARE],
            &res,
            limit,
            false,
            array,
            Time(0),
            &gres,
            &node_name,
        );
    }
    assert_eq!(inn.run(), [11, 12]);
    assert_eq!(inn.end(11), [13]);
    inn.s.set_throttle(JobId(10), 3);
    assert_eq!(inn.run(), [14]);
}

#[test]
fn guests_that_are_leaving_anyway_make_room() {
    let mut inn = Inn::new();
    assert_eq!(inn.submit(1, &[SPARE], small(SPARE, 1, 20, 0, 100)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 20, 0, 100)), [2]);
    // Somebody cancelled the first one.
    inn.s.set_end(JobId(1), Time(0), Time(0) + INSTANT);
    let owner = small(MAIN, 1, 20, 0, 100);
    inn.queue(3, &[MAIN], owner);
    for has_its_place in [false, true] {
        assert_eq!(inn.s.is_arriving(JobId(3)), has_its_place);
        let told = inn.explain(3, MAIN, owner);
        assert_eq!((told.guest, told.after), (false, vec![JobId(1)]));
        assert_eq!(told.start, Some((Time(0) + INSTANT, vec![NodeIdx(0)])));
        assert_eq!(inn.run(), []);
    }
    assert_eq!(inn.sent_away(), []);
    assert_eq!(inn.end(1), [3]);
}

#[test]
fn a_waiting_guest_hears_what_would_help() {
    let mut inn = Inn::new();
    assert_eq!(inn.submit(1, &[MAIN], small(MAIN, 10, 20, 0, 1000)), [1]);
    assert_eq!(inn.submit(2, &[SPARE], small(SPARE, 1, 1, 0, 100)), [2]);
    assert_eq!(inn.submit(3, &[SPARE], small(SPARE, 7, 1, 0, 100)), []);
    let wish = small(SPARE, 8, 1, 0, 100);
    assert_eq!(inn.submit(4, &[SPARE], wish), []);
    let told = inn.explain(4, SPARE, wish);
    assert_eq!((told.guest, told.ahead, told.start), (true, 1, None));
    assert_eq!(told.changes, [Change::CpusPerTask(10)]);
    assert_eq!(told.after, []);
}
