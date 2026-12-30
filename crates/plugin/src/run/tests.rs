use super::*;

fn ask(script: &str, timeout: Duration) -> Result<Answer, Failure> {
    let command = ["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()];
    let launch = Launch {
        command: &command,
        env: None,
        dir: None,
        group: true,
    };
    once(&launch, r#"{"purr":1}"#, Hook::Submit, 1000, timeout)
}

fn quickly(script: &str) -> Result<Answer, Failure> {
    ask(script, Duration::from_secs(20))
}

#[test]
fn a_program_is_asked_on_its_input_and_answers_on_its_output() {
    let answer = quickly(r#"read -r q; case $q in *'"purr":1'*) echo '{"refuse":"no"}';; esac"#);
    assert_eq!(answer.unwrap().refuse.as_deref(), Some("no"));
    // Blank lines around the answer are nothing.
    assert_eq!(quickly("echo; echo ' {} '; echo"), Ok(Answer::default()));
    // A program that reads until the end of its input gets there.
    let answer = quickly("while read -r q; do echo '{}'; done");
    assert_eq!(answer, Ok(Answer::default()));
}

#[test]
fn a_program_that_answers_nothing_of_use_has_failed() {
    assert!(matches!(quickly("echo '{}'; exit 3"), Err(Failure::Ended(how)) if how.contains('3')));
    assert!(matches!(quickly("kill -9 $$"), Err(Failure::Ended(_))));
    for script in [
        "true",
        "echo yes",
        r#"echo '{"refues":1}'"#,
        "printf '{}\\n{}\\n'",
        "head -c 2000 /dev/zero",
        "printf '\\377\\n'",
    ] {
        assert!(
            matches!(quickly(script), Err(Failure::Rubbish(_))),
            "{script}"
        );
    }
    let none = ["/nonexistent".to_owned()];
    let launch = Launch {
        command: &none,
        env: None,
        dir: None,
        group: false,
    };
    let answer = once(&launch, "{}", Hook::Submit, 10, Duration::from_secs(1));
    assert!(matches!(answer, Err(Failure::NotRun(_))), "{answer:?}");
}

#[test]
fn what_takes_too_long_is_killed_with_what_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let pid = dir.path().join("pid");
    let script = format!("sleep 60 & echo $! > {}; wait", pid.display());
    let started = Instant::now();
    let answer = ask(&script, Duration::from_millis(200));
    assert_eq!(answer, Err(Failure::Late(Duration::from_millis(200))));
    assert!(started.elapsed() < Duration::from_secs(10));
    let pid: u32 = std::fs::read_to_string(pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let gone = || {
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
            stat.map_or(true, |s| s.contains(") Z "))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let raw = i32::try_from(pid).unwrap();
            let target = rustix::process::Pid::from_raw(raw).unwrap();
            rustix::process::test_kill_process(target).is_err()
        }
    };
    let until = Instant::now() + Duration::from_secs(10);
    while !gone() {
        assert!(Instant::now() < until, "the sleep was not killed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn what_it_leaves_behind_does_not_hold_up_the_answer() {
    let started = Instant::now();
    assert_eq!(quickly("sleep 3 & echo '{}'"), Ok(Answer::default()));
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn the_environment_and_the_directory_are_what_is_said() {
    let command = [
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        r#"printf '{"message":"%s %s %s"}\n' "$A" "$HOME" "$PWD""#.to_owned(),
    ];
    let env = [("A".into(), "one".into())];
    let launch = Launch {
        command: &command,
        env: Some(&env),
        dir: Some(Path::new("/")),
        group: false,
    };
    let answer = once(&launch, "{}", Hook::Submit, 100, Duration::from_secs(20)).unwrap();
    assert_eq!(answer.message.as_deref(), Some("one  /"));
}
