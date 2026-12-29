use purr_core::spec::Stdio;

use super::*;

fn submission() -> Submission {
    Submission {
        spec: Box::new(JobSpec {
            name: "train".into(),
            partitions: vec!["a".into(), "b".into()],
            limit: Some(Span::from_mins(90)),
            res: purr_core::spec::Resources {
                min_nodes: 2,
                ntasks: Some(4),
                mem: Some(MemReq::PerCpu(100)),
                gres: vec![GresReq {
                    kind: "gpu".into(),
                    model: Some("a100".into()),
                    count: 2,
                    per: Per::Task,
                }],
                ..Default::default()
            },
            cwd: "/home/a".into(),
            stdio: Stdio {
                stdout: Some("slurm-%j.out".into()),
                ..Stdio::default()
            },
            labels: vec![("commit".into(), "1f".into())],
            ..JobSpec::default()
        }),
        script: Some(b"#!/bin/sh\n".to_vec()),
        env: b"HOME=/home/a\0PURR_OPT_SCRATCH=10G\0PURR_OPT_QUIET=\0partition=x\0".to_vec(),
    }
}

fn declared() -> Vec<PluginOption> {
    let option = |name: &str, value: Option<&str>| PluginOption {
        name: name.into(),
        value: value.map(str::to_owned),
        help: String::new(),
    };
    vec![
        option("scratch", Some("SIZE")),
        option("quiet", None),
        option("unused", None),
    ]
}

fn set(text: &str) -> Vec<(String, Value)> {
    Value::parse(text).unwrap().as_object().unwrap().to_vec()
}

#[test]
fn a_job_is_told_as_it_was_asked_for() {
    let s = submission();
    let job = describe(&s.spec, &s.env, &declared());
    let expected = r#"{"kind":"batch","name":"train","partition":"a,b","account":null,"qos":null,"comment":null,"time_limit_s":5400,"min_nodes":2,"max_nodes":null,"ntasks":4,"ntasks_per_node":null,"cpus_per_task":null,"mem_mib":null,"mem_per_cpu_mib":100,"mem_per_gpu_mib":null,"gres":[{"name":"gpu","type":"a100","count":2,"per":"task"}],"licenses":null,"switches":null,"exclusive":false,"constraint":null,"nodelist":[],"exclude":[],"reservation":null,"dependency":null,"array":null,"begin":null,"deadline":null,"hold":false,"nice":0,"requeue":null,"cwd":"/home/a","argv":[],"script_path":"","stdin":null,"stdout":"slurm-%j.out","stderr":null,"submit_line":"","submit_host":"","scope":null,"key":null,"labels":["commit=1f"],"options":{"scratch":"10G","quiet":true}}"#;
    assert_eq!(job.to_string(), expected);
    // Names that users choose are never keys.
    assert_eq!(
        environment(&s.env).to_string(),
        r#"["HOME=/home/a","PURR_OPT_SCRATCH=10G","PURR_OPT_QUIET=","partition=x"]"#
    );
}

#[test]
fn what_is_told_can_be_set_back() {
    let mut s = submission();
    let told = describe(&s.spec, &s.env, &declared());
    let back: Vec<(String, Value)> = told
        .as_object()
        .unwrap()
        .iter()
        .filter(|(name, _)| {
            ![
                "kind",
                "argv",
                "script_path",
                "submit_line",
                "submit_host",
                "scope",
                "key",
                "labels",
                "options",
            ]
            .contains(&name.as_str())
        })
        .cloned()
        .collect();
    let before = s.spec.clone();
    change(&mut s, &back).unwrap();
    assert_eq!(s.spec, before);
}

#[test]
fn a_plugin_changes_what_it_sets() {
    let mut s = submission();
    change(
        &mut s,
        &set(
            r#"{"partition":"gpu","account":"lab","qos":"small","time_limit_s":"unlimited","mem_mib":0,
                "gres":[{"name":"shard","count":8}],"constraint":"ssd&(a|b)","nodelist":"n[1-3]",
                "exclude":["m1"],"dependency":"afterok:5?after:6_1+2","array":"0-9:3,20%2",
                "begin":100,"deadline":300,"hold":true,"nice":-5,"requeue":false,"cwd":"/tmp","stdout":"",
                "comment":"c","name":"n","script":"echo","ntasks":null,"min_nodes":null}"#,
        ),
    )
    .unwrap();
    let spec = &s.spec;
    assert_eq!(spec.partitions, ["gpu"]);
    assert_eq!(spec.account.as_deref(), Some("lab"));
    assert_eq!(spec.qos.as_deref(), Some("small"));
    assert_eq!(spec.limit, Some(Span::UNLIMITED));
    assert_eq!(spec.res.mem, Some(MemReq::WholeNode));
    assert_eq!(spec.res.gres[0].kind, "shard");
    assert_eq!(spec.res.gres[0].per, Per::Node);
    assert_eq!(
        spec.res.constraint.as_ref().unwrap().to_string(),
        "ssd&(a|b)"
    );
    assert_eq!(spec.res.nodelist, ["n1", "n2", "n3"]);
    assert_eq!(spec.res.exclude, ["m1"]);
    assert_eq!(
        dependency_text(spec.dependency.as_ref().unwrap()),
        "afterok:5?after:6_1+2"
    );
    assert_eq!(array_text(spec.array.as_ref().unwrap()), "0-9:3,20%2");
    assert_eq!(spec.begin, Some(Time::from_secs(100)));
    assert_eq!(spec.deadline, Some(Time::from_secs(300)));
    assert!(spec.hold && spec.nice == -5 && spec.requeue == Some(false));
    assert_eq!(
        (spec.cwd.as_str(), spec.stdio.stdout.clone()),
        ("/tmp", None)
    );
    assert_eq!(spec.res.ntasks, None);
    assert_eq!(spec.res.min_nodes, 0);
    assert_eq!(s.script.as_deref(), Some(&b"echo"[..]));
    // A kind of memory that the job does not ask for can be unset without harm.
    let mut s = submission();
    change(&mut s, &set(r#"{"mem_mib":null}"#)).unwrap();
    assert_eq!(s.spec.res.mem, Some(MemReq::PerCpu(100)));
    change(
        &mut s,
        &set(r#"{"mem_per_cpu_mib":null,"mem_per_gpu_mib":7}"#),
    )
    .unwrap();
    assert_eq!(s.spec.res.mem, Some(MemReq::PerGpu(7)));
}

#[test]
fn a_change_that_cannot_be_is_refused() {
    for wrong in [
        r#"{"kind":"run"}"#,
        r#"{"scope":null}"#,
        r#"{"uid":0}"#,
        r#"{"partitions":["a"]}"#,
        r#"{"time_limit_s":-1}"#,
        r#"{"deadline":9223372036854775807}"#,
        r#"{"begin":-1}"#,
        r#"{"time_limit_s":"1h"}"#,
        r#"{"ntasks":0}"#,
        r#"{"ntasks":1.5}"#,
        r#"{"ntasks":99999999999}"#,
        r#"{"hold":"yes"}"#,
        r#"{"name":null}"#,
        r#"{"cwd":"tmp"}"#,
        r#"{"gres":[{"name":"gpu","per":"socket"}]}"#,
        r#"{"gres":[{"count":1}]}"#,
        r#"{"gres":"gpu:1"}"#,
        r#"{"nodelist":[1]}"#,
        r#"{"nodelist":"n["}"#,
        r#"{"constraint":"a&"}"#,
        r#"{"dependency":"afterok:x"}"#,
        r#"{"array":"x"}"#,
        r#"{"mem_mib":1,"mem_per_cpu_mib":1}"#,
    ] {
        let mut s = submission();
        assert!(change(&mut s, &set(wrong)).is_err(), "{wrong}");
    }
    let mut s = submission();
    s.spec.kind = JobKind::Run;
    assert!(change(&mut s, &set(r#"{"script":"x"}"#)).is_err());
}

#[test]
fn an_environment_is_changed_variable_by_variable() {
    let mut env = b"A=1\0B=2\0C=3\0".to_vec();
    let changes = [
        ("B".to_owned(), None),
        ("A".to_owned(), Some("x=y".to_owned())),
        ("D".to_owned(), Some(String::new())),
    ];
    change_environment(&mut env, &changes);
    assert_eq!(env, b"C=3\0A=x=y\0D=\0");
}

#[test]
fn a_plugin_names_the_account_and_qos_but_cannot_assign_an_association() {
    let mut list = vec![JobChange::Account {
        name: "old".into(),
        assoc: 12,
    }];
    let set_both = r#"{"account":"lab","qos":"small"}"#;
    rechange(&mut list, &set(set_both)).unwrap();
    assert_eq!(changes(&list).to_string(), set_both);
    assert!(matches!(list[0], JobChange::Account { assoc: 0, .. }));
    assert!(rechange(&mut list, &set(r#"{"assoc":42}"#)).is_err());
    assert!(change(&mut submission(), &set(r#"{"assoc":42}"#)).is_err());
}

#[test]
fn the_changes_of_scontrol_can_be_rewritten() {
    let list = vec![
        JobChange::Limit(Span::from_secs(60)),
        JobChange::Comment(None),
        JobChange::Partitions(vec!["a".into()]),
    ];
    assert_eq!(
        changes(&list).to_string(),
        r#"{"time_limit_s":60,"comment":"","partition":"a"}"#
    );
    let mut list = list;
    rechange(
        &mut list,
        &set(r#"{"time_limit_s":30,"comment":null,"name":"x","nice":null}"#),
    )
    .unwrap();
    assert_eq!(
        list,
        [
            JobChange::Limit(Span::from_secs(30)),
            JobChange::Partitions(vec!["a".into()]),
            JobChange::Name("x".into()),
        ]
    );
    for wrong in [r#"{"uid":1}"#, r#"{"uid":null}"#, r#"{"priority":-1}"#] {
        assert!(rechange(&mut list, &set(wrong)).is_err(), "{wrong}");
    }
}
