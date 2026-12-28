//! The part of `purr stacks` that runs on each node of the job, as a step of it: it finds the
//! processes of the job there and says where each stands. It only reads, and stops nothing.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use rustix::process::{Pid, Signal};

use super::report::{Process, Record, Waits};

/// How long reading about a process may take: what a hanging one holds can keep a reader
/// waiting with it.
const READ: Duration = Duration::from_secs(2);
/// How long py-spy may take.
const PY_SPY: Duration = Duration::from_secs(10);
/// Of each node; more say little more.
const MOST_PROCESSES: usize = 2048;
/// Bytes of a command line and of the Python stacks of a process, so that a line stays short.
const MOST_COMMAND: usize = 1024;
const MOST_PYTHON: usize = 16 * 1024;
/// Kinds of places the other threads of a process stand at.
const MOST_PLACES: usize = 16;

/// Looks at the processes of the job this step belongs to and prints a line for each.
pub(super) fn run() -> i32 {
    let var = |name: &str| std::env::var(name).ok();
    let Some(job) = var("SLURM_JOB_ID").and_then(|v| v.parse::<u32>().ok()) else {
        crate::complain!("purr stacks", "--collect only works in a job step");
        return 1;
    };
    let step = var("SLURM_STEP_ID").unwrap_or_default();
    let node = var("SLURMD_NODENAME").unwrap_or_else(|| "?".to_owned());
    let mut found = false;
    for pid in processes_of(job, &step) {
        let Some(process) = inspect(pid) else {
            continue;
        };
        found = true;
        let record = Record {
            node: node.clone(),
            process: Some(process),
        };
        crate::emit(&format!("{}\n", record.line()));
    }
    if !found {
        let record = Record {
            node,
            process: None,
        };
        crate::emit(&format!("{}\n", record.line()));
    }
    0
}

/// The processes of a job on this node, without those of the step that looks.
fn processes_of(job: u32, own_step: &str) -> Vec<u32> {
    let own = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let mut pids = match groups(Path::new("/sys/fs/cgroup"), &own, job) {
        Some((all, step)) => members(&all, &step),
        // Without control groups the environment says who belongs to the job.
        None => by_environment(job, own_step),
    };
    pids.retain(|&pid| pid != std::process::id());
    pids.sort_unstable();
    pids.dedup();
    pids.truncate(MOST_PROCESSES);
    pids
}

/// The group of the job and that of our own step, from the text of `/proc/self/cgroup`.
pub(super) fn groups(mount: &Path, own: &str, job: u32) -> Option<(PathBuf, PathBuf)> {
    let path = own.lines().find_map(|l| l.strip_prefix("0::/"))?;
    let step = mount.join(path);
    let dir = step.parent()?.to_owned();
    let name = dir.file_name()?.to_str()?.strip_prefix("job_")?;
    // A job that is run again while the last attempt ends is `job_7.1`.
    let number = name.split('.').next()?.parse::<u32>().ok()?;
    (number == job).then_some((dir, step))
}

/// The processes in a group and in those below it, but for one.
fn members(group: &Path, skip: &Path) -> Vec<u32> {
    if group == skip {
        return Vec::new();
    }
    let listed = fs::read_to_string(group.join("cgroup.procs")).unwrap_or_default();
    let mut pids: Vec<u32> = listed.lines().filter_map(|l| l.parse().ok()).collect();
    for entry in fs::read_dir(group).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            pids.extend(members(&entry.path(), skip));
        }
    }
    pids
}

/// The processes of our user that say they belong to the job.
fn by_environment(job: u32, own_step: &str) -> Vec<u32> {
    let uid = rustix::process::getuid().as_raw();
    let of_job = format!("SLURM_JOB_ID={job}");
    let of_step = format!("SLURM_STEP_ID={own_step}");
    let mut pids = Vec::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if entry.metadata().map_or(true, |m| m.uid() != uid) {
            continue;
        }
        let Some(env) = read_patiently(pid, "environ") else {
            continue;
        };
        let has = |var: &str| env.split(|&b| b == 0).any(|v| v == var.as_bytes());
        if has(&of_job) && !has(&of_step) {
            pids.push(pid);
        }
    }
    pids
}

/// A file about a process, or nothing if it cannot be read soon. The command line and the
/// environment are in the process's memory, which one that hangs in the kernel may keep locked.
fn read_patiently(pid: u32, file: &str) -> Option<Vec<u8>> {
    let path = format!("/proc/{pid}/{file}");
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || send.send(fs::read(path)));
    receive.recv_timeout(READ).ok()?.ok()
}

fn lossy(bytes: &[u8], most: usize) -> String {
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    if text.len() > most {
        let cut = (0..=most).rev().find(|&i| text.is_char_boundary(i));
        text.truncate(cut.unwrap_or(0));
        text.push_str("...");
    }
    text
}

/// The variable of this name in the environment a process started with.
fn variable<'a>(env: &'a [u8], name: &str) -> Option<&'a str> {
    let mut vars = env.split(|&b| b == 0);
    let found = vars.find_map(|v| v.strip_prefix(name.as_bytes())?.strip_prefix(b"="));
    std::str::from_utf8(found?).ok()
}

/// Everything about one process; `None` once it is gone.
fn inspect(pid: u32) -> Option<Process> {
    let mut threads: Vec<(u32, Waits)> = Vec::new();
    for entry in fs::read_dir(format!("/proc/{pid}/task")).ok()?.flatten() {
        let name = entry.file_name();
        let Some(tid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        threads.extend(waits(pid, tid).map(|w| (tid, w)));
    }
    threads.sort_by_key(|&(tid, _)| (tid != pid, tid));
    let main = if threads.is_empty() {
        return None;
    } else {
        threads.remove(0).1
    };
    let comm = fs::read(format!("/proc/{pid}/comm")).unwrap_or_default();
    let comm = lossy(&comm, MOST_COMMAND).trim_end().to_owned();
    let cmdline = read_patiently(pid, "cmdline").unwrap_or_default();
    let words: Vec<String> = cmdline
        .split(|&b| b == 0)
        .filter(|w| !w.is_empty())
        .map(|w| lossy(w, MOST_COMMAND))
        .collect();
    let command = if words.is_empty() {
        // A kernel thread, a zombie, or one that does not tell.
        format!("[{comm}]")
    } else {
        lossy(words.join(" ").as_bytes(), MOST_COMMAND)
    };
    let env = read_patiently(pid, "environ").unwrap_or_default();
    let rank = ["SLURM_PROCID", "OMPI_COMM_WORLD_RANK", "PMI_RANK", "RANK"];
    let rank = rank
        .iter()
        .find_map(|name| variable(&env, name)?.parse().ok());
    let python = is_python(&comm, words.first()).then(|| py_spy(pid, &env, words.first()));
    Some(Process {
        pid,
        step: variable(&env, "SLURM_STEP_ID")
            .unwrap_or_default()
            .to_owned(),
        rank,
        command,
        main,
        others: places(threads.into_iter().map(|(_, w)| w)),
        python,
    })
}

/// How many threads stand at each place, the most first.
pub(super) fn places(threads: impl Iterator<Item = Waits>) -> Vec<(u32, Waits)> {
    let mut count: BTreeMap<Waits, u32> = BTreeMap::new();
    for waits in threads {
        *count.entry(waits).or_default() += 1;
    }
    let mut places: Vec<(u32, Waits)> = count.into_iter().map(|(w, n)| (n, w)).collect();
    places.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    places.truncate(MOST_PLACES);
    places
}

/// Where a thread stands: its state and, for one that sleeps, the function in the kernel.
fn waits(pid: u32, tid: u32) -> Option<Waits> {
    let task = format!("/proc/{pid}/task/{tid}");
    let state = state_of(&fs::read_to_string(format!("{task}/stat")).ok()?)?;
    let wchan = fs::read_to_string(format!("{task}/wchan")).unwrap_or_default();
    let wchan = wchan.trim();
    let wchan = if wchan == "0" { "" } else { wchan };
    // Only the administrator may read this; for everybody else the function above has to do.
    let stack = fs::read_to_string(format!("{task}/stack")).unwrap_or_default();
    Some(Waits {
        state,
        wchan: wchan.to_owned(),
        stack: functions(&stack),
    })
}

/// The state in a line of `/proc/<pid>/stat`, after the name in parentheses, which may hold
/// anything.
pub(super) fn state_of(stat: &str) -> Option<char> {
    stat[stat.rfind(')')? + 1..].trim_start().chars().next()
}

/// The functions of a kernel stack, from lines such as `[<0>] do_wait+0x58/0xf0`.
pub(super) fn functions(stack: &str) -> Vec<String> {
    stack
        .lines()
        .filter_map(|line| line.split_once("] "))
        .map(|(_, at)| at.split('+').next().unwrap_or(at).to_owned())
        .collect()
}

fn is_python(comm: &str, program: Option<&String>) -> bool {
    let program = program.map(Path::new);
    let named = program.and_then(Path::file_name).and_then(|n| n.to_str());
    [Some(comm), named]
        .into_iter()
        .flatten()
        .any(|n| n.starts_with("python"))
}

/// py-spy beside the interpreter, in the environment the process started in, or in ours.
fn find_py_spy(env: &[u8], program: Option<&String>) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    // A virtual environment has both in one place.
    let program = program.map(Path::new).filter(|p| p.is_absolute());
    dirs.extend(program.and_then(Path::parent).map(Path::to_owned));
    dirs.extend(variable(env, "VIRTUAL_ENV").map(|v| Path::new(v).join("bin")));
    let own = std::env::var("PATH").ok();
    for path in [variable(env, "PATH"), own.as_deref()]
        .into_iter()
        .flatten()
    {
        dirs.extend(std::env::split_paths(path));
    }
    dirs.into_iter()
        .map(|dir| dir.join("py-spy"))
        .find(|p| p.is_file())
}

/// What a child printed, if it was done in time.
fn output_within(child: Child, limit: Duration) -> Option<Output> {
    let pid = Pid::from_child(&child);
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || send.send(child.wait_with_output()));
    receive.recv_timeout(limit).ok().map_or_else(
        || {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of timed-out py-spy child; may have already exited
            let _ = rustix::process::kill_process(pid, Signal::KILL);
            None
        },
        Result::ok,
    )
}

/// The Python stacks of a process as py-spy prints them. Nothing is paused.
fn py_spy(pid: u32, env: &[u8], program: Option<&String>) -> Result<String, String> {
    let py_spy = find_py_spy(env, program).ok_or("py-spy is not installed on the node")?;
    let child = Command::new(py_spy)
        .args(["dump", "--nonblocking", "--pid"])
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("py-spy does not start: {e}"))?;
    let out = output_within(child, PY_SPY).ok_or("py-spy took too long")?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.lines().map(str::trim).find(|l| !l.is_empty());
        let why = said.unwrap_or("it failed");
        return Err(lossy(format!("py-spy: {why}").as_bytes(), MOST_COMMAND));
    }
    let dump = frames(&String::from_utf8_lossy(&out.stdout));
    Ok(lossy(dump.as_bytes(), MOST_PYTHON))
}

/// A dump of py-spy without what differs from one process to the next: the lines that name the
/// process and the numbers of its threads.
pub(super) fn frames(dump: &str) -> String {
    let lines = dump
        .lines()
        .filter(|l| !l.starts_with("Process ") && !l.starts_with("Python v"));
    let lines: Vec<String> = lines
        .map(|line| unnumbered(line).unwrap_or_else(|| line.to_owned()))
        .collect();
    lines.join("\n").trim_matches('\n').to_owned()
}

/// `Thread 0x7F2B (idle): "MainThread"` without its number.
fn unnumbered(line: &str) -> Option<String> {
    let (number, rest) = line.strip_prefix("Thread ")?.split_once(' ')?;
    let is_number = number.starts_with("0x") || number.parse::<u64>().is_ok();
    is_number.then(|| format!("Thread {rest}"))
}
