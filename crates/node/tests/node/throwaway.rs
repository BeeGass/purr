//! `--throwaway`: what a job writes into its working directory is gone when it ends. A view
//! takes root or a user namespace; where neither is to be had, the job says why.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, chown};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use purr_core::job::{EndCause, Exit, NodeEnd};
use purr_core::msg::CtlMsg;
use purr_core::spec::JobKind;

use crate::fixture::{Client, Ctl, Job, Node, line_of, read, request, step, wait_until};
use crate::root::{ALICE, alices, root_with_users};

tests!(
    private_tmp_fails_closed_when_its_base_is_unavailable,
    private_tmp_is_shared_by_steps_and_gone_after_the_job,
    private_tmp_and_a_throwaway_overlay_compose,
    private_tmp_and_shared_memory_use_one_space_limit,
    private_tmp_disappears_when_the_shepherd_dies,
    what_a_throwaway_job_writes_is_gone_with_it,
    another_users_view_shows_no_more_than_she_may_see,
    the_steps_of_a_throwaway_job_share_one_view,
    where_views_are_not_to_be_had_the_job_says_why,
    what_is_written_takes_the_memory_of_the_job,
    a_filesystem_below_the_directory_is_refused,
    nothing_of_a_view_is_left_when_its_shepherd_is_killed,
    a_view_forbids_what_must_not_come_from_the_filesystem_below,
    opt_in_tmpfs_wipe_clears_scratch_without_following_symlinks,
);

fn private_node(ctl: &Ctl, policy: purr_core::cluster::PrivateTmp) -> Node {
    let mut setup = crate::fixture::Setup::default();
    setup.params.private_tmp = Some(policy);
    ctl.start("n1", setup)
}

fn private_tmp_fails_closed_when_its_base_is_unavailable() {
    let ctl = Ctl::new();
    let mut node = private_node(
        &ctl,
        purr_core::cluster::PrivateTmp {
            base: Some(ctl.path("absent").to_str().unwrap().into()),
            ..Default::default()
        },
    );
    let job = Job::batch(&node, "#!/bin/sh\necho leaked > ran\n");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadJob, "{report:?}");
    assert!(
        report
            .note
            .as_deref()
            .is_some_and(|s| s.contains("private temporary")),
        "{report:?}"
    );
    assert!(!job.work().join("ran").exists());
}

fn private_tmp_is_shared_by_steps_and_gone_after_the_job() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::in_dir(Path::new("/run"));
    let base = ctl.path("base");
    let policy = purr_core::cluster::PrivateTmp {
        base: Some(base.to_str().unwrap().into()),
        auto_base: true,
        shm: true,
        var_tmp: true,
    };
    let mut node = private_node(&ctl, policy);
    let name = format!("purr-{}", crate::fixture::job_id());
    let file = Path::new("/tmp").join(&name);
    std::fs::write(&file, "outside\n").unwrap();
    let work = |node: &Node| {
        let mut job = alices(node, "");
        job.spec().kind = JobKind::Alloc;
        job.script = None;
        job
    };
    let one = work(&node);
    let two = work(&node);
    one.launch(&mut node);
    two.launch(&mut node);
    let invoke = |job: &Job, script: &str, output: Option<String>| {
        let mut spec = step(script, &job.work());
        spec.env
            .extend_from_slice(b"TMPDIR=/var/lib\0TEMP=/var/lib\0TMP=/var/lib\0");
        spec.stdio.stdout = output;
        let result = Client::knock(&node, &request(job, spec), &[]).finish();
        assert_eq!(
            result.ended,
            Some((Exit::default(), NodeEnd::Ended)),
            "{result:?}"
        );
        result.text(false)
    };
    let write = format!(
        "set -e; echo $TMPDIR $TMP $TEMP; test ! -e /tmp/{name}; \
         for dir in /tmp /dev/shm /var/tmp; do echo $dir > $dir/{name}; stat -c '%u %a' $dir; done; readlink /proc/self/ns/mnt"
    );
    let said = invoke(&one, &write, None);
    let names: Vec<_> = said.lines().collect();
    assert_eq!(
        &names[..4],
        ["/tmp /tmp /tmp", "1001 700", "1001 700", "1001 700"]
    );
    let ns = PathBuf::from(names[4]);
    assert!(held(&ns));
    let check = format!("cat /tmp/{name} /dev/shm/{name} /var/tmp/{name}");
    assert_eq!(invoke(&one, &check, None), "/tmp\n/dev/shm\n/var/tmp\n");
    let other = format!(
        "test ! -e /tmp/{name} && test ! -e /dev/shm/{name} && test ! -e /var/tmp/{name} && echo isolated"
    );
    assert_eq!(invoke(&two, &other, None), "isolated\n");
    // An explicitly named output must also be opened inside the namespace.
    invoke(&two, "echo private", Some(file.display().to_string()));
    assert_eq!(invoke(&two, &format!("cat /tmp/{name}"), None), "private\n");
    assert_eq!(read(&file), "outside\n");
    for job in [&one, &two] {
        node.send(&CtlMsg::End {
            run: job.run(),
            cause: EndCause::Released(Exit::default()),
        });
        assert_eq!(node.report(job.run()).end, NodeEnd::Ended);
    }
    wait_until("private namespace cleanup", || !held(&ns));
    assert_eq!(std::fs::read_dir(base).unwrap().count(), 0);
    assert_eq!(read(&file), "outside\n");
    std::fs::remove_file(file).unwrap();
}

fn private_tmp_and_a_throwaway_overlay_compose() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::in_dir(Path::new("/run"));
    let mut node = private_node(&ctl, purr_core::cluster::PrivateTmp::default());
    let mut job = alices(
        &node,
        "#!/bin/sh\nset -e\necho private > /tmp/inside\necho overlay > here\ncat /tmp/inside here\necho $TMPDIR\n",
    );
    job.spec().throwaway = true;
    job.env.extend_from_slice(b"TMPDIR=/var/tmp\0");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.exit, Exit::default(), "{report:?}");
    assert_eq!(read(&job.out()), "private\noverlay\n/tmp\n");
    assert!(!job.work().join("here").exists());
    assert!(!Path::new("/tmp/inside").exists());
}

fn private_tmp_and_shared_memory_use_one_space_limit() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::in_dir(Path::new("/run"));
    let mut node = private_node(&ctl, purr_core::cluster::PrivateTmp::default());
    let mut job = alices(
        &node,
        "#!/bin/sh\nset -e\n\
         dd if=/dev/zero of=/tmp/part bs=1M count=5 status=none\n\
         dd if=/dev/zero of=/dev/shm/other bs=1M count=5 2>&1 | grep -o 'No space left on device'\n",
    );
    job.alloc()[0].mem_mb = 8;
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.exit, Exit::default(), "{report:?}");
    assert_eq!(read(&job.out()), "No space left on device\n");
}

fn private_tmp_disappears_when_the_shepherd_dies() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::in_dir(Path::new("/run"));
    let mut node = private_node(&ctl, purr_core::cluster::PrivateTmp::default());
    let job = alices(
        &node,
        "#!/bin/sh\nset -e\necho scratch > /tmp/left-behind\necho $$\nexec sleep 60\n",
    );
    let run = job.launch(&mut node);
    let pid: u32 = line_of(&job.out()).parse().unwrap();
    let ns = std::fs::read_link(format!("/proc/{pid}/ns/mnt")).unwrap();
    assert!(held(&ns));
    purr_sys::process::kill(node.shepherd(run) as i32, libc::SIGKILL).unwrap();
    node.report(run);
    wait_until("private namespace cleanup", || !held(&ns));
    assert!(!Path::new("/tmp/left-behind").exists());
}

/// True where this process can make a view: as root, or if it may make a user namespace.
fn views() -> bool {
    static POSSIBLE: LazyLock<bool> = LazyLock::new(|| {
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let cwd = CString::new(dir.path().as_os_str().as_bytes()).unwrap();
        purr_sys::view::make(&cwd, &scratch, 1 << 20, None).is_ok()
    });
    if !*POSSIBLE {
        println!("skipped: needs root or user namespaces");
    }
    *POSSIBLE
}

fn throwaway(node: &Node, script: &str) -> Job {
    let mut job = Job::batch(node, script);
    job.spec().throwaway = true;
    job
}

fn what_a_throwaway_job_writes_is_gone_with_it() {
    if !views() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let script = "#!/bin/sh\n\
        cat kept\n\
        echo new > kept\n\
        rm doomed\n\
        mkdir made && echo x > made/x\n\
        cat kept made/x\n\
        ls -d doomed kept made 2>/dev/null || true\n";
    let mut job = throwaway(&node, script);
    job.spec().tail = 4096;
    let work = job.work();
    std::fs::write(work.join("kept"), "old\n").unwrap();
    std::fs::write(work.join("doomed"), "").unwrap();
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(
        (report.end, report.exit),
        (NodeEnd::Ended, Exit::default()),
        "{report:?}"
    );
    let said = "old\nnew\nx\nkept\nmade\n";
    assert_eq!(read(&job.out()), said, "the output file is the real one");
    assert_eq!(report.tail.unwrap().text, said.as_bytes());
    assert_eq!(read(&work.join("kept")), "old\n");
    assert!(work.join("doomed").exists() && !work.join("made").exists());

    // An output file named relative to the directory, with a directory to make for it.
    let mut job = throwaway(&node, "#!/bin/sh\necho there\necho gone > gone.txt\n");
    job.spec().stdio.stdout = Some("logs/o.txt".into());
    let run = job.launch(&mut node);
    assert_eq!(node.report(run).end, NodeEnd::Ended);
    assert_eq!(read(&job.work().join("logs/o.txt")), "there\n");
    assert!(!job.work().join("gone.txt").exists());
}

fn another_users_view_shows_no_more_than_she_may_see() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let script = "#!/bin/sh\n\
        echo mine > mine && stat -c %U mine\n\
        echo more >> ours && stat -c '%U %a' ours && cat ours\n";
    let mut job = alices(&node, script);
    job.spec().throwaway = true;
    // A file of root's that she may write: its copy keeps root as its owner.
    let ours = job.work().join("ours");
    std::fs::write(&ours, "theirs\n").unwrap();
    chown(&ours, Some(0), Some(ALICE)).unwrap();
    std::fs::set_permissions(&ours, std::fs::Permissions::from_mode(0o664)).unwrap();
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(
        read(&job.out()),
        "alice\nroot 664\ntheirs\nmore\n",
        "{report:?}"
    );
    assert_eq!(read(&ours), "theirs\n");
    assert!(!job.work().join("mine").exists());
    assert_eq!(std::fs::metadata(job.out()).unwrap().uid(), ALICE);

    // A directory of hers behind one that only root may search.
    let closed = node.dir.join("closed");
    std::fs::create_dir_all(closed.join("inside")).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    chown(closed.join("inside"), Some(ALICE), Some(ALICE)).unwrap();
    let mut job = alices(&node, "#!/bin/sh\nls\n");
    job.spec().throwaway = true;
    closed
        .join("inside")
        .to_str()
        .unwrap()
        .clone_into(&mut job.spec().cwd);
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadJob, "{report:?}");
    let note = report.note.unwrap_or_default();
    assert!(
        note.ends_with("cannot enter it: Permission denied"),
        "{note}"
    );
}

fn the_steps_of_a_throwaway_job_share_one_view() {
    if !views() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::new(&node, JobKind::Alloc);
    job.spec().throwaway = true;
    let work = job.work();
    job.launch(&mut node);
    let ask = |command| Client::knock(&node, &request(&job, step(command, &work)), &[]).finish();
    let first = ask("echo first > shared");
    assert_eq!(first.ended.map(|e| e.0), Some(Exit::default()), "{first:?}");
    assert_eq!(ask("cat shared").text(false), "first\n");
    node.send(&CtlMsg::End {
        run: job.run(),
        cause: EndCause::Released(Exit::default()),
    });
    node.report(job.run());
    assert!(!work.join("shared").exists());
}

fn where_views_are_not_to_be_had_the_job_says_why() {
    if views() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = throwaway(&node, "#!/bin/sh\necho ran > ran\n");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadJob, "{report:?}");
    let note = report.note.unwrap_or_default();
    assert!(
        note.contains("no throwaway view of ") && note.contains("user namespaces are not allowed"),
        "{note}"
    );
    assert!(!job.work().join("ran").exists() && !job.out().exists());
}

fn what_is_written_takes_the_memory_of_the_job() {
    if !views() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    // Twice the job's memory does not fit.
    let script = "#!/bin/sh\n\
        dd if=/dev/zero of=half bs=1M count=50 status=none && echo half\n\
        dd if=/dev/zero of=double bs=1M count=200 2>&1 | grep -o 'No space left on device'\n";
    let mut job = throwaway(&node, script);
    job.alloc()[0].mem_mb = 100;
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(
        read(&job.out()),
        "half\nNo space left on device\n",
        "{report:?}"
    );
    // Where the job has a cgroup, what it wrote counts there.
    if node.hello.hardware.enforcement.memory {
        assert!(report.usage.mem_peak_kb > 90_000, "{:?}", report.usage);
    }
}

fn mount(args: &[&str], target: &Path) {
    let status = Command::new("mount").args(args).arg(target).status();
    assert!(status.unwrap().success(), "mount {args:?}");
}

fn a_filesystem_below_the_directory_is_refused() {
    if !rustix::process::geteuid().is_root() {
        println!("skipped: needs root to mount");
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = throwaway(&node, "#!/bin/sh\necho ran\n");
    let below = job.work().join("below");
    std::fs::create_dir(&below).unwrap();
    mount(&["-t", "tmpfs", "none"], &below);
    let run = job.launch(&mut node);
    let report = node.report(run);
    let status = Command::new("umount").arg(&below).status();
    assert!(status.unwrap().success());
    assert_eq!(report.end, NodeEnd::BadJob, "{report:?}");
    let note = report.note.unwrap_or_default();
    let point = below.display();
    assert!(
        note.ends_with(&format!("{point} is mounted below it")),
        "{note}"
    );
}

/// An overlay knows nothing of the flags of the filesystem below it, so the view has them
/// itself: a program that is suid root there, as another host of a shared filesystem may have
/// made one, gains nothing, a device node opens nothing, and nothing runs where nothing may.
fn a_view_forbids_what_must_not_come_from_the_filesystem_below() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    for option in ["nosuid", "noexec"] {
        let dir = node.dir.join(option);
        std::fs::create_dir(&dir).unwrap();
        mount(&["-t", "tmpfs", "-o", option, "none"], &dir);
        chown(&dir, Some(ALICE), Some(ALICE)).unwrap();
        std::fs::copy("/usr/bin/id", dir.join("id")).unwrap();
        let suid = std::fs::Permissions::from_mode(0o4755);
        std::fs::set_permissions(dir.join("id"), suid).unwrap();
        let mut device = Command::new("mknod");
        device.args(["-m", "666"]).arg(dir.join("null"));
        assert!(device.args(["c", "1", "3"]).status().unwrap().success());
        let mut job = alices(&node, "#!/bin/sh\n./id -u\ncat ./null && echo read\n");
        job.spec().throwaway = true;
        dir.to_str().unwrap().clone_into(&mut job.spec().cwd);
        let run = job.launch(&mut node);
        let report = node.report(run);
        let out = read(&job.out());
        let status = Command::new("umount").arg(&dir).status();
        assert!(status.unwrap().success());
        if option == "nosuid" {
            assert!(out.starts_with("1001\n"), "{out} {report:?}");
        } else {
            assert!(out.contains("./id: Permission denied"), "{out} {report:?}");
        }
        assert!(out.contains("./null: Permission denied"), "{out}");
    }
}

/// True if a process or a descriptor still holds the mount namespace of this name.
fn held(namespace: &PathBuf) -> bool {
    let processes = std::fs::read_dir("/proc").unwrap().flatten();
    processes.into_iter().any(|p| {
        let dir = p.path();
        let inside = std::fs::read_link(dir.join("ns/mnt")).is_ok_and(|n| n == *namespace);
        let descriptors = std::fs::read_dir(dir.join("fd"))
            .into_iter()
            .flatten()
            .flatten();
        inside
            || descriptors
                .into_iter()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|n| n == *namespace))
    })
}

fn nothing_of_a_view_is_left_when_its_shepherd_is_killed() {
    if !views() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    // The script becomes the sleeper, which dies with its shepherd; without a cgroup, what a
    // killed shepherd leaves behind goes on, and keeps its view.
    let job = throwaway(&node, "#!/bin/sh\necho x > made\necho $$\nexec sleep 60\n");
    let run = job.launch(&mut node);
    let script: u32 = line_of(&job.out()).parse().unwrap();
    let namespace = std::fs::read_link(format!("/proc/{script}/ns/mnt")).unwrap();
    assert!(held(&namespace));
    let shepherd = node.shepherd(run);
    purr_sys::process::kill(shepherd as i32, libc::SIGKILL).unwrap();
    node.report(run);
    wait_until("the view to be gone", || !held(&namespace));
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(!mounts.contains(node.spool(run).to_str().unwrap()));
    assert!(!job.work().join("made").exists());
}

fn opt_in_tmpfs_wipe_clears_scratch_without_following_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let scratch = root.path().join("scratch");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(scratch.join("nested")).unwrap();
    std::fs::write(&outside, b"outside-sentinel").unwrap();
    std::fs::write(scratch.join("nested/secret"), vec![0x5a_u8; 8192]).unwrap();
    let sparse = std::fs::File::create(scratch.join("sparse")).unwrap();
    sparse.set_len(32 << 20).unwrap();
    drop(sparse);
    std::os::unix::fs::symlink(&outside, scratch.join("escape")).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        scratch.join("fifo"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    let tmp = purr_sys::view::Temporary {
        base: &scratch,
        shm: true,
        var_tmp: false,
    };
    let wiped = tmp.wipe_scratch().unwrap();
    assert!((8192..(1 << 20)).contains(&wiped), "wiped {wiped}");
    assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
    assert_eq!(read(&outside), "outside-sentinel");
}
