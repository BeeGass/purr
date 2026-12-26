//! The programs of the site that run around tasks: `TaskProlog` and `TaskEpilog`.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::job::{EndCause, Exit, NodeEnd};
use purr_core::msg::CtlMsg;
use purr_core::spec::JobKind;

use crate::fixture::{Client, Ctl, Job, Setup, read, request, step};

tests!(
    the_task_prolog_and_epilog_run_around_each_task,
    a_task_epilog_that_hangs_is_ended,
);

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
