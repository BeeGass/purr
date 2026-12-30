use std::os::unix::fs::{MetadataExt, PermissionsExt};

use purr_core::plugin::{Hook, QUEUE, QUEUE_BYTES};
use purr_core::spec::{Cred, JobSpec};
use purr_core::time::Span;

use super::*;

/// A script is run by the shell, which only reads it: executing one that another test is just
/// writing could fail with "text file busy".
fn run_by_sh(path: &std::path::Path) -> Vec<String> {
    vec!["/bin/sh".to_owned(), path.display().to_string()]
}

/// A manager with plugins that are scripts of `sh`, asked about submissions.
struct Bench {
    plugins: Plugins,
    poller: Poller,
    dir: tempfile::TempDir,
}

impl Bench {
    fn new(scripts: &[(&str, &str)], change: impl Fn(&mut Plugin)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let poller = Poller::new().unwrap();
        let list: Vec<Plugin> = scripts
            .iter()
            .map(|(name, script)| {
                let path = dir.path().join(name);
                std::fs::write(&path, format!("{script}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
                let mut plugin = Plugin {
                    name: (*name).to_owned(),
                    command: run_by_sh(&path),
                    hooks: vec![Hook::Submit],
                    timeout: Span::from_secs(20),
                    ..Plugin::default()
                };
                change(&mut plugin);
                plugin
            })
            .collect();
        let mut plugins = Plugins::default();
        plugins.configure(&list, trusting_surroundings(), &poller);
        Self {
            plugins,
            poller,
            dir,
        }
    }

    fn ask(&mut self, conn: u64) -> Option<Waiting> {
        let caller = Caller::from(Cred::default());
        let job = Submission {
            spec: Box::new(JobSpec::default()),
            script: None,
            env: Vec::new(),
        };
        let subject = Subject::Submit {
            job,
            test: false,
            strict: false,
        };
        let waiting = Waiting::new(conn, caller, subject, 1);
        match self.plugins.ask(waiting) {
            Handed::Queued => None,
            Handed::Through(waiting) => Some(waiting),
            Handed::Full(_) => panic!("the queue is full"),
        }
    }

    /// Runs the loop until `count` answers have come.
    fn answers(&mut self, count: usize) -> Vec<Answered> {
        let until = Instant::now() + Duration::from_secs(60);
        let mut got = Vec::new();
        let mut ready = Vec::new();
        while got.len() < count {
            assert!(
                Instant::now() < until,
                "no answer: {:?}",
                self.plugins.complaints
            );
            let question = |_: &Plugin, w: &mut Waiting| format!("{{\"conn\":{}}}", w.conn);
            self.plugins.pump(&self.poller, question);
            got.extend(self.plugins.take_answers());
            if got.len() >= count {
                break;
            }
            let next = self.plugins.deadline();
            let timeout = next.map(|t| t.saturating_duration_since(Instant::now()));
            let timeout = timeout.unwrap_or(Duration::from_millis(100));
            self.poller
                .wait(Some(timeout.min(Duration::from_millis(100))), &mut ready)
                .unwrap();
            for r in &ready {
                self.plugins.ready(*r, &self.poller);
            }
            self.plugins.expire(&self.poller);
        }
        got
    }
}

/// Everything about the test directory is trusted, whatever the machine's temporary directory
/// allows.
fn trusting_surroundings() -> Surroundings {
    let mut surroundings = Surroundings {
        env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        ..Surroundings::default()
    };
    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    (surroundings.owners, surroundings.groups) = (vec![uid], vec![gid, 0]);
    for part in std::env::temp_dir().ancestors() {
        let meta = std::fs::metadata(part).unwrap();
        surroundings.owners.push(meta.uid());
        surroundings.groups.push(meta.gid());
    }
    surroundings
}

const ECHO: &str = r#"while read -r q; do case $q in *'"conn":7'*) echo '{"refuse":"seven"}';; *) echo '{}';; esac; done"#;

#[test]
fn a_plugin_is_asked_one_question_at_a_time_and_kept_running() {
    let script = r#"n=0; while read -r q; do n=$((n+1)); c=${q#*:}; echo "{\"message\":\"$n ${c%?}\"}"; done"#;
    let mut bench = Bench::new(&[("count", script)], |_| {});
    for conn in 1..=3 {
        assert!(bench.ask(conn).is_none());
    }
    let answers = bench.answers(3);
    let messages: Vec<String> = answers
        .iter()
        .map(|a| a.result.as_ref().unwrap().message.clone().unwrap())
        .collect();
    // The same process counted all three, in the order in which they came.
    assert_eq!(messages, ["1 1", "2 2", "3 3"]);
    assert!(bench.plugins.idle());
}

#[test]
fn what_no_plugin_wants_to_hear_of_comes_back() {
    let mut bench = Bench::new(&[("x", ECHO)], |p| p.hooks = vec![Hook::Modify]);
    assert!(bench.ask(1).is_some());
    assert!(bench.plugins.idle());
}

#[test]
fn a_question_goes_through_every_plugin_in_order() {
    let mut bench = Bench::new(&[("first", ECHO), ("second", ECHO)], |_| {});
    assert!(bench.ask(1).is_none());
    let mut first = bench.answers(1).remove(0);
    assert_eq!(first.plugin, "first");
    let handed = bench.plugins.advance(first.waiting);
    assert!(matches!(handed, Handed::Queued), "{handed:?}");
    first = bench.answers(1).remove(0);
    assert_eq!(first.plugin, "second");
    let handed = bench.plugins.advance(first.waiting);
    assert!(matches!(handed, Handed::Through(_)), "{handed:?}");
}

#[test]
fn a_plugin_that_ends_after_each_answer_is_started_again() {
    let mut bench = Bench::new(&[("once", "read -r q; echo '{}'")], |_| {});
    for conn in 1..=4 {
        assert!(bench.ask(conn).is_none());
    }
    let answers = bench.answers(4);
    assert!(answers.iter().all(|a| a.result.is_ok()), "{answers:?}");
}

#[test]
fn failures_end_the_question_and_the_plugin_comes_back() {
    let script =
        r#"while read -r q; do case $q in *'"conn":1}'*) exit 3;; *) echo '{}';; esac; done"#;
    let mut bench = Bench::new(&[("crash", script)], |_| {});
    assert!(bench.ask(1).is_none());
    assert!(bench.ask(2).is_none());
    let answers = bench.answers(2);
    let first = answers[0].result.as_ref().unwrap_err();
    assert!(
        matches!(first, Failure::Ended(how) if how.contains('3')),
        "{first}"
    );
    assert_eq!(answers[1].result, Ok(Answer::default()));
}

#[test]
fn rubbish_silence_and_too_much_are_failures() {
    let rubbish = "while read -r q; do echo yes; done";
    let silent = "exec sleep 60";
    let chatty = "while read -r q; do printf '{}\\n{}\\n'; done";
    let mute = "exec >&-; exec sleep 60";
    let gone = "exit 1";
    for (script, expect) in [
        (rubbish, "read"),
        (silent, "within"),
        (chatty, "more than one line"),
        (mute, "within"),
        (gone, "failed"),
    ] {
        let mut bench = Bench::new(&[("p", script)], |p| p.timeout = Span(500));
        assert!(bench.ask(1).is_none());
        let answer = bench.answers(1).remove(0);
        let why = answer.result.unwrap_err().to_string();
        assert!(why.contains(expect), "{script}: {why}");
        assert!(bench.plugins.idle());
    }
}

#[test]
fn one_that_keeps_failing_is_left_alone_for_a_while() {
    let mut bench = Bench::new(&[("p", "exit 1")], |_| {});
    for conn in 1..=3 {
        assert!(bench.ask(conn).is_none());
    }
    let answers = bench.answers(3);
    assert!(answers.iter().all(|a| a.result.is_err()), "{answers:?}");
    // The third found it failed twice in a row and was not put to it.
    let third = answers[2].result.as_ref().unwrap_err().to_string();
    assert!(third.contains("left alone"), "{third}");
}

#[test]
fn what_is_written_to_standard_error_reaches_the_log() {
    let script = "echo started >&2; while read -r q; do echo asked >&2; echo '{}'; done";
    let mut bench = Bench::new(&[("loud", script)], |_| {});
    assert!(bench.ask(1).is_none());
    bench.answers(1);
    let until = Instant::now() + Duration::from_secs(20);
    let mut ready = Vec::new();
    while bench.plugins.complaints.len() < 2 {
        assert!(Instant::now() < until, "{:?}", bench.plugins.complaints);
        bench
            .poller
            .wait(Some(Duration::from_millis(100)), &mut ready)
            .unwrap();
        for r in &ready {
            bench.plugins.ready(*r, &bench.poller);
        }
    }
    assert_eq!(
        bench.plugins.complaints,
        ["plugin loud: started", "plugin loud: asked"]
    );
}

#[test]
fn a_plugin_that_others_can_write_is_not_run() {
    let mut bench = Bench::new(&[("p", ECHO)], |_| {});
    let path = bench.dir.path().join("p");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o646)).unwrap();
    // It is checked at each start.
    let mut command = run_by_sh(&path);
    command.push("again".into());
    let list = [Plugin {
        name: "p".into(),
        command,
        hooks: vec![Hook::Submit],
        timeout: Span::from_secs(20),
        ..Plugin::default()
    }];
    bench
        .plugins
        .configure(&list, trusting_surroundings(), &bench.poller);
    assert!(bench.ask(1).is_none());
    let why = bench.answers(1).remove(0).result.unwrap_err().to_string();
    assert!(why.contains("written to by anybody"), "{why}");
}

#[test]
fn the_queue_of_a_plugin_is_bounded() {
    let mut bench = Bench::new(&[("p", "exec sleep 60")], |_| {});
    let caller = Caller::from(Cred::default());
    let waiting = |bytes| {
        let job = Submission {
            spec: Box::new(JobSpec::default()),
            script: None,
            env: Vec::new(),
        };
        let subject = Subject::Submit {
            job,
            test: false,
            strict: false,
        };
        Waiting::new(1, caller.clone(), subject, bytes)
    };
    let mut ask = |bytes| bench.plugins.ask(waiting(bytes));
    for _ in 0..QUEUE {
        assert!(matches!(ask(1), Handed::Queued));
    }
    assert!(matches!(ask(1), Handed::Full(_)));
    bench.plugins.forget(1);
    let mut ask = |bytes| bench.plugins.ask(waiting(bytes));
    assert!(matches!(ask(QUEUE_BYTES + 1), Handed::Full(_)));
    let mut group = waiting(QUEUE_BYTES);
    group.group = Some(Box::new(Components {
        pending: VecDeque::new(),
        checked: Vec::new(),
        sibling_bytes: QUEUE_BYTES - 1,
    }));
    group.resized(2);
    assert_eq!(group.bytes, QUEUE_BYTES + 1);
    group.resized(3);
    assert_eq!(group.bytes, QUEUE_BYTES + 2);
    assert!(matches!(ask(QUEUE_BYTES), Handed::Queued));
    bench.plugins.forget(1);
    assert!(matches!(bench.plugins.ask(group), Handed::Full(_)));
}

#[test]
fn reload_cannot_authorize_an_outstanding_confined_decision() {
    let mut bench = Bench::new(&[("old", "exec sleep 10")], |_| {});
    assert!(bench.ask(9).is_none());
    bench.plugins.pump(&bench.poller, |_, _| "{}".to_owned());
    assert!(bench.ask(10).is_none());
    let list = [Plugin {
        name: "gate".into(),
        command: vec![
            "/no-such-runner".into(),
            Plugin::POLICY.into(),
            "wasm".into(),
            "/site/module".into(),
        ],
        hooks: vec![Hook::Submit],
        timeout: Span::from_secs(2),
        ..Plugin::default()
    }];
    bench
        .plugins
        .configure(&list, trusting_surroundings(), &bench.poller);
    let answers = bench.plugins.take_answers();
    assert_eq!(answers.len(), 2);
    assert!(
        answers
            .iter()
            .all(|a| a.result.is_err() && !a.allow_failure)
    );
    assert!(bench.ask(11).is_none());
    bench
        .plugins
        .configure(&[], trusting_surroundings(), &bench.poller);
    let answers = bench.plugins.take_answers();
    assert_eq!(answers.len(), 1);
    assert!(answers[0].result.is_err());
}

#[test]
fn what_waited_for_a_plugin_that_is_gone_goes_on() {
    let mut bench = Bench::new(&[("first", "exec sleep 60"), ("second", ECHO)], |_| {});
    assert!(bench.ask(1).is_none());
    let question = |_: &Plugin, w: &mut Waiting| format!("{{\"conn\":{}}}", w.conn);
    bench.plugins.pump(&bench.poller, question);
    assert!(bench.ask(2).is_none());
    let second = bench.dir.path().join("second");
    let list = [Plugin {
        name: "second".into(),
        command: run_by_sh(&second),
        hooks: vec![Hook::Submit],
        timeout: Span::from_secs(20),
        ..Plugin::default()
    }];
    bench
        .plugins
        .configure(&list, trusting_surroundings(), &bench.poller);
    let gone = bench.plugins.take_answers();
    assert_eq!(gone.len(), 2);
    for answered in gone {
        assert_eq!(answered.result, Ok(Answer::default()));
        let handed = bench.plugins.advance(answered.waiting);
        assert!(matches!(handed, Handed::Queued), "{handed:?}");
    }
    let answers = bench.answers(2);
    assert!(answers.iter().all(|a| a.plugin == "second"));
}

#[test]
fn accounting_delivery_retries_once_and_counts_drops_and_failures() {
    let mut bench = Bench::new(&[("sink", ECHO)], |plugin| {
        plugin.hooks = vec![Hook::Account];
    });
    let packet = Packet([0; 32]);
    // Retry once on transient failure, then count success.
    let first = Waiting::new(
        u64::MAX,
        Caller::from(Cred::default()),
        Subject::Account(Box::new(packet)),
        policy::MAX_LINE,
    );
    let msg = bench.plugins.record_accounting("sink", first, false);
    assert!(msg.as_deref().is_some_and(|m| m.contains("retried=1")));
    assert_eq!(bench.plugins.residents[0].queue.len(), 1);
    let retried = bench.plugins.residents[0].queue.pop_front().unwrap();
    bench.plugins.residents[0].queued = 0;
    assert!(retried.retried);
    assert!(
        bench
            .plugins
            .record_accounting("sink", retried, true)
            .is_none()
    );
    // A second failure after retry is counted once and never re-queued.
    let mut failing = Waiting::new(
        u64::MAX,
        Caller::from(Cred::default()),
        Subject::Account(Box::new(packet)),
        policy::MAX_LINE,
    );
    failing.retried = true;
    let msg = bench.plugins.record_accounting("sink", failing, false);
    assert!(msg.as_deref().is_some_and(|m| m.contains("failed=1")));
    assert!(bench.plugins.residents[0].queue.is_empty());
    // Overflow increments dropped counter and emits cumulative drop diagnostic.
    for _ in 0..=QUEUE {
        bench.plugins.observe(packet);
    }
    let stats = bench.plugins.accounting_stats("sink").unwrap();
    assert_eq!(
        stats,
        AccountingStats {
            delivered: 1,
            retried: 1,
            failed: 1,
            dropped: 1,
        }
    );
    assert!(
        bench
            .plugins
            .complaints
            .iter()
            .any(|c| c.contains("dropped=1"))
    );
}
