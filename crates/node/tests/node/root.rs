//! What takes root: running as another user, cpuset, the device filter and the cgroups of a
//! daemon that has the whole machine. These run in the test virtual machine (`tests/vm`),
//! which has the users alice and bob, and are skipped elsewhere.

use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};

use purr_core::cluster::{DeviceConfig, NodeParams};
use purr_core::ids::GresIdx;
use purr_core::job::{DeviceAlloc, EndCause, Exit, NodeEnd};
use purr_core::msg::CtlMsg;
use purr_core::spec::{Cred, JobKind};
use purr_core::step::Knock;
use purr_core::time::Span;

use crate::fixture::{
    Ctl, Job, Node, Setup, Streams, core_cpus, read, read_all, request, sh, step, wait_until,
};

tests!(
    a_job_runs_as_its_user_and_reaches_nothing_else,
    cores_are_fenced_and_gpus_of_others_cannot_be_opened,
    another_users_task_never_holds_roots_descriptors,
);

pub const ALICE: u32 = 1001;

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
