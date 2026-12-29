//! Tests of what guests may do from one measurement to the next, on two made-up GPUs.

use super::*;
use purr_core::ids::JobId;

const GB: u64 = 1024;

const fn run(job: u32) -> Run {
    Run {
        job: JobId(job),
        attempt: 0,
    }
}

const OWNER: Run = run(1);
const GUEST: Run = run(2);
const OTHER: Run = run(3);

fn tenant(run: Run, guest: bool, units: &[(u16, u32)]) -> Tenant {
    Tenant {
        run,
        guest,
        leaving: false,
        came: i64::from(run.job.0),
        units: units.to_vec(),
    }
}

/// Two cards of 96 GB and as many units, and a clock.
struct Bench {
    cards: Cards,
    start: Instant,
    now: Instant,
    tenants: Vec<Tenant>,
}

impl Bench {
    fn new(tenants: Vec<Tenant>) -> Self {
        let start = Instant::now();
        Self {
            cards: Cards::new(vec![96, 96], &NodeParams::default()),
            start,
            now: start,
            tenants,
        }
    }

    /// A second passes with this much computing on the first card.
    fn second(&mut self, busy: &[(Option<Run>, u8)]) -> Vec<Act> {
        let uses = busy.iter().map(|(run, busy)| Use {
            card: 0,
            run: *run,
            step: None,
            used_mb: 0,
            busy: Some(*busy),
        });
        self.sample(0, uses.collect())
    }

    fn sample(&mut self, used_mb: u64, uses: Vec<Use>) -> Vec<Act> {
        let card = Card {
            mem_mb: 96 * GB,
            used_mb,
            by_process: true,
            ..Card::default()
        };
        let sample = Sample {
            cards: vec![Some(card); 2],
            uses,
        };
        self.now += Duration::from_secs(1);
        self.cards.step(self.now, Some(sample), &self.tenants)
    }

    /// Seconds until something is done while the owner computes this much.
    fn until(&mut self, busy: u8) -> (u64, Vec<Act>) {
        let from = self.now;
        loop {
            let acts = self.second(&[(Some(OWNER), busy)]);
            if !acts.is_empty() || self.now > self.start + Duration::from_secs(5000) {
                return ((self.now - from).as_secs(), acts);
            }
        }
    }
}

#[test]
fn a_guest_stops_while_an_owner_computes() {
    let mut b = Bench::new(vec![tenant(OWNER, false, &[(0, 50)])]);
    for _ in 0..80 {
        assert_eq!(b.second(&[(Some(OWNER), 0)]), []);
    }
    b.tenants.push(tenant(GUEST, true, &[(0, 40)]));
    assert_eq!(b.second(&[(Some(OWNER), 9), (Some(GUEST), 80)]), []);
    assert_eq!(b.until(21), (1, vec![Act::Freeze(GUEST)]));
    assert!(b.cards.is_frozen(GUEST));
    assert_eq!(b.second(&[(Some(OWNER), 100)]), []);
    assert_eq!(b.until(20), (10, vec![Act::Thaw(GUEST)]));
    assert!(!b.cards.is_frozen(GUEST));
}

#[test]
fn an_owner_gets_only_its_turn_among_several_processes() {
    let mut b = Bench::new(vec![tenant(OWNER, false, &[(0, 20)])]);
    b.until(0);
    let guests: Vec<Run> = (10..14).map(run).collect();
    b.tenants
        .extend(guests.iter().map(|g| tenant(*g, true, &[(0, 10)])));
    let mut idle: Vec<(Option<Run>, u8)> = guests.iter().map(|g| (Some(*g), 0)).collect();
    idle.push((Some(OWNER), 15));
    assert_eq!(b.second(&idle), [], "nobody is in its way");
    let mut busy: Vec<(Option<Run>, u8)> = guests.iter().map(|g| (Some(*g), 20)).collect();
    busy.push((Some(OWNER), 4));
    assert_eq!(b.second(&busy), [], "a little now and then");
    busy.pop();
    busy.push((Some(OWNER), 5));
    assert_eq!(
        b.second(&busy).len(),
        4,
        "a quarter of a fifth is all it wanted"
    );
}

#[test]
fn owners_that_keep_coming_back_get_longer_breaks() {
    let owner = tenant(OWNER, false, &[(0, 50)]);
    let mut b = Bench::new(vec![owner, tenant(GUEST, true, &[(0, 40)])]);
    assert_eq!(b.until(0).0, 1, "nobody knows yet what the owner does");
    assert_eq!(b.until(0), (10, vec![Act::Thaw(GUEST)]));
    for wait in [20, 40, 80, 160, 320, 600, 600] {
        assert_eq!(b.until(90), (1, vec![Act::Freeze(GUEST)]));
        assert_eq!(b.until(0), (wait, vec![Act::Thaw(GUEST)]));
    }
    for _ in 0..60 {
        assert_eq!(b.second(&[]), []);
    }
    b.until(90);
    assert_eq!(b.until(0).0, 10, "this time it was really gone");
}

#[test]
fn processes_of_no_job_count_as_owners() {
    let guests = [GUEST, OTHER].map(|run| tenant(run, true, &[(0, 40)]));
    let mut b = Bench::new(guests.to_vec());
    let all = |stranger| {
        [
            (Some(GUEST), 33),
            (Some(OTHER), 33),
            (None, stranger),
            (None, 0),
        ]
    };
    assert_eq!(b.second(&all(0)), [], "at once");
    assert_eq!(b.second(&all(33)), [], "it may be over in a moment");
    let both = [Act::Freeze(GUEST), Act::Freeze(OTHER)];
    assert_eq!(b.second(&all(33)), both);
    assert_eq!(b.second(&[(None, 100)]), []);
    let quiet = (1..100).find(|_| !b.second(&[]).is_empty());
    assert_eq!(quiet, Some(10), "what it did before does not count longer");
}

#[test]
fn a_desktop_does_not_stop_guests() {
    let guests = [GUEST, OTHER].map(|run| tenant(run, true, &[(0, 40)]));
    let mut b = Bench::new(guests.to_vec());
    for second in 0..600 {
        // Somebody reads and scrolls. This is what was measured beside two busy jobs.
        let busy = [0, 40, 1, 11, 11, 11, 0, 9, 9, 19, 2][second % 11];
        let all = [(Some(GUEST), 35), (Some(OTHER), 35), (None, busy)];
        assert_eq!(b.second(&all), []);
    }
    // An owner has been promised the card.
    let acts = b.second(&[(Some(GUEST), 35), (Some(OTHER), 35), (Some(OWNER), 7)]);
    assert_eq!(acts.len(), 2);
}

#[test]
fn one_who_computes_all_the_time_is_noticed_among_many() {
    for guests in 1..8 {
        let runs: Vec<Run> = (10..10 + guests).map(run).collect();
        let all = runs.iter().map(|r| tenant(*r, true, &[(0, 10)])).collect();
        let turn = (100 / (guests + 1)) as u8;
        let mut busy: Vec<(Option<Run>, u8)> = runs.iter().map(|r| (Some(*r), turn)).collect();
        busy.push((None, turn));
        let mut b = Bench::new(all);
        let noticed = (1..10).find(|_| !b.second(&busy).is_empty());
        assert!(noticed.is_some_and(|n| n <= 3), "{guests} {noticed:?}");
    }
}

#[test]
fn guests_never_stop_where_the_limit_is_the_whole_card() {
    let owner = tenant(OWNER, false, &[(0, 50)]);
    let mut b = Bench::new(vec![owner, tenant(GUEST, true, &[(0, 40)])]);
    let params = NodeParams {
        spare_below: 100,
        ..NodeParams::default()
    };
    b.cards.configure(&[96, 96], &params);
    for _ in 0..20 {
        assert_eq!(b.second(&[(Some(GUEST), 50), (Some(OWNER), 50)]), []);
    }
    b.cards.step(b.now, None, &b.tenants);
    assert!(!b.cards.is_frozen(GUEST));
}

#[test]
fn only_guests_on_the_card_are_stopped() {
    let one = tenant(GUEST, true, &[(1, 10)]);
    let both = tenant(OTHER, true, &[(0, 96), (1, 10)]);
    let mut b = Bench::new(vec![one, both]);
    assert_eq!(b.second(&[(Some(OWNER), 99)]), [Act::Freeze(OTHER)]);
    // A guest that is over is forgotten.
    b.tenants.pop();
    assert_eq!(b.second(&[]), []);
    assert!(!b.cards.is_frozen(OTHER));
}

#[test]
fn without_measurements_guests_wait_where_there_is_an_owner() {
    let tenants = vec![
        tenant(OWNER, false, &[(0, 1)]),
        tenant(GUEST, true, &[(0, 1)]),
        tenant(OTHER, true, &[(1, 1)]),
    ];
    let mut b = Bench::new(tenants);
    b.until(0);
    b.until(0);
    b.now += Duration::from_secs(1);
    let acts = b.cards.step(b.now, None, &b.tenants);
    assert_eq!(acts, [Act::Freeze(GUEST)]);
}

#[test]
fn the_last_guest_leaves_when_lent_memory_runs_out() {
    let owner = tenant(OWNER, false, &[(0, 90)]);
    let mut b = Bench::new(vec![
        owner,
        tenant(OTHER, true, &[(0, 20)]),
        tenant(GUEST, true, &[(0, 20)]),
    ]);
    b.tenants[2].came = 99;
    let use_of = |run, gb| Use {
        card: 0,
        run: Some(run),
        step: None,
        used_mb: gb * GB,
        busy: Some(0),
    };
    let uses = vec![use_of(OWNER, 62), use_of(OTHER, 20), use_of(GUEST, 12)];
    // The owner is new, so nobody computes yet. Whoever has to leave may do so at once.
    assert_eq!(b.sample(90 * GB, uses.clone()).len(), 2);
    let out = [Act::SendAway(GUEST), Act::Thaw(GUEST)];
    assert_eq!(b.sample(95 * GB, uses.clone()), out);
    for _ in 0..12 {
        b.sample(94 * GB, uses.clone());
    }
    assert_eq!(b.sample(94 * GB, uses.clone()), [], "2 GB are left");
    assert_eq!(b.sample(94 * GB + 1, uses.clone()), [Act::SendAway(GUEST)]);
    b.tenants[2].leaving = true;
    assert_eq!(
        b.sample(95 * GB, uses.clone()),
        [],
        "12 GB are on their way"
    );
    // The owner takes even that.
    let uses = vec![use_of(OWNER, 75), use_of(OTHER, 20), use_of(GUEST, 1)];
    assert_eq!(b.sample(96 * GB, uses.clone()), [Act::SendAway(OTHER)]);

    // Where no more was given out than there is, nobody has to leave.
    b.tenants = vec![
        tenant(OWNER, false, &[(0, 70)]),
        tenant(GUEST, true, &[(0, 26)]),
    ];
    assert_eq!(b.sample(96 * GB, uses), []);
}

#[test]
fn a_guest_that_has_to_leave_is_not_stopped() {
    let mut b = Bench::new(vec![tenant(GUEST, true, &[(0, 96)])]);
    assert_eq!(b.second(&[(Some(OWNER), 99)]), [Act::Freeze(GUEST)]);
    b.tenants[0].leaving = true;
    assert_eq!(b.second(&[(Some(OWNER), 99)]), [Act::Thaw(GUEST)]);
    assert_eq!(b.second(&[(Some(OWNER), 99)]), []);
}

#[test]
fn reports_come_regularly_and_at_once_when_something_changes() {
    let mut b = Bench::new(vec![tenant(GUEST, true, &[(0, 96)])]);
    b.second(&[(None, 10), (Some(GUEST), 80)]);
    let all = b.cards.report(b.now).unwrap();
    assert_eq!((all.len(), all[0].unwrap().owners), (2, 10));
    for busy in [2, 4, 6, 8] {
        b.second(&[(None, 0), (Some(GUEST), busy)]);
        assert_eq!(b.cards.report(b.now), None);
    }
    b.second(&[(Some(GUEST), 10)]);
    let state = b.cards.report(b.now).unwrap()[0].unwrap();
    assert_eq!((state.owners, state.guests, state.quiet), (0, 6, true));
    b.second(&[(Some(OWNER), 70)]);
    let state = b.cards.report(b.now).unwrap()[0].unwrap();
    assert_eq!((state.owners, state.quiet), (70, false));
    b.now += Duration::from_secs(5);
    b.cards.step(b.now, None, &b.tenants);
    assert_eq!(b.cards.report(b.now).unwrap(), [None, None]);
}
