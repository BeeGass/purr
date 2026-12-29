use super::*;

fn read(line: &str, hook: Hook) -> Result<Answer, String> {
    Answer::read(line, hook)
}

#[test]
fn an_empty_answer_says_yes() {
    for hook in Hook::ALL {
        assert_eq!(read(" {} \n", hook), Ok(Answer::default()), "{hook:?}");
    }
}

#[test]
fn what_an_answer_says_is_read() {
    let line = r#"{"set":{"partition":"gpu","comment":null},"env":{"A":"1","B":null},
                   "message":"one\ntwo","refuse":"not so"}"#;
    let answer = read(line, Hook::Submit).unwrap();
    assert_eq!(answer.set[0], ("partition".to_owned(), "gpu".into()));
    assert_eq!(answer.set[1], ("comment".to_owned(), Value::Null));
    assert_eq!(
        answer.env,
        [
            ("A".to_owned(), Some("1".to_owned())),
            ("B".to_owned(), None)
        ]
    );
    assert_eq!(answer.lines().collect::<Vec<_>>(), ["one", "two"]);
    assert_eq!(answer.refuse.as_deref(), Some("not so"));
}

#[test]
fn a_field_that_a_hook_does_not_take_is_wrong() {
    let set = r#"{"set":{}}"#;
    let env = r#"{"env":{}}"#;
    let refuse = r#"{"refuse":"no"}"#;
    for (hook, takes_set, takes_env, takes_refuse) in [
        (Hook::Submit, true, true, true),
        (Hook::Modify, true, false, true),
        (Hook::CliDefaults, true, false, true),
        (Hook::CliSubmit, true, false, true),
        (Hook::CliSubmitted, false, false, false),
        (Hook::JobStart, false, true, true),
        (Hook::JobEnd, false, false, true),
        (Hook::StepStart, false, true, true),
        (Hook::StepEnd, false, false, true),
        (Hook::TaskStart, false, true, true),
    ] {
        assert_eq!(read(set, hook).is_ok(), takes_set, "set {hook:?}");
        assert_eq!(read(env, hook).is_ok(), takes_env, "env {hook:?}");
        assert_eq!(read(refuse, hook).is_ok(), takes_refuse, "refuse {hook:?}");
    }
}

#[test]
fn node_changes_cannot_rewrite_the_job_or_its_devices() {
    for hook in [Hook::JobStart, Hook::StepStart, Hook::TaskStart] {
        for name in [
            "SLURM_JOB_ID",
            "PURR_SCOPE",
            "CUDA_VISIBLE_DEVICES",
            "PMI_FD",
            "PMIX_RANK",
            "LD_PRELOAD",
            "BASH_ENV",
            "A B",
            "1bad",
        ] {
            let json = format!(r#"{{"env":{{"{name}":null}}}}"#);
            assert!(read(&json, hook).is_err(), "{hook:?}: {json}");
        }
        assert!(read(r#"{"env":{"SITE_POOL":"gpu","OLD":null}}"#, hook).is_ok());
    }
}

#[test]
fn what_cannot_be_meant_is_wrong() {
    for line in [
        "",
        "ok",
        "[]",
        r#""yes""#,
        r#"{"refues":"no"}"#,
        r#"{"purr":1}"#,
        r#"{"refuse":true}"#,
        r#"{"refuse":""}"#,
        r#"{"message":3}"#,
        r#"{"set":[]}"#,
        r#"{"env":[]}"#,
        r#"{"env":{"":"x"}}"#,
        r#"{"env":{"A=B":"x"}}"#,
        r#"{"env":{"A":1}}"#,
        "{\"env\":{\"A\":\"\\u0000\"}}",
        "{} {}",
    ] {
        assert!(read(line, Hook::Submit).is_err(), "{line:?}");
    }
    let long = format!(r#"{{"message":"{}"}}"#, "x".repeat(MESSAGE + 1));
    assert!(read(&long, Hook::Submit).unwrap_err().contains("longer"));
}
