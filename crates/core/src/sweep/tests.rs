use super::*;

#[test]
fn ten_thousand_tasks_conserve_work_through_expiry_and_snapshot_roundtrips() {
    use crate::spec::TaskRange;
    let plan = Plan {
        array: ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last: 9999,
                step: 1,
            }],
            max_running: Some(8),
        },
        lease: Span(1000),
        attempts: 2,
        command: [25; 32],
    };
    let mut queue = Queue::new(plan).unwrap();
    let mut serials = [0; 8];
    let mut seen = std::collections::BTreeSet::new();
    let mut now = Time(0);
    while !queue.status().done() {
        let mut sent = Vec::new();
        for (n, seq) in serials.iter_mut().enumerate() {
            let answer = queue
                .pull(now, [n as u8 + 1; 16], *seq + 1, [25; 32])
                .unwrap();
            if let Answer::Granted(ticket, _) = answer {
                queue.apply(&Change::Granted(ticket), now).unwrap();
                *seq += 1;
                sent.push(ticket);
            }
        }
        assert_ne!(sent, []);
        for ticket in sent.into_iter().rev() {
            if ticket.task.is_multiple_of(17) && ticket.generation == 1 {
                continue;
            }
            queue.apply(&Change::Completed(ticket, 0), now).unwrap();
            assert!(seen.insert(ticket.task));
        }
        now = now + Span(1000);
        while let Some(ticket) = queue.expired(now) {
            queue.apply(&Change::Expired(ticket), now).unwrap();
        }
        let s = queue.status();
        assert_eq!(s.active + s.ready + s.succeeded, 10000);
        if s.issued.is_multiple_of(1000) {
            let snapshot = postcard::to_stdvec(&queue).unwrap();
            queue = postcard::from_bytes(&snapshot).unwrap();
        }
    }
    assert_eq!(seen.len(), 10000);
    assert_eq!(queue.status().expired, 589);
}

#[test]
fn malformed_or_oversized_plans_fail_before_opening() {
    use crate::spec::TaskRange;
    let mut plan = Plan {
        array: ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last: u32::MAX,
                step: 1,
            }],
            max_running: None,
        },
        lease: Span(1000),
        attempts: 2,
        command: [25; 32],
    };
    assert!(plan.tasks().is_err());
    plan.array.ranges[0].last = 10;
    plan.array.ranges[0].step = 0;
    assert!(plan.tasks().is_err());
    plan.array.ranges[0].step = 1;
    plan.array.max_running = Some(0);
    assert!(plan.tasks().is_err());
    plan.array.max_running = None;
    plan.attempts = 0;
    assert!(plan.tasks().is_err());
    plan.attempts = 1;
    plan.lease = Span(999);
    assert!(plan.tasks().is_err());
    plan.lease = Span::UNLIMITED;
    assert!(plan.tasks().is_err());
}

#[test]
fn only_a_live_exact_ticket_can_add_a_receipt() {
    use crate::spec::TaskRange;
    let array = ArraySpec {
        ranges: vec![TaskRange {
            first: 7,
            last: 7,
            step: 1,
        }],
        max_running: None,
    };
    let plan = Plan {
        array,
        lease: Span(1000),
        attempts: 3,
        command: [7; 32],
    };
    let mut queue = Queue::new(plan).unwrap();
    let a = Ticket {
        worker: [1; 16],
        sequence: 1,
        task: 7,
        generation: 1,
    };
    queue.apply(&Change::Granted(a), Time(0)).unwrap();
    assert_eq!(
        queue.completion(a, 0, Time(999)).unwrap(),
        (Answer::Accepted, true)
    );
    assert_eq!(
        queue.completion(a, 0, Time(1000)).unwrap(),
        (Answer::Stale, false)
    );
    queue.apply(&Change::Expired(a), Time(1000)).unwrap();
    let b = Ticket {
        worker: [2; 16],
        generation: 2,
        ..a
    };
    queue.apply(&Change::Granted(b), Time(1000)).unwrap();
    assert_eq!(
        queue.completion(a, 0, Time(1001)).unwrap(),
        (Answer::Stale, false)
    );
    queue.apply(&Change::Completed(b, 0), Time(1001)).unwrap();
    assert!(queue.status.done());
    assert_eq!(
        queue.completion(b, 0, Time(9999)).unwrap(),
        (Answer::Accepted, false)
    );
    assert!(queue.completion(b, 2, Time(9999)).is_err());
}
