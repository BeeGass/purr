//! Tests that start real processes: their files, limits, cgroup and prolog, and what they report.

use super::*;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

fn shell<'a>(script: &str, stdio: [Stream<'a>; 3]) -> Command<'a> {
    Command {
        program: vec![c("/bin/sh")],
        args: vec![c("sh"), c("-c"), c(script)],
        env: vec![c("PATH=/usr/bin:/bin"), c("TASK="), c("TMPDIR=/proc/nope")],
        dir: c("/"),
        stdio,
        user: None,
        umask: 0o027,
        // Resource 7 is the number of open files, here as on the wire.
        limits: vec![(7, 64)],
        cpus: Vec::new(),
        memory: None,
        niceness: None,
        cgroup: None,
        terminal: false,
        pid_entry: Some(1),
        tmp_entry: Some(2),
        no_dir_message: b"cannot enter it: ".to_vec(),
        exec_message: b"cannot start it: ".to_vec(),
        read_back: false,
        view: None,
        prolog: None,
        user_prolog: None,
        announce: None,
        keep: None,
    }
}

/// Runs a command to its end and returns what it reported.
fn run(cmd: &Command<'_>) -> (Vec<Note>, u8) {
    let child = spawn(cmd).unwrap();
    let mut seen = Vec::new();
    while notes(&child.status, true, &mut seen).unwrap() {}
    let exit = loop {
        if let Some(x) = crate::process::reap(child.pid).unwrap() {
            break x;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    (seen, exit.code)
}

fn null() -> Stream<'static> {
    Stream::Read(c("/dev/null"))
}

#[test]
fn without_clone3_the_child_enters_its_cgroup_itself() {
    let dir = tempfile::tempdir().unwrap();
    let procs = dir.path().join("cgroup.procs");
    std::fs::write(&procs, "").unwrap();
    let cgroup = std::fs::File::open(dir.path()).unwrap();
    let mut cmd = shell("exit 4", [null(), null(), null()]);
    cmd.cgroup = Some(cgroup.as_fd());
    let child = start(&cmd, clone).unwrap();
    let mut seen = Vec::new();
    while notes(&child.status, true, &mut seen).unwrap() {}
    assert!(matches!(seen.last(), Some(Note::Opened)), "{seen:?}");
    rustix::event::poll(
        &mut [rustix::event::PollFd::new(
            &child.pidfd,
            rustix::event::PollFlags::IN,
        )],
        None,
    )
    .unwrap();
    assert_eq!(crate::process::reap(child.pid).unwrap().unwrap().code, 4);
    assert_eq!(std::fs::read_to_string(&procs).unwrap(), "0");

    std::fs::remove_file(&procs).unwrap();
    let child = start(&cmd, clone).unwrap();
    while notes(&child.status, true, &mut seen).unwrap() {}
    let last = seen.last();
    assert!(
        matches!(last, Some(Note::Failed(Stage::Cgroup, _))),
        "{seen:?}"
    );
}

#[test]
fn output_in_a_file_is_opened_again_for_reading() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let file = |path: &std::path::Path| Stream::Write {
        path: CString::new(path.as_os_str().as_bytes()).unwrap(),
        truncate: false,
        dirs: Vec::new(),
        through: None,
    };
    let readable = |seen: Vec<Note>| {
        seen.into_iter().find_map(|n| match n {
            Note::Readable(fd) => Some(std::fs::File::from(fd)),
            Note::Stdout(_) | Note::Stderr(_) | Note::Opened | Note::Failed(_, _) => None,
        })
    };
    std::fs::write(&out, "before\n").unwrap();
    let mut cmd = shell("echo said", [null(), file(&out), Stream::Stdout]);
    cmd.read_back = true;
    let mut text = String::new();
    let mut back = readable(run(&cmd).0).expect("a regular file");
    back.read_to_string(&mut text).unwrap();
    assert_eq!(text, "before\nsaid\n");
    // Without being asked, nothing is opened again.
    cmd.read_back = false;
    assert!(readable(run(&cmd).0).is_none());

    cmd.read_back = true;
    cmd.stdio[1] = file(std::path::Path::new("/dev/null"));
    assert!(readable(run(&cmd).0).is_none(), "not a regular file");

    // What may be written but not read stays unread. Root may read anything.
    if rustix::process::geteuid().is_root() {
        return;
    }
    let secret = dir.path().join("secret");
    std::fs::write(&secret, "").unwrap();
    std::fs::set_permissions(&secret, std::os::unix::fs::PermissionsExt::from_mode(0o200)).unwrap();
    cmd.stdio[1] = file(&secret);
    let (seen, code) = run(&cmd);
    assert_eq!(code, 0);
    assert!(readable(seen).is_none());
}

#[test]
fn files_are_opened_the_environment_filled_in_and_limits_applied() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("a/b/out");
    let path = |p: &std::path::Path| CString::new(p.as_os_str().as_bytes()).unwrap();
    let file = Stream::Write {
        path: path(&out),
        truncate: true,
        dirs: vec![path(&dir.path().join("a")), path(&dir.path().join("a/b"))],
        through: None,
    };
    let script = "echo $TASK $$ $TMPDIR; umask; ulimit -n; ps -o sid= -p $$; echo err >&2";
    let (seen, code) = run(&shell(script, [null(), file, Stream::Stdout]));
    assert_eq!(code, 0);
    assert!(seen.iter().any(|n| matches!(n, Note::Stdout(_))));
    assert!(seen.iter().any(|n| matches!(n, Note::Stderr(_))));
    assert!(seen.iter().any(|n| matches!(n, Note::Opened)));
    let text = std::fs::read_to_string(out).unwrap();
    let mut lines = text.lines();
    let first: Vec<&str> = lines.next().unwrap().split(' ').collect();
    assert_eq!(first[0], first[1], "the pid was filled in");
    assert_eq!(first[2], "/tmp", "an unusable TMPDIR is replaced");
    assert_eq!(lines.next(), Some("0027"));
    assert_eq!(lines.next(), Some("64"));
    assert_eq!(
        lines.next().unwrap().trim(),
        first[1],
        "a session of its own"
    );
    assert_eq!(lines.next(), Some("err"));
}

#[test]
fn descriptors_are_passed_and_a_missing_directory_and_program_are_reported() {
    let (mut read, write) = std::io::pipe().unwrap();
    let mut cmd = shell("pwd", [null(), Stream::Fd(write.as_fd()), Stream::Stdout]);
    cmd.dir = c("/no/such/place");
    assert_eq!(run(&cmd).1, 0);
    cmd.program = vec![c("/no/such/program")];
    let (seen, code) = run(&cmd);
    assert_eq!(code, 2, "the exit code is the error number");
    let failed =
        |n: &Note| matches!(n, Note::Failed(Stage::Exec, e) if e.kind() == io::ErrorKind::NotFound);
    assert!(seen.iter().any(failed), "{seen:?}");
    drop(cmd);
    drop(write);
    let mut text = String::new();
    read.read_to_string(&mut text).unwrap();
    let cannot = "cannot enter it: No such file or directory: going to /tmp instead\n";
    let missing = "cannot start it: No such file or directory\n";
    assert_eq!(text, format!("{cannot}/tmp\n{cannot}{missing}"));
}

#[test]
fn a_prolog_changes_the_environment_and_speaks() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("prolog");
    let said = "#!/bin/sh\n\
                read input && echo \"print it read $input\"\n\
                echo \"print for pid $PID and $KEPT\"\n\
                echo \"export ADDED=a b=c\"\n\
                echo \"export KEPT=changed\"\n\
                echo unset DROPPED\n\
                echo unset NEVER_THERE\n\
                echo noise\n\
                echo export =nameless\n\
                printf 'export LAST=no newline'\n\
                exit 3\n";
    // A child writes it: a descriptor open for writing, which a fork of another test would
    // copy, keeps the file from being run.
    let mut writer = std::process::Command::new("/bin/sh")
        .args(["-c", "cat >\"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(&script)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = writer.stdin.take().unwrap();
    std::io::Write::write_all(&mut input, said.as_bytes()).unwrap();
    drop(input);
    assert!(writer.wait().unwrap().success());
    let program = CString::new(script.as_os_str().as_bytes()).unwrap();
    let (mut read, write) = std::io::pipe().unwrap();
    let (mut input, feed) = std::io::pipe().unwrap();
    std::io::Write::write_all(&mut &feed, b"mine\n").unwrap();
    drop(feed);
    let show = "echo \"$$ [$ADDED] [$KEPT] [${DROPPED-unset}] [$LAST] [$DROPPEDX]\"; cat";
    let mut cmd = shell(
        show,
        [
            Stream::Fd(input.as_fd()),
            Stream::Fd(write.as_fd()),
            Stream::Stdout,
        ],
    );
    cmd.env = vec![
        c("PATH=/usr/bin:/bin"),
        c("PID="),
        c("KEPT=old"),
        c("DROPPED=x"),
        c("DROPPEDX=stays"),
    ];
    cmd.pid_entry = Some(1);
    cmd.tmp_entry = None;
    cmd.prolog = Some(&program);
    assert_eq!(run(&cmd).1, 0);
    drop(cmd);
    drop(write);
    let mut text = String::new();
    read.read_to_string(&mut text).unwrap();
    let mut lines = text.lines();
    let first = lines.next().unwrap();
    let pid = first
        .strip_prefix("for pid ")
        .and_then(|l| l.strip_suffix(" and old"));
    let pid = pid.unwrap_or_else(|| panic!("{text}"));
    let shown = format!("{pid} [a b=c] [changed] [unset] [no newline] [stays]");
    assert_eq!(lines.next(), Some(&shown[..]), "{text}");
    // The input is the program's, not the prolog's.
    assert_eq!(lines.next(), Some("mine"));
    assert_eq!(lines.next(), None, "{text}");
    let mut left = String::new();
    input.read_to_string(&mut left).unwrap();
    assert_eq!(left, "");
}

#[test]
fn a_refused_cpu_mask_is_reported_before_the_program_runs() {
    let mut cmd = shell("exit 7", [null(), null(), null()]);
    cmd.cpus = vec![65_535];
    let (seen, code) = run(&cmd);
    assert_eq!(code, 1);
    assert!(
        matches!(seen.last(), Some(Note::Failed(Stage::CpuBind, _))),
        "{seen:?}"
    );
}

#[test]
fn numa_policy_is_applied_only_to_the_child_or_reports_a_kernel_refusal() {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let Some(first) = status
        .lines()
        .find_map(|l| l.strip_prefix("Mems_allowed_list:"))
    else {
        return;
    };
    let node = first
        .trim()
        .split(['-', ','])
        .next()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let before = std::fs::read_to_string("/proc/self/numa_maps").unwrap_or_default();
    let policy = |s: &str| s.split_whitespace().nth(1).unwrap_or_default().to_owned();
    for (how, expected) in [
        (MemoryPolicy::Bind(vec![node]), format!("bind:{node}")),
        (MemoryPolicy::Prefer(node), format!("prefer:{node}")),
        (MemoryPolicy::Local, "local".into()),
    ] {
        let (mut read, write) = std::io::pipe().unwrap();
        let mut cmd = shell(
            "head -1 /proc/self/numa_maps",
            [null(), Stream::Fd(write.as_fd()), Stream::Stdout],
        );
        cmd.memory = Some(how);
        let (seen, code) = run(&cmd);
        if let Some(Note::Failed(Stage::MemBind, e)) = seen.last()
            && matches!(e.raw_os_error(), Some(libc::EPERM | libc::ENOSYS))
        {
            assert_eq!(code, 1);
            println!("skipped: kernel refused NUMA memory policy: {e}");
            return;
        }
        assert_eq!(code, 0, "{seen:?}");
        drop(cmd);
        drop(write);
        let mut text = String::new();
        read.read_to_string(&mut text).unwrap();
        assert_eq!(policy(&text), expected, "{text}");
    }
    let after = std::fs::read_to_string("/proc/self/numa_maps").unwrap_or_default();
    assert_eq!(policy(&before), policy(&after));
}

#[test]
fn numa_masks_use_native_words_and_reject_invalid_numbers() {
    let width = usize::BITS as usize;
    let (_, mask) = MemoryPolicy::Bind(vec![1, width - 1, width + 1])
        .prepare()
        .unwrap();
    assert_eq!(mask, [2 | (1 << (width - 1)), 2]);
    assert!(MemoryPolicy::Bind(vec![]).prepare().is_err());
    assert!(MemoryPolicy::Prefer(usize::MAX).prepare().is_err());
}

#[test]
fn niceness_is_taken_and_the_pid_announced() {
    let (mut read, write) = std::io::pipe().unwrap();
    // `nice` without arguments prints what it runs with.
    let script = "echo $$; nice";
    let mut cmd = shell(script, [null(), Stream::Fd(write.as_fd()), Stream::Stdout]);
    cmd.niceness = Some(19);
    cmd.announce = Some([b"pid ".to_vec(), b" here\n".to_vec()]);
    assert_eq!(run(&cmd).1, 0);
    drop(cmd);
    drop(write);
    let mut text = String::new();
    read.read_to_string(&mut text).unwrap();
    let pid = text.lines().nth(1).unwrap().to_owned();
    assert_eq!(text, format!("pid {pid} here\n{pid}\n19\n"));
}

/// Another thread may hold a lock of the C library at the fork, as `posix_spawn` holds the
/// one of `abort`, which the child must therefore never take.
#[test]
fn a_child_never_waits_for_a_lock_that_another_thread_held() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                    // spin-bounded: test loop terminates when main thread sets `stop` after <=500 iterations
                    std::process::Command::new("true").status().unwrap();
                }
            });
        }
        let hung = (0..500).find(|_| {
            let child = spawn(&shell("true", [null(), null(), null()])).unwrap();
            let exited = rustix::event::PollFlags::IN;
            let mut poll = [rustix::event::PollFd::new(&child.pidfd, exited)];
            let patience = rustix::time::Timespec {
                tv_sec: 10,
                tv_nsec: 0,
            };
            let done = rustix::event::poll(&mut poll, Some(&patience)).unwrap() > 0;
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort test cleanup SIGKILL; child may have already exited before reap
            let _ = crate::process::kill(child.pid as i32, libc::SIGKILL);
            while crate::process::reap(child.pid).unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
            !done
        });
        stop.store(true, Ordering::Relaxed);
        assert_eq!(hung, None, "a child hung");
    });
}

#[test]
fn a_file_that_cannot_be_opened_is_reported() {
    let file = Stream::Write {
        path: c("/proc/version/x"),
        truncate: false,
        dirs: Vec::new(),
        through: None,
    };
    let (seen, code) = run(&shell("true", [null(), file, Stream::Stdout]));
    assert_eq!(code, 1);
    assert!(
        seen.iter()
            .any(|n| matches!(n, Note::Failed(Stage::Stdout, _))),
        "{seen:?}"
    );
}

#[test]
fn a_kept_descriptor_is_the_programs_and_no_other_is() {
    let (mut read, kept) = std::io::pipe().unwrap();
    let (_read, other) = std::io::pipe().unwrap();
    // The number is the same on both sides. A descriptor that is not kept is closed.
    let script = format!(
        "echo kept > /proc/self/fd/{}; [ -e /proc/self/fd/{} ] && exit 2; exit 1",
        kept.as_raw_fd(),
        other.as_raw_fd()
    );
    let mut cmd = shell(&script, [null(), null(), null()]);
    cmd.keep = Some(kept.as_fd());
    assert_eq!(run(&cmd).1, 1);
    drop(cmd);
    drop(kept);
    let mut said = String::new();
    read.read_to_string(&mut said).unwrap();
    assert_eq!(said, "kept\n");
}
