use purr_core::reserve::Period;

use super::*;
use crate::facts::fixture::NOW;
use crate::nodes::fixture::cluster;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn at(secs: i64) -> Time {
    Time::from_secs(NOW + secs)
}

/// The request the words of a line make, about `current` if that is being changed.
fn request(line: &str, current: Option<&Reservation>) -> Result<ReserveSpec, String> {
    let view = cluster();
    let asked = read(&words(line), view.now)?;
    spec(asked, current, &view)
}

fn course() -> Reservation {
    Reservation {
        name: "course".into(),
        period: Period {
            from: at(3600),
            until: at(3600 + 3 * 3600),
            every: None,
        },
        nodes: vec!["n1".into(), "n2".into()],
        uids: vec![0],
        gids: Vec::new(),
        maintenance: false,
        licenses: Vec::new(),
    }
}

#[test]
fn reservation_patterns_are_opt_in_and_partition_local() {
    let view = cluster();
    let resolve = |terms: &str, glob: bool| {
        let line = format!("reservation=class start=now duration=1.5h users=root {terms}");
        super::request(&words(&line), false, &view, glob)
    };
    assert!(resolve("nodes=n*", false).is_err());
    assert!(resolve("nodes=n*,missing?", true).is_err());
    assert!(resolve("nodes=ALL,n*", true).is_err());
    assert!(resolve("partition=* nodes=n*", true).is_err());
    let spec = resolve("partition=d?bug nodes=n*", true).unwrap();
    assert_eq!(spec.nodes.unwrap(), ["n2"]);
    let spec = resolve("nodes=n[1,2],n?", true).unwrap();
    assert_eq!(spec.nodes.unwrap(), ["n1", "n2"]);
}

#[test]
fn a_new_reservation_is_what_its_words_say() {
    let line = "reservationname=course starttime=now+1hour duration=3:00:00 users=root nodes=n[1-2] \
                flags=maint,daily";
    let spec = request(line, None).unwrap();
    assert_eq!(spec.name.as_deref(), Some("course"));
    assert!(!spec.update);
    assert_eq!(spec.start, Some(at(3600)));
    assert_eq!(spec.duration, Some(Span::from_mins(180)));
    assert_eq!(spec.uids, Some(vec![0]));
    assert_eq!(spec.gids, None);
    assert_eq!(spec.nodes, Some(vec!["n1".into(), "n2".into()]));
    assert_eq!(spec.maintenance, Some(true));
    assert_eq!(spec.every, Some(Some(Span::from_mins(24 * 60))));
    assert_eq!(complete(&spec, false), Ok(()));
    // The example in the operations guide: some nodes of a partition, for maintenance.
    let line = "Users=root NodeCnt=2 PartitionName=main StartTime=now Duration=60 Flags=MAINT";
    let example = request(line, None).unwrap();
    assert_eq!((example.count, example.nodes.as_ref()), (Some(2), None));
    assert_eq!(complete(&example, false), Ok(()));
    // Keys may be shortened, and `ALL` means the nodes of the partition if one is named.
    let spec = request(
        "res=a start=now dur=10 user=root,1000 nodes=all partition=debug",
        None,
    );
    let spec = spec.unwrap();
    assert_eq!(spec.nodes, Some(vec!["n2".into()]));
    assert_eq!(spec.uids, Some(vec![0, 1000]));
    // A partition alone means all of it, and a count may be in thousands.
    let spec = request("partitionname=main users=root", None).unwrap();
    assert_eq!(spec.nodes, Some(vec!["n1".into(), "n2".into()]));
    let spec = request("nodecnt=2k users=root duration=UNLIMITED", None).unwrap();
    assert_eq!((spec.count, spec.nodes), (Some(2048), None));
    assert_eq!(spec.duration, Some(Span::from_mins(365 * 24 * 60)));
}

#[test]
fn a_change_adds_and_takes_away() {
    let mut old = course();
    old.period.every = Some(Span::from_mins(7 * 24 * 60));
    let spec = request("users+=1000 nodes-=n1 flags=-weekly,overlap", Some(&old)).unwrap();
    assert!(spec.update);
    assert_eq!(spec.uids, Some(vec![0, 1000]));
    assert_eq!(spec.nodes, Some(vec!["n2".into()]));
    assert_eq!(spec.every, Some(None));
    assert!(spec.overlap);
    // What is not named stays as it is.
    let spec = request("duration=30 flags-=daily", Some(&old)).unwrap();
    assert_eq!((spec.uids, spec.nodes, spec.every), (None, None, None));
    // Users and groups cannot both be named, unless the change takes the users away.
    let spec = request("groups=0", Some(&old)).unwrap();
    assert!(both(&spec, Some(&old)));
    let spec = request("users= groups=0", Some(&old)).unwrap();
    assert!(!both(&spec, Some(&old)));
}

#[test]
fn what_cannot_be_done_is_refused_by_name() {
    for (line, said) in [
        ("accounts=physics", "Accounts is not supported by purr"),
        ("corecnt=4", "CoreCnt is not supported by purr"),
        ("tres=cpu=4", "TRES is not supported by purr"),
        ("users=-root", "Users=-name is not supported by purr"),
        ("skip", "Skip is not supported by purr"),
        (
            "nodes=+n1",
            "Nodes=+name and -name are not supported by purr, use Nodes+= and Nodes-=",
        ),
        ("flags=magnetic", "Flags=MAGNETIC is not supported by purr"),
        (
            "flags=purge_comp=10",
            "Flags=PURGE_COMP=10 is not supported by purr",
        ),
        ("flags=nope", "Error parsing flags NOPE"),
        (
            "flags=daily,weekly",
            "Reservation has multiple reoccurring flags",
        ),
        ("bogus=1", "Unknown parameter bogus=1"),
        ("bogus", "Unknown parameter bogus"),
        ("starttime+=now", "Unknown parameter starttime+=now"),
        ("nodecnt=0", "Invalid node count 0"),
        ("users=no-such-user-here", "Invalid user: no-such-user-here"),
    ] {
        assert_eq!(
            request(line, None).map(|_| ()),
            Err(said.to_owned()),
            "{line}"
        );
    }
    let missing = |line: &str| complete(&request(line, None).unwrap(), false).unwrap_err();
    assert_eq!(missing("users=root"), "A start time must be given");
    assert_eq!(
        missing("start=now"),
        "An end time or duration must be given"
    );
    assert_eq!(
        missing("start=now duration=10 users=root"),
        "CoreCnt, Nodes, NodeCnt, TRES or Watts must be specified"
    );
    let licensed = "start=now duration=10 users=root licenses=a:2,b";
    assert_eq!(
        missing(licensed),
        "A reservation of licenses alone needs Flags=LICENSE_ONLY"
    );
    let spec = request(licensed, None).unwrap();
    assert_eq!(spec.licenses, Some(vec![("a".into(), 2), ("b".into(), 1)]));
    assert_eq!(complete(&spec, true), Ok(()));
    assert_eq!(
        missing("start=now duration=10 nodes=n1"),
        "Either Users/Groups, AllowedPartitions, QOS and/or Accounts must be specified"
    );
}

#[test]
fn a_record_reads_as_slurm_writes_it() {
    let view = cluster();
    let start = text::timestamp(at(3600));
    let end = text::timestamp(at(3600 + 3 * 3600));
    let expected = [
        format!("ReservationName=course StartTime={start} EndTime={end} Duration=03:00:00"),
        "Nodes=n[1-2] NodeCnt=2 CoreCnt=16 Features=(null) PartitionName=(null) Flags=".into(),
        "TRES=cpu=32".into(),
        "AllowedPartitions=(null) QOS=(null)".into(),
        "Users=root Groups=(null) Accounts=(null) Licenses=(null) State=INACTIVE \
         BurstBuffer=(null)"
            .into(),
        "MaxStartDelay=(null)".into(),
    ];
    assert_eq!(record(&course(), &view), expected);
    // One that is on, repeats and is for maintenance.
    let mut on = course();
    on.period = Period {
        from: at(-60),
        until: at(3540),
        every: Some(Span::from_mins(60)),
    };
    on.maintenance = true;
    let lines = record(&on, &view);
    assert!(lines[1].ends_with(" Flags=MAINT,HOURLY"), "{}", lines[1]);
    assert!(lines[4].contains(" State=ACTIVE "), "{}", lines[4]);
}

#[test]
fn json_has_the_members_slurm_has() {
    let view = cluster();
    let text = Json::shaped(true, |j| json(j, &course(), &view));
    for part in [
        "\"name\":\"course\"",
        "\"node_list\":\"n[1-2]\"",
        "\"node_count\":2",
        "\"core_count\":16",
        "\"tres\":\"cpu=32\"",
        "\"users\":\"root\"",
        "\"groups\":\"\"",
        &format!(
            "\"start_time\":{{\"set\":true,\"infinite\":false,\"number\":{}}}",
            NOW + 3600
        ),
    ] {
        assert!(text.contains(part), "{part} in {text}");
    }
}

#[test]
fn a_program_reads_one_object() {
    let view = cluster();
    let text = Json::compact(|j| agent::reservation(j, &course(), &view));
    let expected = format!(
        "{{\"schema\":\"purr/1\",\"reservation\":\"course\",\"state\":\"INACTIVE\",\
         \"start\":{},\"end\":{},\"nodes\":\"n[1-2]\",\"users\":[\"root\"]}}\n",
        NOW + 3600,
        NOW + 3600 + 3 * 3600,
    );
    assert_eq!(text, expected);
}
