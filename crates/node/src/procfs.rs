//! What `/proc` says about processes.

use std::collections::HashMap;

fn read(pid: u32, file: &str) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/{file}")).unwrap_or_default()
}

/// The parent of a process, from its `stat` line.
fn parent(stat: &str) -> Option<u32> {
    // The command name is in parentheses and may contain anything.
    let rest = stat.rsplit_once(')')?.1;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// All processes below `root`, in no particular order. One may be missing if another ends at
/// this very moment.
pub(crate) fn descendants(root: u32) -> Vec<u32> {
    if children(root).is_none() {
        return search(root);
    }
    let mut found = vec![root];
    let mut at = 0;
    while let Some(pid) = found.get(at).copied() {
        found.extend(children(pid).into_iter().flatten());
        at += 1;
    }
    found.swap_remove(0);
    found
}

/// The children of a process, if it exists and the kernel says so.
fn children(pid: u32) -> Option<Vec<u32>> {
    let (mut all, mut told) = (Vec::new(), false);
    // Each thread has the children that it has started.
    for thread in std::fs::read_dir(format!("/proc/{pid}/task"))
        .ok()?
        .flatten()
    {
        // One that has ended by now has left them to another.
        if let Ok(list) = std::fs::read_to_string(thread.path().join("children")) {
            all.extend(
                list.split_whitespace()
                    .filter_map(|p| p.parse::<u32>().ok()),
            );
            told = true;
        }
    }
    told.then_some(all)
}

/// Finds the same by looking at every process there is, which takes long. For kernels without
/// `CONFIG_PROC_CHILDREN`.
fn search(root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if let Some(parent) = parent(&read(pid, "stat")) {
            children.entry(parent).or_default().push(pid);
        }
    }
    let mut found = Vec::new();
    let mut next = vec![root];
    while let Some(pid) = next.pop() {
        for child in children.remove(&pid).unwrap_or_default() {
            found.push(child);
            next.push(child);
        }
    }
    found
}

fn value(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// Anonymous and shared memory a process holds, in KB.
pub(crate) fn resident_kb(pid: u32) -> u64 {
    let status = read(pid, "status");
    value(&status, "RssAnon:") + value(&status, "RssShmem:")
}

/// Bytes a process has read from and written to storage, including what the children it has
/// collected did.
pub(crate) fn io_bytes(pid: u32) -> (u64, u64) {
    let io = read(pid, "io");
    (value(&io, "read_bytes:"), value(&io, "write_bytes:"))
}

/// The parent of a process that exists.
pub(crate) fn parent_of(pid: u32) -> Option<u32> {
    parent(&read(pid, "stat"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_name_with_spaces_and_parentheses_does_not_confuse() {
        assert_eq!(parent("12 (a) b) (c) S 7 12 12"), Some(7));
        assert_eq!(parent("nonsense"), None);
    }

    #[test]
    fn this_process_and_its_child_are_seen() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let me = std::process::id();
        let found = descendants(me);
        assert!(found.contains(&child.id()) && !found.contains(&me));
        assert!(resident_kb(me) > 0);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn children_of_children_are_seen_either_way() {
        let mut shell = std::process::Command::new("sh")
            .args(["-c", "sleep 5 & sh -c 'sleep 5 & sleep 5 & wait' & wait"])
            .spawn()
            .unwrap();
        let sorted = |mut all: Vec<u32>| {
            all.sort_unstable();
            all
        };
        let all = |by: fn(u32) -> Vec<u32>| sorted(by(shell.id()));
        let tries = std::iter::repeat_with(|| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            all(descendants)
        });
        let found = tries
            .take(400)
            .find(|found| found.len() == 4)
            .expect("four");
        assert_eq!(found, all(search));
        for pid in found {
            let _ = purr_sys::process::kill(pid as i32, 9);
        }
        shell.wait().unwrap();
    }

    #[test]
    fn threads_that_come_and_go_hide_no_child() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let over = AtomicBool::new(false);
        let missed = std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    while !over.load(Ordering::Relaxed) {
                        let _ = std::thread::spawn(|| {}).join();
                    }
                });
            }
            let me = std::process::id();
            let looks = std::iter::repeat_with(|| descendants(me));
            let missed = looks.take(300).filter(|found| !found.contains(&child.id()));
            let missed = missed.count();
            over.store(true, Ordering::Relaxed);
            missed
        });
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(missed, 0);
    }
}
