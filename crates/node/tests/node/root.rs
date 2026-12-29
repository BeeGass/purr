//! What takes root: running as another user, cpuset, the device filter and the cgroups of a
//! daemon that has the whole machine. These run in the test virtual machine (`tests/vm`),
//! which has the users alice and bob, and are skipped elsewhere.

use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use purr_core::cluster::{DeviceConfig, NodeParams};
use purr_core::ids::GresIdx;
use purr_core::job::{DeviceAlloc, EndCause, Exit, NodeEnd};
use purr_core::msg::CtlMsg;
use purr_core::spec::{Cred, JobKind};
use purr_core::step::{FromStep, Knock};
use purr_core::time::Span;
use purr_net::paths;

use crate::fixture::{
    Client, Ctl, Job, Node, Setup, Streams, core_cpus, read, read_all, request, sh, step,
    wait_until,
};

tests!(
    a_job_runs_as_its_user_and_reaches_nothing_else,
    cores_are_fenced_and_gpus_of_others_cannot_be_opened,
    another_users_task_never_holds_roots_descriptors,
    a_login_becomes_part_of_its_users_job_and_ends_with_it,
    root_is_heard_past_a_full_waiting_room,
    exact_debug_rechecks_the_live_runtime_before_launch,
);

pub const ALICE: u32 = 1001;

/// A private guest, its scripted controller and a trusted test relay. Race
/// the observation against a real chdir without replacing the leader PID.
fn exact_debug_rechecks_the_live_runtime_before_launch() {
    use purr_core::step::{Extras, NodeChoice, RankSlot, StepRequest};
    if !Path::new("/.vmctl").exists() || !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = alices(
        &node,
        "#!/bin/sh\nset -e\nmkdir nested; touch ready\n\
        until test -e change; do sleep .02; done\ncd nested; touch moved\n\
        until test -e done; do sleep .02; done\n",
    );
    let run = job.launch(&mut node);
    let work = job.work();
    wait_until("the supervised rank", || work.join("ready").exists());
    let connect = |request: &Knock| {
        let mut c = Client::connect(&node);
        c.conn.vouch(job.info.spec.cred.clone());
        c.conn.send(request).unwrap();
        c
    };
    let Some(FromStep::RankSlots(slots)) = connect(&Knock::RankSlots(run, 0)).next() else {
        panic!("no observed rank")
    };
    let [slot] = slots.as_slice() else {
        panic!("ambiguous rank")
    };
    let slot = *slot;
    let pin = || {
        let Some(FromStep::DebugPin(observed, pin)) = connect(&Knock::DebugPin(slot)).next() else {
            panic!("could not pin the live rank")
        };
        assert_eq!(slot, observed);
        pin
    };
    let launch = |seen: RankSlot, pin, cmd: &str| {
        let mut spec = step(cmd, &work);
        spec.ntasks = Some(1);
        spec.nodes = Some(1);
        spec.cpus_per_task = Some(1);
        spec.overlap = true;
        let request = StepRequest {
            job: run.job,
            immediate: true,
            spec,
        };
        let extras = Extras {
            nodes: NodeChoice {
                only: vec!["n1".into()],
                ..NodeChoice::default()
            },
            ..Extras::default()
        };
        Knock::DebugRank(Box::new(request), Box::new(extras), seen, pin)
    };
    let before = pin();
    let denied = launch(slot, before, "touch forbidden");
    // A root Unix caller is not the owner, even with the correct observation.
    assert!(matches!(
        Client::knock(&node, &denied, &[]).next(),
        Some(FromStep::Refused(_))
    ));
    let forged = RankSlot {
        serial: slot.serial + 1,
        ..slot
    };
    assert!(
        connect(&launch(forged, before, "touch forbidden"))
            .finish()
            .refused
            .is_some()
    );
    assert!(
        connect(&launch(slot, [0; 32], "touch forbidden"))
            .finish()
            .refused
            .is_some()
    );
    std::fs::write(work.join("change"), "").unwrap();
    wait_until("the live rank changed directory", || {
        work.join("nested/moved").exists()
    });
    let after = pin();
    assert_ne!(before, after);
    let stale = connect(&denied).finish();
    assert!(stale.refused.is_some_and(|s| s.contains("runtime changed")));
    for name in ["forbidden", "nested/forbidden"] {
        assert!(!work.join(name).exists());
    }
    let valid = launch(
        slot,
        after,
        "echo $$ > debugger; trap '' TERM; exec sleep 60",
    );
    let mut client = connect(&valid);
    client.wait_for(|m| *m == FromStep::Started);
    let pid: u32 = crate::fixture::line_of(&work.join("nested/debugger"))
        .parse()
        .unwrap();
    assert_eq!(
        read(Path::new(&format!("/proc/{pid}/cgroup"))),
        read(Path::new(&format!("/proc/{}/cgroup", slot.pid)))
    );
    drop(client);
    wait_until("the disconnected session was reaped", || {
        !crate::fixture::alive(pid)
    });
    assert!(crate::fixture::alive(slot.pid));
    std::fs::write(work.join("nested/done"), "").unwrap();
    assert!(node.report(run).exit.success());
}

/// True where these tests can run.
pub fn root_with_users() -> bool {
    let found = rustix::process::geteuid().is_root()
        && purr_sys::user::by_name("alice").is_some_and(|u| u.uid == ALICE);
    if !found {
        println!("skipped: needs root and the users of the test machine");
    }
    found
}

fn alice_directory(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    chown(path, Some(ALICE), Some(ALICE)).unwrap();
}

/// A job of alice, working in a directory of hers.
pub fn alices(node: &Node, script: &str) -> Job {
    let mut job = Job::batch(node, script);
    let home = node.dir.join("alice");
    alice_directory(&home);
    let spec = job.spec();
    spec.cred = Cred {
        uid: ALICE,
        gid: ALICE,
        // The second one she has been taken out of since.
        groups: vec![ALICE, 4242],
    };
    home.to_str().unwrap().clone_into(&mut spec.cwd);
    spec.umask = 0o027;
    job
}

fn a_job_runs_as_its_user_and_reaches_nothing_else() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let secret = ctl.path("secret");
    std::fs::write(&secret, "root's\n").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();

    let script = format!(
        "#!/bin/sh\necho $(id -u) $(id -g) $(id -G) $(umask)\n\
         cat {0} 2>/dev/null || echo denied\necho over 2>/dev/null >> {0} || echo denied\n",
        secret.display()
    );
    let job = alices(&node, &script);
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    // The groups she is in now, as this node knows them.
    let alice = purr_sys::user::by_name("alice").unwrap();
    let mut groups = purr_sys::user::groups_of(&alice);
    groups.sort_unstable();
    let groups: Vec<String> = groups.iter().map(u32::to_string).collect();
    let said = format!("1001 1001 {} 0027\ndenied\ndenied\n", groups.join(" "));
    assert_eq!(read(&job.out()), said);
    let out = std::fs::metadata(job.out()).unwrap();
    assert_eq!(
        (out.uid(), out.gid(), out.mode() & 0o777),
        (ALICE, ALICE, 0o640)
    );

    // A user unknown here keeps the groups of the submission.
    let mut job = alices(&node, "#!/bin/sh\necho $(id -u) $(id -G)\n");
    let spec = job.spec();
    spec.cred = Cred {
        uid: 4321,
        gid: 4321,
        groups: vec![4321, 4242],
    };
    let home = node.dir.join("stranger");
    std::fs::create_dir(&home).unwrap();
    chown(&home, Some(4321), Some(4321)).unwrap();
    home.to_str().unwrap().clone_into(&mut spec.cwd);
    let run = job.launch(&mut node);
    node.report(run);
    assert_eq!(read(&job.out()), "4321 4321 4242\n");

    // A link of hers to a file of root's, as the output file: opened as alice, and refused.
    let mut job = alices(&node, "#!/bin/sh\necho reached\n");
    let trap = node.dir.join("alice/trap");
    std::os::unix::fs::symlink(&secret, &trap).unwrap();
    job.spec().stdio.stdout = Some(trap.to_str().unwrap().to_owned());
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert!(!report.exit.success(), "{report:?}");
    assert_eq!(read(&secret), "root's\n");

    // Nor does a directory of another user's open itself.
    let mut job = alices(&node, "#!/bin/sh\necho reached\n");
    ctl.path("private")
        .to_str()
        .unwrap()
        .clone_into(&mut job.spec().cwd);
    std::fs::create_dir(ctl.path("private")).unwrap();
    std::fs::set_permissions(ctl.path("private"), std::fs::Permissions::from_mode(0o700)).unwrap();
    job.spec().stdio.stdout = Some(node.dir.join("alice/out").to_str().unwrap().to_owned());
    let run = job.launch(&mut node);
    node.report(run);
    let said = read(&node.dir.join("alice/out"));
    assert!(said.contains("going to /tmp instead"), "{said}");
}

/// Root steps into alice's job, or attaches to her `srun`, with its own streams at hand as an
/// old `srun` passes them: her tasks must not get them.
fn another_users_task_never_holds_roots_descriptors() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = alices(&node, "");
    job.script = None;
    job.spec().kind = JobKind::Alloc;
    let run = job.launch(&mut node);
    let asked = request(&job, step("echo hers", &job.work()));
    let mut srun = alices(&node, "");
    srun.script = None;
    srun.spec().kind = JobKind::Run;
    srun.spec().argv = sh("echo hers");
    let interactive = srun.launch(&mut node);
    for knock in [asked, Knock::Attach(interactive)] {
        let (client, streams) = Streams::attach(&node, &knock);
        let outcome = client.finish();
        assert_eq!(outcome.text(false), "hers\n", "relayed: {outcome:?}");
        assert_eq!(read_all(streams.stdout), "", "not handed over");
    }
    node.report(interactive);
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Released(Exit::default()),
    });
    node.report(run);
}

fn device_file(path: PathBuf, minor: u32) -> PathBuf {
    let mode = rustix::fs::Mode::from_raw_mode(0o666);
    let device = rustix::fs::makedev(195, minor);
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &path,
        rustix::fs::FileType::CharacterDevice,
        mode,
        device,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
    path
}

fn cores_are_fenced_and_gpus_of_others_cannot_be_opened() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let params = NodeParams {
        constrain_cores: true,
        constrain_devices: true,
        kill_wait: Span::from_secs(1),
        ..NodeParams::default()
    };
    let setup = Setup {
        params,
        ..Setup::default()
    };
    let mut node = ctl.start("n1", setup);
    let can = node.hello.hardware.enforcement;
    assert!(can.memory && can.cores && can.devices, "{can:?}");
    // Numbers of NVIDIA cards, without a driver: opening one that is allowed finds no card.
    // In /dev, since a temporary file system may refuse devices altogether.
    let file = |minor| PathBuf::from(format!("/dev/purr{}-gpu{minor}", std::process::id()));
    let gpus = [device_file(file(0), 0), device_file(file(1), 1)];
    // A device of another kind that the node hands out one by one, of which it holds none.
    let fpga = device_file(file(2), 2);
    let script = format!(
        "#!/bin/sh\ngrep Cpus_allowed_list /proc/self/status\n\
         cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/../cpuset.cpus\n\
         cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/../pids.max >&2\n\
         (exec 3< {}) 2>&1\n(exec 3< {}) 2>&1\n(exec 3< {}) 2>&1\necho done\n",
        gpus[0].display(),
        gpus[1].display(),
        fpga.display()
    );
    let mut job = alices(&node, &script);
    let errors = node.dir.join("alice/errors");
    job.spec().stdio.stderr = Some(errors.to_str().unwrap().to_owned());
    job.info.gres_names = vec!["gpu".into(), "fpga".into()];
    let device = |kind: &str, file: &Path| DeviceConfig {
        kind: kind.into(),
        model: None,
        file: Some(file.to_str().unwrap().to_owned()),
        units: 1,
        shared_as: None,
    };
    job.info.peers[0].devices = vec![
        device("gpu", &gpus[0]),
        device("gpu", &gpus[1]),
        device("fpga", &fpga),
    ];
    job.alloc()[0].devices = vec![DeviceAlloc {
        kind: GresIdx(0),
        device: 0,
        units: 1,
    }];
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    let most: u64 = read(&errors).trim().parse().unwrap();
    assert!(most >= 4096, "a limit on its processes: {most}");
    let out = read(&job.out());
    let mut lines = out.lines();
    let allowed = lines.next().unwrap().split_whitespace().nth(1).unwrap();
    assert_eq!(
        Some(allowed),
        lines.next(),
        "cpuset and affinity agree: {out}"
    );
    let count: u32 = allowed
        .split(',')
        .map(|range| {
            let (first, last) = range.split_once('-').unwrap_or((range, range));
            last.parse::<u32>().unwrap() - first.parse::<u32>().unwrap() + 1
        })
        .sum();
    assert_eq!(count, core_cpus(&node), "{out}");
    let held = lines.next().unwrap();
    assert!(held.contains("No such device or address"), "{out}");
    for _ in ["the other GPU", "the FPGA"] {
        let other = lines.next().unwrap();
        assert!(other.contains("Operation not permitted"), "{out}");
    }
    assert_eq!(lines.next(), Some("done"), "{out}");
    wait_until("the job's group to go", || {
        !Path::new(&format!("/sys/fs/cgroup/purr/job_{}", run.job)).exists()
    });
    for file in gpus.into_iter().chain([fpga]) {
        std::fs::remove_file(file).unwrap();
    }
}

/// Runs `purr adopt` as `pam_exec` would for a login of `user` whose shell is `pid`, and
/// returns how it ended and what it told the user.
fn adopt(node: &Node, user: &str, pid: u32, more: &[&str], run_as: u32) -> (ExitStatus, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .arg("adopt")
        .arg(format!("run_dir={}", node.run_dir().display()))
        .arg(format!("pid={pid}"))
        .args(more)
        .uid(run_as)
        .env_clear()
        .envs([("PAM_USER", user), ("PAM_SERVICE", "sshd")])
        .env("PAM_TYPE", "account")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status,
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// Somebody with a job on the node logs in: the session joins the job and goes with it.
fn a_login_becomes_part_of_its_users_job_and_ends_with_it() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = format!("#!/bin/bash\nexec 3<>/dev/tcp/127.0.0.1/{port}\nsleep 60\n");
    let job = alices(&node, &script);
    let run = job.launch(&mut node);
    let (held, from) = listener.accept().unwrap();
    let to = held.local_addr().unwrap();

    // The job is found by the connection it holds.
    let asked = |knock| Client::knock(&node, &knock, &[]).next();
    let holder = asked(Knock::Holder { from, to });
    assert_eq!(holder, Some(FromStep::Holder(Some(run.job))));
    let nobody = asked(Knock::Holder { from: to, to: from });
    assert_eq!(nobody, Some(FromStep::Holder(None)));
    // Nobody has the shepherd take in itself, or the first process.
    for pid in [0, 1] {
        let refused = asked(Knock::Adopt { job: run.job, pid });
        assert!(matches!(refused, Some(FromStep::Refused(_))), "{refused:?}");
    }

    let mut login = Command::new("sleep").arg("60").spawn().unwrap();
    // Who is not root is told nothing and takes nothing in.
    let (status, said) = adopt(
        &node,
        "alice",
        login.id(),
        &["action_generic_failure=deny"],
        ALICE,
    );
    assert!(
        !status.success() && said.contains("denied"),
        "{status:?}: {said}"
    );
    let (status, said) = adopt(&node, "alice", login.id(), &[], 0);
    assert!(status.success(), "{status:?}: {said}");
    let group = read(Path::new(&format!("/proc/{}/cgroup", login.id())));
    assert!(group.trim_end().ends_with("/extern"), "{group}");
    assert!(group.contains(&format!("job_{}", run.job)), "{group}");
    let (status, said) = adopt(&node, "bob", login.id(), &[], 0);
    assert!(!status.success(), "{said}");
    assert!(
        said.contains("you have no active jobs on this node"),
        "{said}"
    );
    let (status, _) = adopt(&node, "bob", login.id(), &["warn_only"], 0);
    assert!(status.success());

    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    node.report(run);
    assert_eq!(login.wait().unwrap().signal(), Some(libc::SIGKILL));
    let (status, _) = adopt(&node, "alice", std::process::id(), &[], 0);
    assert!(!status.success());
}

/// A login waits for the answer, so root's questions find room however many others wait.
fn root_is_heard_past_a_full_waiting_room() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let node = ctl.node("n1");
    let socket = paths::node(&node.run_dir());
    let _waiting: Vec<UnixStream> = (0..300)
        .map(|_| UnixStream::connect(&socket).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    let answer = Client::knock(&node, &Knock::Residents(ALICE), &[]).next();
    assert_eq!(answer, Some(FromStep::Residents(Vec::new())));
}
