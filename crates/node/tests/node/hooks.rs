//! The programs of the site that run around tasks: `TaskProlog` and `TaskEpilog`.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::job::{EndCause, Exit, NodeEnd};
use purr_core::msg::CtlMsg;
use purr_core::plugin::{Hook, Plugin, PluginOption};
use purr_core::spec::JobKind;
use purr_core::time::Span;

use crate::fixture::{Client, Ctl, Job, Setup, read, request, step};

tests!(
    node_plugins_run_in_order_and_only_change_the_tasks,
    task_plugins_run_once_per_rank_and_leave_the_step_alone,
    a_refusal_or_unsafe_change_prevents_the_program_from_starting,
    a_task_plugin_that_hangs_is_ended,
    a_failed_cleanup_cannot_suppress_the_other_epilogs,
    a_site_program_must_not_be_writable_by_others,
    a_failed_plugin_can_be_optional_but_not_an_explicit_refusal,
    task_plugins_use_the_jobs_credentials_and_control_group,
    the_task_prolog_and_epilog_run_around_each_task,
    a_task_epilog_that_hangs_is_ended,
);

fn plugin(ctl: &Ctl, name: &str, hooks: &[Hook], text: &str) -> Plugin {
    let path = program(&ctl.path(name), text);
    Plugin {
        command: vec!["/bin/sh".into(), path],
        name: name.into(),
        hooks: hooks.to_vec(),
        timeout: Span::from_secs(5),
        ..Plugin::default()
    }
}

fn task_plugins_use_the_jobs_credentials_and_control_group() {
    if !crate::root::root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let program = r#"
        IFS= read -r line
        case "$line" in
            *'"hook":"task_start"'*)
                test "$(id -u):$(id -g)" = 1001:1001 || exit 2
                test ! -r "$0.secret" || exit 3
                id -G > hook.groups
                cat /proc/self/cgroup > hook.cgroup
                echo '{"env":{"TASK_AS":"alice"}}' ;;
            *)
                test "$(id -u)" = 0 || exit 4
                test -z "$CLIENT" || exit 5
                echo '{}' ;;
        esac"#;
    let mut setup = Setup::default();
    setup.params.plugins = vec![plugin(
        &ctl,
        "identity",
        &[
            Hook::JobStart,
            Hook::StepStart,
            Hook::TaskStart,
            Hook::JobEnd,
        ],
        program,
    )];
    let private = ctl.path("identity.secret");
    std::fs::write(&private, "root").unwrap();
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut node = ctl.start("n1", setup);
    let mut job = crate::root::alices(
        &node,
        "#!/bin/sh\nid -G > task.groups\ncat /proc/self/cgroup > task.cgroup\necho $TASK_AS\n",
    );
    job.env.extend_from_slice(b"CLIENT=private\0");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    assert_eq!(read(&job.out()), "alice\n");
    for file in ["groups", "cgroup"] {
        let hook = read(&job.work().join(format!("hook.{file}")));
        assert_eq!(hook, read(&job.work().join(format!("task.{file}"))));
        if file == "cgroup" {
            assert!(hook.contains("step_batch"), "{hook}");
        }
    }
}

fn a_site_program_must_not_be_writable_by_others() {
    let ctl = Ctl::new();
    let mut setup = Setup::default();
    let program = "touch \"$0.ran\"; echo '{}'";
    setup.params.plugins = vec![plugin(&ctl, "unsafe", &[Hook::JobStart], program)];
    std::fs::set_permissions(ctl.path("unsafe"), std::fs::Permissions::from_mode(0o646)).unwrap();
    let mut node = ctl.start("n1", setup);
    let job = Job::batch(&node, "#!/bin/sh\ntouch ran\n");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadJob, "{report:?}");
    assert!(!ctl.path("unsafe.ran").exists());
    assert!(!job.work().join("ran").exists());
}

fn a_failed_plugin_can_be_optional_but_not_an_explicit_refusal() {
    let ctl = Ctl::new();
    let mut policy = plugin(
        &ctl,
        "optional",
        &[Hook::JobStart, Hook::TaskStart],
        "exit 7",
    );
    policy.allow_failure = true;
    let mut setup = Setup::default();
    setup.params.plugins = vec![policy];
    let mut node = ctl.start("n1", setup);
    let job = Job::batch(&node, "#!/bin/sh\necho yes\n");
    let run = job.launch(&mut node);
    assert_eq!(node.report(run).end, NodeEnd::Ended);
    assert_eq!(read(&job.out()), "yes\n");
}

fn node_plugins_run_in_order_and_only_change_the_tasks() {
    let ctl = Ctl::new();
    let all = [
        Hook::JobStart,
        Hook::StepStart,
        Hook::TaskStart,
        Hook::StepEnd,
        Hook::JobEnd,
    ];
    let mut policy = plugin(
        &ctl,
        "policy",
        &all,
        r#"
        IFS= read -r question
        echo "$question" >> "$0.log"
        case "$question" in *'"options":{"pool":"alpha"}'*) ;; *) exit 7;; esac
        case "$question" in
            *'"hook":"task_start"'*)
                test "$FROM_JOB:$FROM_STEP:$CLIENT" = "first:second:mine" || exit 8
                echo '{"env":{"FROM_TASK":"third","CLIENT":null}}'
                exit ;;
        esac
        test -z "$CLIENT$FROM_JOB$FROM_STEP$FROM_TASK" || exit 9
        case "$question" in
            *'"hook":"job_start"'*) echo '{"env":{"FROM_JOB":"first"}}' ;;
            *'"hook":"step_start"'*) echo '{"env":{"FROM_STEP":"second"}}' ;;
            *'"exit":{"code":0,"signal":0}'*) echo '{}' ;;
            *) exit 10 ;;
        esac"#,
    );
    policy.options.push(PluginOption {
        name: "pool".into(),
        value: Some("NAME".into()),
        help: String::new(),
    });
    let mut setup = Setup::default();
    setup.params.plugins = vec![policy];
    let mut node = ctl.start("n1", setup);
    let mut job = Job::batch(
        &node,
        "#!/bin/sh\necho \"$FROM_JOB:$FROM_STEP:$FROM_TASK:$CLIENT\"\n",
    );
    job.env
        .extend_from_slice(b"CLIENT=mine\0PURR_OPT_POOL=alpha\0");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    assert!(report.exit.success(), "{report:?}");
    assert_eq!(read(&job.out()), "first:second:third:\n");
    let log = read(&ctl.path("policy.log"));
    let lines: Vec<_> = log.lines().collect();
    assert_eq!(lines.len(), all.len(), "{log}");
    for (line, hook) in lines.iter().zip(all) {
        assert!(
            line.contains(&format!("\"hook\":\"{}\"", hook.name())),
            "{line}"
        );
    }
}

fn task_plugins_run_once_per_rank_and_leave_the_step_alone() {
    let ctl = Ctl::new();
    let script = r#"
        IFS= read -r question
        case "$question" in
            *'"rank":0'*) echo '{"env":{"SITE_RANK":"zero"}}' ;;
            *'"rank":1'*) echo '{"env":{"SITE_RANK":"one"}}' ;;
            *) exit 5 ;;
        esac"#;
    let mut setup = Setup::default();
    setup.params.plugins = vec![plugin(&ctl, "each", &[Hook::TaskStart], script)];
    let mut node = ctl.start("n1", setup);
    let job = Job::new(&node, JobKind::Alloc);
    let run = job.launch(&mut node);
    let mut spec = step("echo $SLURM_PROCID:$SITE_RANK", &job.work());
    spec.ntasks = Some(2);
    spec.tasks.overcommit = true;
    let out = Client::knock(&node, &request(&job, spec), &[]).finish();
    assert_eq!(out.output[&(false, 0)], b"0:zero\n");
    assert_eq!(out.output[&(false, 1)], b"1:one\n");
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Released(Exit::default()),
    });
    node.report(run);
}

fn a_refusal_or_unsafe_change_prevents_the_program_from_starting() {
    let ctl = Ctl::new();
    for (i, (hook, allow, answer)) in [
        (Hook::JobStart, true, r#"{"refuse":"no"}"#),
        (Hook::StepStart, false, r#"{"env":{"SLURM_JOB_ID":"1"}}"#),
        (Hook::TaskStart, true, r#"{"refuse":"denied"}"#),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("refuse{i}");
        let mut rule = plugin(&ctl, &name, &[hook], &format!("echo '{answer}'"));
        rule.allow_failure = allow;
        let mut setup = Setup::default();
        setup.params.plugins = vec![rule];
        let mut node = ctl.start(&format!("n{i}"), setup);
        let job = Job::batch(&node, "#!/bin/sh\ntouch ran\n");
        let run = job.launch(&mut node);
        let report = node.report(run);
        assert_eq!(report.end, NodeEnd::BadJob, "{report:?}");
        assert!(!job.work().join("ran").exists());
    }
}

fn a_task_plugin_that_hangs_is_ended() {
    let ctl = Ctl::new();
    let mut rule = plugin(&ctl, "slow", &[Hook::TaskStart], "sleep 60");
    rule.timeout = Span::from_secs(1);
    let mut setup = Setup::default();
    setup.params.plugins = vec![rule];
    let mut node = ctl.start("n1", setup);
    let job = Job::batch(&node, "#!/bin/sh\ntouch ran\n");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadJob, "{report:?}");
    assert!(
        report
            .note
            .as_deref()
            .is_some_and(|s| s.contains("timed out")),
        "{report:?}"
    );
    assert!(!job.work().join("ran").exists());
}

fn a_failed_cleanup_cannot_suppress_the_other_epilogs() {
    let ctl = Ctl::new();
    let mut setup = Setup::default();
    setup.params.plugins = vec![
        plugin(&ctl, "fail", &[Hook::JobEnd], "exit 4"),
        plugin(
            &ctl,
            "later",
            &[Hook::JobEnd],
            "touch \"$0.ran\"; echo '{}'",
        ),
    ];
    setup.params.epilog = vec![program(&ctl.path("epilog"), "touch \"$0.ran\"")];
    let mut node = ctl.start("n1", setup);
    let job = Job::batch(&node, "#!/bin/sh\ntrue\n");
    let run = job.launch(&mut node);
    assert_eq!(
        node.next(),
        purr_core::msg::NodeMsg::Unfit("Epilog error".into())
    );
    node.report(run);
    assert!(ctl.path("later.ran").exists());
    assert!(ctl.path("epilog.ran").exists());
}

/// A program of the site's.
fn program(path: &Path, body: &str) -> String {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_str().unwrap().to_owned()
}

/// A node with these two programs.
fn with(ctl: &Ctl, prolog: &str, epilog: &str) -> Setup {
    let params = NodeParams {
        task_prolog: Some(program(&ctl.path("task-prolog"), prolog)),
        task_epilog: Some(program(&ctl.path("task-epilog"), epilog)),
        ..Setup::default().params
    };
    Setup {
        params,
        ..Setup::default()
    }
}

fn the_task_prolog_and_epilog_run_around_each_task() {
    let ctl = Ctl::new();
    let log = ctl.path("epilog.log");
    let prolog = "echo \"print prolog for $SLURM_TASK_PID\"; echo \"export FROM_PROLOG=yes\"";
    // The epilog sees the task's variables, not what the prolog gave it.
    let epilog = format!(
        "sleep 0.2; echo \"$SLURM_PROCID $SLURM_TASK_PID [$FROM_PROLOG]\" >> {}",
        log.display()
    );
    let mut node = ctl.start("n1", with(&ctl, prolog, &epilog));
    let job = Job::batch(&node, "#!/bin/sh\necho \"task $$ $FROM_PROLOG\"\n");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    let out = read(&job.out());
    let first = out
        .strip_prefix("prolog for ")
        .and_then(|o| o.split_once('\n'));
    let (pid, _) = first.unwrap_or_else(|| panic!("{out}"));
    assert_eq!(out, format!("prolog for {pid}\ntask {pid} yes\n"));
    assert_eq!(read(&log), format!("0 {pid} []\n"), "before the report");
    std::fs::remove_file(&log).unwrap();

    let job = Job::new(&node, JobKind::Alloc);
    job.launch(&mut node);
    let mut spec = step("echo $SLURM_PROCID $FROM_PROLOG", &job.work());
    spec.ntasks = Some(2);
    spec.tasks.overcommit = true;
    let outcome = Client::knock(&node, &request(&job, spec), &[]).finish();
    let said = |task| {
        let out = outcome.output.get(&(false, task));
        String::from_utf8_lossy(out.map_or(&[][..], Vec::as_slice)).into_owned()
    };
    for task in [0, 1] {
        let lines = said(task);
        let mut lines = lines.lines();
        assert!(lines.next().is_some_and(|l| l.starts_with("prolog for ")));
        assert_eq!(
            lines.next(),
            Some(&format!("{task} yes")[..]),
            "{outcome:?}"
        );
    }
    let mut ran: Vec<String> = read(&log).lines().map(|l| l[..2].to_owned()).collect();
    ran.sort();
    assert_eq!(ran, ["0 ", "1 "], "an epilog for each task");
    node.send(&CtlMsg::End {
        run: job.run(),
        cause: EndCause::Released(Exit::default()),
    });
    node.report(job.run());
}

fn a_task_epilog_that_hangs_is_ended() {
    let ctl = Ctl::new();
    let mut node = ctl.start("n1", with(&ctl, "true", "sleep 60 & echo started; wait"));
    let job = Job::batch(&node, "#!/bin/sh\ntrue\n");
    let start = Instant::now();
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(5) && took < Duration::from_secs(15),
        "{took:?}"
    );
}
