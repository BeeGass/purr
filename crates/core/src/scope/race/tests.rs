use super::*;
use crate::event::Event;
use crate::format;
use crate::msg::Request;
use crate::scope::Limits;
use crate::time::Time;

fn rule(word: &str) -> Race {
    Race::FirstMatch(vec![Condition::parse(word).unwrap()])
}

#[test]
fn old_scope_requests_and_log_events_keep_their_bytes() {
    // v1 and v2 had six optional limits, a boolean and the partitions.
    // Use fixed payloads including a field after the flag and, for events, the
    // opening time after the limits. The reader must consume exactly the record.
    for version in [1, 2] {
        for flag in [0, 1] {
            let limits = Box::new(Limits {
                jobs: Some(5),
                race: Race::from(flag != 0),
                partitions: vec!["p".into()],
                ..Limits::default()
            });
            let request = Request::OpenScope {
                path: "r".into(),
                limits: limits.clone(),
            };
            let event = Event::ScopeOpened {
                uid: 42,
                path: "r".into(),
                limits,
                at: Time(1),
            };
            let wire = [13, 1, b'r', 0, 0, 1, 5, 0, 0, 0, flag, 1, 1, b'p'];
            let log = [17, 42, 1, b'r', 0, 0, 1, 5, 0, 0, 0, flag, 1, 1, b'p', 2];
            assert_eq!(postcard::to_stdvec(&request).unwrap(), wire);
            assert_eq!(postcard::to_stdvec(&event).unwrap(), log);
            for reading in [version, format::VERSION] {
                format::read_as(reading, || {
                    let (received, rest) = postcard::take_from_bytes::<Request>(&wire).unwrap();
                    assert_eq!((received, rest), (request.clone(), &[][..]));
                    let (restored, rest) = postcard::take_from_bytes::<Event>(&log).unwrap();
                    assert_eq!((restored, rest), (event.clone(), &[][..]));
                });
            }
        }
    }
}

#[test]
fn a_new_rule_round_trips_but_is_never_a_legacy_boolean() {
    let limits = Limits {
        race: rule("loss.lt.0.125"),
        partitions: vec!["a".into(), "b".into()],
        ..Limits::default()
    };
    let data = postcard::to_stdvec(&limits).unwrap();
    assert_eq!(postcard::from_bytes::<Limits>(&data).unwrap(), limits);
    for version in [1, 2] {
        assert!(format::read_as(version, || postcard::from_bytes::<Limits>(&data)).is_err());
    }
}

#[test]
fn a_numeric_race_needs_a_number_even_for_inequality() {
    for op in ["gt", "ge", "lt", "le", "eq", "ne"] {
        let wanted = rule(&format!("score.{op}.10"));
        assert_eq!(wanted.check(), Ok(()));
        assert!(!wanted.accepts(&[]));
        for value in ["", "   ", "unknown", "NaN", "inf", "-inf", "1e9000"] {
            assert!(
                !wanted.accepts(&[("outcome.score".into(), value.into())]),
                "{op} {value}"
            );
        }
    }
    let word = rule("stage.ne.failed");
    assert!(word.accepts(&[("outcome.stage".into(), "complete".into())]));
    assert!(!word.accepts(&[]));
    assert!(rule("score.eq.1e-1").accepts(&[("outcome.score".into(), "0.10".into())]));
}

#[test]
fn even_a_direct_client_must_supply_valid_bounded_conditions() {
    for word in [
        "loss.lt.fast",
        "loss.gt.NaN",
        "loss.ne.inf",
        "a.eq.x:y",
        "a.eq. ",
        "a.eq.x\n",
    ] {
        assert!(rule(word).check().is_err(), "{word}");
    }
    let c = Condition::parse("ok.eq.yes").unwrap();
    for count in [0, outcome::MOST + 1] {
        assert!(Race::FirstMatch(vec![c.clone(); count]).check().is_err());
    }
    let mut invalid = c;
    invalid.key = "a.ge.b".into();
    assert!(Race::FirstMatch(vec![invalid]).check().is_err());
}
