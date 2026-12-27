use super::*;

fn words(line: &str) -> Vec<String> {
    line.split(' ').map(str::to_owned).collect()
}

#[test]
fn items_know_their_side_and_sign() {
    let read = items(&words("set qos+=a,b where name=Ql fairshare=-1 x"));
    let shown: Vec<_> = read
        .iter()
        .map(|i| (i.key.as_str(), i.op, i.value.as_str(), i.set))
        .collect();
    let expected = [
        ("qos", ListOp::Add, "a,b", true),
        ("name", ListOp::Set, "Ql", false),
        ("fairshare", ListOp::Set, "-1", false),
        ("", ListOp::Set, "x", false),
    ];
    assert_eq!(shown, expected);
}

#[test]
fn keys_may_be_cut_short_while_only_one_fits() {
    assert_eq!(key("acc"), Ok(Key::Accounts));
    assert_eq!(key("fairs"), Ok(Key::Shares));
    assert_eq!(key("maxtres"), Ok(Key::Tres(Amount::MaxTresPj)));
    assert_eq!(key("grpsub"), Ok(Key::Count(Count::GrpSubmit)));
    assert!(key("max").is_err());
    assert!(key("x").is_err());
}

#[test]
fn values_are_read_as_sacctmgr_reads_them() {
    let mut settings = Settings::default();
    let mut take = |line: &str| {
        for item in items(&words(line)) {
            setting(&mut settings, &item.key, &item).unwrap();
        }
    };
    take("maxwall=1-00:00:00 grpwall=0 maxjobs=-1 grptres=cpu=4,mem=2G,gres/GPU:A100=1");
    take("usagefactor=0.5 flags=denyonlimit,NoDecay preemptmode=suspend,gang share=parent");
    let counts = [(Count::MaxWall, Some(1440)), (Count::GrpWall, Some(0))];
    assert_eq!(settings.counts[..2], counts);
    assert_eq!(settings.counts[2], (Count::MaxJobs, None));
    let names: Vec<_> = settings.tres.iter().map(|t| (t.1.as_str(), t.3)).collect();
    let expected = [
        ("cpu", Some(4)),
        ("mem", Some(2048)),
        ("gres/gpu:A100", Some(1)),
    ];
    assert_eq!(names, expected);
    assert_eq!(settings.usage_factor, Some(Some(500_000)));
    let mask = QosFlags::DENY_ON_LIMIT.0 | QosFlags::NO_DECAY.0;
    assert_eq!(settings.flags, [(ListOp::Set, mask)]);
    let mode = settings.preempt_mode.unwrap().unwrap();
    assert!(mode.gang && mode.action == Preempted::Suspend);
    assert_eq!(settings.shares, Some(Some(Shares::Parent)));
}
