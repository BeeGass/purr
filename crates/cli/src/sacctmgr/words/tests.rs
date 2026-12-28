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
fn duration_settings_preserve_zero_and_binary_multipliers() {
    let read = |line: &str| {
        let mut settings = Settings::default();
        for item in items(&words(line)) {
            setting(&mut settings, &item.key, &item)?;
        }
        Ok::<_, String>(settings)
    };
    let settings = read(
        "GraceTime=1.5m MaxWall=0s GrpCPUMins=1h30m GrpTRESMins=gres/gpu=.5h,cpu=1M,mem=1.5GiB",
    )
    .unwrap();
    assert_eq!(settings.grace_secs, Some(Some(90)));
    assert_eq!(settings.counts, [(Count::MaxWall, Some(0))]);
    let values: Vec<_> = settings.tres.iter().map(|t| t.3.unwrap()).collect();
    assert_eq!(values, [90, 30, 1 << 20, 1536]);
    assert_eq!(read("GrpCPUMins=2m").unwrap().tres[0].3, Some(2));
    assert_eq!(read("GrpCPUMins=.5m").unwrap().tres[0].3, Some(1));
    assert_eq!(read("GraceTime=-1").unwrap().grace_secs, Some(None));
    assert!(read("GraceTime=4294967296s").is_err());
    assert!(read("GrpTRES=cpu=2h").is_err());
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

#[test]
fn resource_and_reservation_prefixes_are_disambiguated() {
    assert_eq!(subject("res"), None);
    assert_eq!(subject("reso"), Some(Subject::Resource));
    assert_eq!(subject("resource"), Some(Subject::Resource));
    assert_eq!(subject("resources"), Some(Subject::Resource));
    assert_eq!(subject("rese"), Some(Subject::Other("reservation")));
    assert_eq!(subject("reservation"), Some(Subject::Other("reservation")));
    assert_eq!(subject("reservations"), Some(Subject::Other("reservation")));
}

#[test]
fn resource_keys_and_settings_parse_and_validate() {
    assert_eq!(key("server"), Ok(Key::Server));
    assert_eq!(key("servertype"), Ok(Key::ServerType));
    assert_eq!(key("count"), Ok(Key::ResourceCount));
    assert_eq!(key("percentallowed"), Ok(Key::Allowed));
    assert_eq!(key("allowed"), Ok(Key::Allowed));
    assert_eq!(key("type"), Ok(Key::Type));
    assert!(key("ser").is_err());

    let read = |line: &str| {
        let mut settings = Settings::default();
        for item in items(&words(line)) {
            setting(&mut settings, &item.key, &item)?;
        }
        Ok::<_, String>(settings)
    };
    let s = read("server=LIC1 servertype=FlexLM count=10 percentallowed=50 type=license").unwrap();
    assert_eq!(s.server.as_deref(), Some("lic1"));
    assert_eq!(s.server_type.as_deref(), Some("flexlm"));
    assert_eq!(s.count, Some(Some(10)));
    assert_eq!(s.allowed, Some(Some(50)));
    assert_eq!(s.resource_type, Some(ResourceType::License));

    let alias = read("allowed=25 count=-1").unwrap();
    assert_eq!(alias.allowed, Some(Some(25)));
    assert_eq!(alias.count, Some(None));
    assert_eq!(read("allowed=-1").unwrap().allowed, Some(None));
    assert!(read("allowed=101").is_err());
    assert!(read("type=unknown").is_err());
}
