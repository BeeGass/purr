//! What a node survives: a restarted daemon, a killed or stopped shepherd, a controller that
//! turns it away. Limits in a cgroup of its own, and a restart under systemd.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_core::job::{EndCause, Exit, JobState, NodeEnd, StepId};
use purr_core::msg::{CtlMsg, NodeMsg};
use purr_core::step::Knock;
use purr_core::time::Span;

use crate::fixture::{
    Client, Ctl, Job, Node, Setup, accept, alive, core_cpus, fake_gpu, line_of, me, read, register,
    request, spawn_daemon, step, wait_until,
};

tests!(
    a_restarted_daemon_finds_its_jobs_again,
    a_job_that_ends_while_the_daemon_is_away_is_reported_when_it_returns,
    a_restarted_daemon_still_passes_clients_on,
    a_controller_that_takes_no_one_does_not_hold_the_daemon,
    a_failing_epilog_makes_the_node_unfit,
    a_killed_shepherd_takes_its_job_and_says_so,
    signals_meant_for_daemons_leave_jobs_alone,
    a_job_that_goes_down_with_the_machine_is_lost_and_not_over,
    a_launch_is_obeyed_once_and_only_with_devices_that_exist,
    a_client_of_a_run_that_could_not_start_hears_why,
    gpu_variables_follow_the_allocation,
    a_refused_daemon_keeps_knocking_and_keeps_its_jobs,
    a_stopped_shepherd_does_not_keep_its_job_from_ending,
    limits_hold_in_a_cgroup_of_its_own,
    the_daemon_can_be_restarted_under_systemd,
    a_scope_nobody_needs_any_more_goes,
);

fn a_restarted_daemon_finds_its_jobs_again() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, "#!/bin/sh\necho up > up\nsleep 2\necho done\n");
    let run = job.launch(&mut node);
    line_of(&job.work().join("up"));
    let before = node.hello.clone();
    node.stop_daemon(true);
    let hello = node.start_daemon();
    assert_eq!(hello.running, [run]);
    assert_eq!(hello.finished.len(), 0);
    assert_eq!(hello.epoch, before.epoch);
    assert_eq!(hello.hardware.booted, before.hardware.booted);
    let report = node.report(run);
    assert_eq!((report.end, report.exit), (NodeEnd::Ended, Exit::default()));
    assert_eq!(read(&job.out()), "done\n");
}

fn a_job_that_ends_while_the_daemon_is_away_is_reported_when_it_returns() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(
        &node,
        "#!/bin/sh\necho up > up\nsleep 0.3\necho done\nexit 2\n",
    );
    let run = job.launch(&mut node);
    line_of(&job.work().join("up"));
    node.stop_daemon(true);
    wait_until("the job to end", || node.spool(run).join("report").exists());
    let hello = node.start_daemon();
    assert_eq!(hello.running.len(), 0);
    let [report] = &hello.finished[..] else {
        panic!("{hello:?}")
    };
    assert_eq!(
        (report.run, report.exit),
        (run, Exit { code: 2, signal: 0 })
    );
    node.send(&CtlMsg::Confirm(run));
    wait_until("the run to be forgotten", || !node.spool(run).exists());
}

fn a_restarted_daemon_still_passes_clients_on() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::new(&node, purr_core::spec::JobKind::Alloc);
    let run = job.launch(&mut node);
    wait_until("the shepherd", || node.spool(run).join("shepherd").exists());
    node.stop_daemon(true);
    assert_eq!(node.start_daemon().running, [run]);
    let outcome = Client::knock(&node, &request(&job, step("echo yes", &job.work())), &[]).finish();
    assert_eq!(outcome.text(false), "yes\n");
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Released(Exit::default()),
    });
    node.report(run);
}

/// A controller whose queue is full, a hung one say, must not take the daemon with it.
fn a_controller_that_takes_no_one_does_not_hold_the_daemon() {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
    let ctl = Ctl::new();
    let path = ctl.path("busy.sock");
    let listener = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
    rustix::net::bind(&listener, &SocketAddrUnix::new(&path).unwrap()).unwrap();
    rustix::net::listen(&listener, 0).unwrap();
    // With one waiting, the queue is full.
    let _first = UnixStream::connect(&path).unwrap();
    let mut daemon = spawn_daemon("n1", &ctl.path("n1"), &path, &Setup::default());
    std::thread::sleep(Duration::from_millis(500));
    // It still hears everything else, here being told to stop.
    drop(daemon.stdin.take());
    let start = Instant::now();
    while daemon.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(5) {
            let _ = daemon.kill();
            let _ = daemon.wait();
            panic!("the daemon waits for the controller");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn a_failing_epilog_makes_the_node_unfit() {
    let ctl = Ctl::new();
    let epilog = ctl.path("epilog");
    std::fs::write(&epilog, "#!/bin/sh\ntouch \"$0.ran\"\nsleep 0.3\nexit 1\n").unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&epilog, mode).unwrap();
    let setup = |path: &Path| Setup {
        params: NodeParams {
            epilog: vec![path.to_str().unwrap().to_owned()],
            ..NodeParams::default()
        },
        ..Setup::default()
    };
    let unfit = NodeMsg::Unfit("Epilog error".to_owned());
    // One that cannot be run, as much as one that fails.
    for (name, path) in [("n1", ctl.path("no-such")), ("n2", epilog.clone())] {
        let mut node = ctl.start(name, setup(&path));
        let job = Job::batch(&node, "#!/bin/sh\ntrue\n");
        let run = job.launch(&mut node);
        assert_eq!(node.next(), unfit, "before the report frees the node");
        assert_eq!(node.report(run).end, NodeEnd::Ended);
    }
    // A daemon that was away meanwhile hears of it later.
    std::fs::remove_file(epilog.with_extension("ran")).unwrap();
    let mut node = ctl.start("n3", setup(&epilog));
    let job = Job::batch(&node, "#!/bin/sh\ntrue\n");
    let run = job.launch(&mut node);
    wait_until("the epilog", || epilog.with_extension("ran").exists());
    node.stop_daemon(false);
    wait_until("the job to end", || node.spool(run).join("report").exists());
    let hello = node.start_daemon();
    assert_eq!(hello.finished.len(), 1);
    assert_eq!(node.next(), unfit);
}

fn a_killed_shepherd_takes_its_job_and_says_so() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, "#!/bin/sh\necho $$ > pid\nexec sleep 30\n");
    let run = job.launch(&mut node);
    let pid: u32 = line_of(&job.work().join("pid")).parse().unwrap();
    let shepherd = node.shepherd(run);
    purr_sys::process::kill(shepherd as i32, libc::SIGKILL).unwrap();
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Lost);
    let note = report.note.unwrap();
    assert!(note.contains("died"), "{note}");
    wait_until("the job to die", || !alive(pid));
}

fn signals_meant_for_daemons_leave_jobs_alone() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, "#!/bin/sh\necho up > up\nsleep 0.3\necho done\n");
    let run = job.launch(&mut node);
    line_of(&job.work().join("up"));
    let shepherd = node.shepherd(run) as i32;
    for signal in [libc::SIGHUP, libc::SIGUSR1, libc::SIGUSR2] {
        purr_sys::process::kill(shepherd, signal).unwrap();
    }
    let report = node.report(run);
    assert_eq!((report.end, report.exit), (NodeEnd::Ended, Exit::default()));
    assert_eq!(read(&job.out()), "done\n");
}

fn a_job_that_goes_down_with_the_machine_is_lost_and_not_over() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let started = |node: &mut Node, script: &str| {
        let job = Job::batch(node, &format!("#!/bin/sh\necho $$ > pid\n{script}\n"));
        let _ = std::fs::remove_file(job.work().join("pid"));
        let run = job.launch(node);
        let pid: i32 = line_of(&job.work().join("pid")).parse().unwrap();
        (job, run, pid, node.shepherd(run) as i32)
    };
    let end = |pid| purr_sys::process::kill(pid, libc::SIGTERM).unwrap();

    let (job, run, _, shepherd) = started(&mut node, "sleep 30");
    end(shepherd);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Lost);
    assert_eq!(report.steps[0].state, JobState::Cancelled);
    assert!(read(&job.out()).contains("DUE to SIGNAL Terminated ***"));

    // Systemd ends all processes one by one. The job may be first, and dead by the time that it
    // is the shepherd's turn; a shell tells of a program that died, a program may be the script.
    for script in [
        "exec sleep 30",
        "sleep 30 & kid=$!; trap 'kill $kid; wait $kid' TERM; wait",
    ] {
        let (_, run, pid, shepherd) = started(&mut node, script);
        std::thread::sleep(Duration::from_millis(50));
        end(pid);
        std::thread::sleep(Duration::from_millis(10));
        end(shepherd);
        assert_eq!(node.report(run).end, NodeEnd::Lost, "{script}");
    }

    // One that is ended alone has ended.
    let (_, run, pid, _) = started(&mut node, "exec sleep 30");
    end(pid);
    let report = node.report(run);
    let signal = libc::SIGTERM as u8;
    let exit = Exit { code: 0, signal };
    assert_eq!((report.end, report.exit), (NodeEnd::Ended, exit));
}

fn a_client_of_a_run_that_could_not_start_hears_why() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::srun(&node, "true");
    job.alloc()[0].cpus = 100_000;
    let run = job.launch(&mut node);
    let outcome = Client::knock(&node, &Knock::Attach(run), &[]).finish();
    let why = outcome.refused.unwrap();
    assert!(why.contains("100000 CPUs"), "{why}");
    node.report(run);
}

fn a_launch_is_obeyed_once_and_only_with_devices_that_exist() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, "#!/bin/sh\necho ran >> count\nsleep 0.2\n");
    node.send(&job.launch_message(0));
    node.send(&job.launch_message(0));
    let run = job.run();
    node.report(run);
    assert_eq!(read(&job.work().join("count")), "ran\n");

    let mut job = Job::batch(&node, "#!/bin/sh\necho never > never\n");
    job.alloc()[0].devices = vec![purr_core::job::DeviceAlloc {
        kind: purr_core::ids::GresIdx(0),
        device: 3,
        units: 1,
    }];
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadNode);
    let note = report.note.unwrap();
    assert!(note.contains("no device 3"), "{note}");

    let mut job = Job::batch(&node, "#!/bin/sh\necho never > never\n");
    job.alloc()[0].cpus = 100_000;
    let run = job.launch(&mut node);
    assert_eq!(node.report(run).end, NodeEnd::BadNode);
    assert!(!job.work().join("never").exists());
}

fn gpu_variables_follow_the_allocation() {
    use purr_core::ids::GresIdx;
    use purr_core::job::DeviceAlloc;
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let script = "#!/bin/sh\necho ${CUDA_VISIBLE_DEVICES-unset} ${SLURM_JOB_GPUS-unset} \
                  ${SLURM_GPUS_ON_NODE-unset} ${SLURM_SHARDS_ON_NODE-unset}\n";
    let mut run_with = |kind: Option<u8>, units: u32| {
        let mut job = Job::batch(&node, script);
        job.info.gres_names = vec!["gpu".into(), "shard".into()];
        job.info.peers[0].devices = vec![fake_gpu(10)];
        job.env
            .extend_from_slice(b"CUDA_VISIBLE_DEVICES=7\0SLURM_JOB_GPUS=7\0");
        if let Some(kind) = kind {
            job.alloc()[0].devices = vec![DeviceAlloc {
                kind: GresIdx(kind),
                device: 0,
                units,
            }];
        }
        let run = job.launch(&mut node);
        node.report(run);
        read(&job.out())
    };
    assert_eq!(run_with(Some(0), 10), "0 0 1 unset\n");
    assert_eq!(run_with(Some(1), 4), "0 0 1 4\n");
    assert_eq!(run_with(None, 0), "unset unset unset unset\n");
}

fn a_refused_daemon_keeps_knocking_and_keeps_its_jobs() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, "#!/bin/sh\necho up > up\nsleep 1\necho done\n");
    let run = job.launch(&mut node);
    line_of(&job.work().join("up"));
    node.send(&CtlMsg::Refused("another protocol version".into()));
    let start = Instant::now();
    // It comes back, is turned away again with the same words, and comes back.
    let mut again = accept(&node.listener, node.daemon.as_mut());
    again
        .send(&CtlMsg::Refused("another protocol version".into()))
        .unwrap();
    let (conn, hello) = register(&node.listener, &node.setup.params, node.daemon.as_mut());
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "every few seconds"
    );
    node.conn = conn;
    let done = hello.finished.iter().any(|r| r.run == run);
    assert!(done || hello.running == [run], "{hello:?}");
    let report = match hello.finished.into_iter().find(|r| r.run == run) {
        Some(report) => report,
        None => node.report(run),
    };
    assert_eq!(report.exit, Exit::default());
    assert_eq!(read(&job.out()), "done\n");
}

fn a_stopped_shepherd_does_not_keep_its_job_from_ending() {
    if !crate::slow_tests() {
        println!("skipped: set PURR_SLOW_TESTS=1 (it takes half a minute)");
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, "#!/bin/sh\necho $$ > pid\nexec sleep 100\n");
    let run = job.launch(&mut node);
    let pid: u32 = line_of(&job.work().join("pid")).parse().unwrap();
    // Stands for a shepherd that cannot understand the daemon: it does not react at all.
    let shepherd = node.shepherd(run);
    purr_sys::process::kill(shepherd as i32, libc::SIGSTOP).unwrap();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    let start = Instant::now();
    let report = loop {
        if !node.quiet(Duration::from_secs(5)) {
            break node.report(run);
        }
        assert!(start.elapsed() < Duration::from_secs(60), "never reported");
    };
    assert_eq!(report.end, NodeEnd::Lost, "{report:?}");
    wait_until("the job to die", || !alive(pid));
    wait_until("the shepherd to die", || !alive(shepherd));
}

/// True if the user's systemd makes cgroups for us.
pub fn systemd() -> bool {
    Command::new("systemd-run")
        .args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "-p",
            "Delegate=yes",
            "true",
        ])
        .status()
        .is_ok_and(|s| s.success())
}

fn limited() -> NodeParams {
    NodeParams {
        constrain_ram: true,
        constrain_cores: true,
        kill_wait: Span::from_secs(1),
        ..NodeParams::default()
    }
}

fn limits_hold_in_a_cgroup_of_its_own() {
    if !systemd() {
        println!("skipped: no user systemd here to delegate a cgroup");
        return;
    }
    let ctl = Ctl::new();
    let setup = Setup {
        params: limited(),
        scope: true,
    };
    let mut node = ctl.start("n1", setup);
    let can = node.hello.hardware.enforcement;
    assert!(can.memory && can.cpu_time && !can.devices, "{can:?}");

    let mut job = Job::batch(
        &node,
        &format!("#!/bin/sh\n{} hog 300\necho survived\n", me()),
    );
    job.alloc()[0].mem_mb = 100;
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::OutOfMemory, "{report:?}");
    assert_eq!(report.steps[0].state, JobState::OutOfMemory);
    let out = read(&job.out());
    let notice = format!(
        "slurmstepd: error: Detected 1 oom_kill event in StepId={}.batch.",
        run.job
    );
    assert!(out.contains(&notice), "{out}");
    assert!(out.contains("survived"), "only the hog was killed: {out}");

    let script = format!(
        "#!/bin/sh\n\
         cat /proc/self/cgroup > cgroup\n\
         dir=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)\n\
         cat $dir/../memory.max > limit\n\
         cat $dir/../pids.max > pids\n\
         grep Cpus_allowed_list /proc/self/status > allowed\n\
         {0} hog 50\n",
        me()
    );
    let job = Job::batch(&node, &script);
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!((report.end, report.exit), (NodeEnd::Ended, Exit::default()));
    let cgroup = read(&job.work().join("cgroup"));
    assert!(
        cgroup
            .trim_end()
            .ends_with(&format!("/job_{}/step_batch", run.job)),
        "{cgroup}"
    );
    assert_eq!(read(&job.work().join("limit")), format!("{}\n", 200 << 20));
    let most: u64 = line_of(&job.work().join("pids")).parse().unwrap();
    assert!(most >= 4096, "{most}");
    let allowed = read(&job.work().join("allowed"));
    let count: usize = allowed
        .split_whitespace()
        .nth(1)
        .unwrap()
        .split(',')
        .map(|r| {
            let (a, b) = r.split_once('-').unwrap_or((r, r));
            b.parse::<usize>().unwrap() - a.parse::<usize>().unwrap() + 1
        })
        .sum();
    assert_eq!(count as u32, core_cpus(&node), "{allowed}");
    let usage = report.steps[0].usage;
    assert!(usage.max_rss_kb >= 50 << 10, "{usage:?}");
    assert!(usage.mem_peak_kb >= 50 << 10, "{usage:?}");
    assert!(usage.user_us + usage.sys_us > 0, "{usage:?}");
    assert!(report.usage.max_rss_kb >= 50 << 10, "{:?}", report.usage);
    // The job's groups are gone again.
    let job_group = group_dir(&cgroup).parent().unwrap().to_owned();
    assert!(!job_group.exists(), "{}", job_group.display());
}

/// The directory of the group that the text of a `/proc/<pid>/cgroup` names.
fn group_dir(text: &str) -> PathBuf {
    Path::new("/sys/fs/cgroup").join(text.trim_end().trim_start_matches("0::/"))
}

/// Stops a transient unit and everything left in it and in the scope of its jobs.
struct Unit {
    name: String,
    jobs: Option<PathBuf>,
}

impl Drop for Unit {
    fn drop(&mut self) {
        for args in [
            &["kill", "--kill-whom=all", "--signal=KILL"][..],
            &["stop"],
            &["reset-failed"],
        ] {
            let _ = Command::new("systemctl")
                .arg("--user")
                .args(args)
                .arg(&self.name)
                .stderr(std::process::Stdio::null())
                .status();
        }
        if let Some(scope) = &self.jobs {
            let _ = std::fs::write(scope.join("cgroup.kill"), "1");
        }
    }
}

/// The daemon of node `n1` as a transient service of the user's systemd.
fn service(ctl: &Ctl, name: &str) -> Unit {
    let dir = ctl.path("n1");
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let unit = Unit {
        name: format!("purr-test-{}-{name}.service", std::process::id()),
        jobs: None,
    };
    let status = Command::new("systemd-run")
        .args(["--user", "--quiet", "--collect"])
        .arg(format!("--unit={}", unit.name))
        .args(["-p", "Delegate=yes", "-p", "DelegateSubgroup=daemon"])
        .args(["-p", "KillMode=process", "-p", "MemoryMax=1G", "--"])
        .arg(std::env::current_exe().unwrap())
        .args(["noded", "n1"])
        .args([ctl.path("ctl.sock"), dir.join("run"), dir.join("spool")])
        .arg("forever")
        .status()
        .unwrap();
    assert!(status.success());
    unit
}

fn a_scope_nobody_needs_any_more_goes() {
    if !systemd() {
        println!("skipped: no user systemd here");
        return;
    }
    let ctl = Ctl::new();
    let unit = service(&ctl, "gone");
    let node = ctl.adopt("n1", &limited());
    let note = read(&node.dir.join("spool").join("scope"));
    let scope = PathBuf::from(note.lines().next().unwrap());
    assert!(scope.join("keeper").exists(), "{note}");
    // The daemon dies and does not come back.
    let killed = Command::new("systemctl")
        .args(["--user", "kill", "--signal=KILL", &unit.name])
        .status()
        .unwrap();
    assert!(killed.success());
    wait_until("the scope to go", || !scope.exists());
}

fn the_daemon_can_be_restarted_under_systemd() {
    if !systemd() {
        println!("skipped: no user systemd here");
        return;
    }
    let ctl = Ctl::new();
    let mut unit = service(&ctl, "restart");
    let params = limited();
    let mut node = ctl.adopt("n1", &params);
    assert!(node.hello.hardware.enforcement.memory);
    let job = Job::batch(
        &node,
        "#!/bin/sh\ncat /proc/self/cgroup > cgroup\necho up > up\nsleep 3\necho done\n",
    );
    let run = job.launch(&mut node);
    line_of(&job.work().join("up"));
    // Not below the service, or restarting that would take the job's limits away.
    let step = group_dir(&read(&job.work().join("cgroup")));
    assert!(step.ends_with(format!("job_{}/step_batch", run.job)));
    let limits = step.parent().unwrap().to_owned();
    let scope = limits.parent().unwrap().to_owned();
    unit.jobs = Some(scope.clone());
    let named = scope.file_name().unwrap().to_str().unwrap();
    assert!(named.starts_with("purr-n1-jobs-"), "{}", scope.display());
    let shepherd = node.shepherd(run);
    let cgroup = group_dir(&read(Path::new(&format!("/proc/{shepherd}/cgroup"))));
    assert_eq!(cgroup, scope.join("shepherds"));

    let restarted = Command::new("systemctl")
        .args(["--user", "restart", &unit.name])
        .status()
        .unwrap();
    assert!(restarted.success(), "systemd could not restart the unit");
    let (conn, hello) = register(&node.listener, &params, None);
    node.conn = conn;
    assert_eq!(hello.running, [run]);
    assert!(hello.hardware.enforcement.memory, "limits after a restart");
    let limit = format!("{}\n", 200 << 20);
    assert_eq!(read(&limits.join("memory.max")), limit);
    let report = node.report(run);
    assert_eq!((report.end, report.exit), (NodeEnd::Ended, Exit::default()));
    assert_eq!(report.steps[0].id, StepId::Batch);
    assert_eq!(read(&job.out()), "done\n");
    // The new daemon uses the same scope.
    let job = Job::batch(&node, "#!/bin/sh\ncat /proc/self/cgroup\n");
    let run = job.launch(&mut node);
    node.report(run);
    assert_eq!(
        group_dir(&read(&job.out())),
        scope.join(format!("job_{}/step_batch", run.job))
    );
    // Stopped with nothing to do, it leaves nothing behind.
    let stopped = Command::new("systemctl")
        .args(["--user", "stop", &unit.name])
        .status()
        .unwrap();
    assert!(stopped.success());
    wait_until("the scope of the jobs to go", || !scope.exists());
}
