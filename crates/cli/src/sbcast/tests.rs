use super::*;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn in_job(name: &str) -> Option<String> {
    (name == "SLURM_JOB_ID").then(|| "7".to_owned())
}

#[test]
fn options_and_variables_say_how_to_send() {
    let options = parse(words("-f --send-libs -s 64k a b"), in_job).unwrap();
    assert_eq!((options.job, options.block), (JobId(7), 64 << 10));
    assert!(options.force && options.libraries && !options.preserve);
    assert_eq!(options.exclude, send::EXCLUDE);
    let env = |name: &str| match name {
        "SBCAST_FORCE" => Some(String::new()),
        "SBCAST_SEND_LIBS" => Some("no".into()),
        "SBCAST_TIMEOUT" => Some("5".into()),
        _ => None,
    };
    let options = parse(words("-j 9.1 --exclude=NONE a b"), env).unwrap();
    assert_eq!(
        (options.job, options.patience),
        (JobId(9), Duration::from_secs(5))
    );
    assert!(options.force && !options.libraries);
    assert_eq!(options.exclude, "NONE");
    let nodes = parse(words("-w n[1-3] -p a b"), in_job).unwrap().nodes;
    assert_eq!(nodes, Some(vec!["n1".into(), "n2".into(), "n3".into()]));
}

#[test]
fn what_is_missing_is_said_as_slurm_says_it() {
    let refused = |line: &str, var: fn(&str) -> Option<String>| match parse(words(line), var) {
        Err(Stop::Fail(why)) => why,
        other => panic!("{line}: {other:?}"),
    };
    let none = |_: &str| None;
    assert_eq!(
        refused("", none),
        "Need two file names, have 0 names\nTry \"sbcast --help\" for more information\n"
    );
    assert!(refused("a b", none).starts_with("sbcast: error: Need a job id"));
    for line in [
        "-j x a b",
        "-s 1g a b",
        "-t 0 a b",
        "-Z a b",
        "--send-libs=maybe a b",
    ] {
        assert!(
            refused(line, in_job).starts_with("sbcast: error:"),
            "{line}"
        );
    }
    assert_eq!(size("1M"), Some(1 << 20));
    assert_eq!(size("0.5MiB"), Some(512 << 10));
    assert_eq!(size("0.0005GiB"), Some(536_871));
    assert!(parse(words("--force -w n* a b"), in_job).is_err());
    assert!(parse(words("--glob --force -w n* a b"), in_job).is_ok());
    assert!(parse(words("-w n1,,n2 a b"), in_job).is_err());
    assert_eq!(
        parse(words("-t 1m30s a b"), in_job).unwrap().patience,
        Duration::from_secs(90)
    );
    assert_eq!(size("k"), None);
}

#[test]
fn compress_treewidth_and_bcast_exclude_options_are_parsed() {
    let plain = parse(words("a b"), in_job).unwrap();
    assert!(!plain.compress);
    assert_eq!(
        plain.treewidth,
        Treewidth::Width(bcast_tree::DEFAULT_TREEWIDTH)
    );

    assert!(parse(words("-C a b"), in_job).unwrap().compress);
    assert!(parse(words("--compress a b"), in_job).unwrap().compress);
    assert!(parse(words("--compress=lz4 a b"), in_job).unwrap().compress);
    assert!(
        !parse(words("--compress=none a b"), in_job)
            .unwrap()
            .compress
    );
    assert!(parse(words("--compress=bogus a b"), in_job).is_err());

    assert_eq!(
        parse(words("--treewidth=2 a b"), in_job).unwrap().treewidth,
        Treewidth::Width(2)
    );
    assert_eq!(
        parse(words("-F 4 a b"), in_job).unwrap().treewidth,
        Treewidth::Width(4)
    );
    assert_eq!(
        parse(words("--treewidth=off a b"), in_job)
            .unwrap()
            .treewidth,
        Treewidth::Off
    );
    assert!(parse(words("--treewidth=0 a b"), in_job).is_err());
    assert!(parse(words("--treewidth=abc a b"), in_job).is_err());

    let env = |name: &str| match name {
        "SLURM_JOB_ID" => Some("12".into()),
        "SLURM_COMPRESS" => Some("lz4".into()),
        "SLURM_TREEWIDTH" => Some("3".into()),
        "SLURM_BCAST_EXCLUDE" => Some("/opt/skip".into()),
        _ => None,
    };
    let from_env = parse(words("a b"), env).unwrap();
    assert!(from_env.compress);
    assert_eq!(from_env.treewidth, Treewidth::Width(3));
    assert_eq!(from_env.exclude, "/opt/skip");
}
