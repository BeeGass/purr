//! What `/proc` says about processes.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

fn read(pid: u32, file: &str) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/{file}")).unwrap_or_default()
}

/// The parent of a process, from its `stat` line.
fn parent(stat: &[u8]) -> Option<u32> {
    // The command name is in parentheses and may contain anything.
    let end = stat.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(&stat[end + 1..]).ok()?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// All processes below `root`, in no particular order. One may be missing if another ends at
/// this very moment.
pub(crate) fn descendants(root: u32) -> Vec<u32> {
    let mut found = vec![root];
    let mut at = 0;
    while let Some(pid) = found.get(at).copied() {
        let Some(list) = children(pid) else {
            // A partial thread walk can miss a persistent child. Rebuild
            // from a single parent table instead of keeping a partial tree.
            return search(root);
        };
        found.extend(list);
        at += 1;
    }
    found.swap_remove(0);
    found
}

/// The children of a process, if it exists and the kernel says so.
fn children(pid: u32) -> Option<Vec<u32>> {
    let path = format!("/proc/{pid}/task");
    let threads = || -> Option<Vec<u32>> {
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(&path).ok()? {
            ids.push(entry.ok()?.file_name().to_str()?.parse().ok()?);
        }
        ids.sort_unstable();
        (!ids.is_empty()).then_some(ids)
    };
    let before = threads()?;
    let mut all = Vec::new();
    for tid in &before {
        let list = std::fs::read_to_string(format!("{path}/{tid}/children")).ok()?;
        for child in list.split_whitespace() {
            all.push(child.parse().ok()?);
        }
    }
    // Reparenting during enumeration can move a live child to a thread
    // already read, even if the other threads returned valid lists.
    if before.len() > 1 && threads()? != before {
        return None;
    }
    Some(all)
}

/// Finds the same by looking at every process there is, which takes long. For kernels without
/// `CONFIG_PROC_CHILDREN`.
fn search(root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if let Some(parent) = parent_of(pid) {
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
    parent(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

/// What `stat` and `status` say about a process that exists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Process {
    pub(crate) parent: u32,
    pub(crate) session: u32,
    /// User and system time in clock ticks, with that of the children it has collected.
    pub(crate) ticks: u64,
    pub(crate) major_faults: u64,
    /// Anonymous and shared memory it holds now, and the most it has held resident, in KB.
    pub(crate) resident_kb: u64,
    pub(crate) peak_resident_kb: u64,
    /// Virtual memory now and at most, in KB.
    pub(crate) virtual_kb: u64,
    pub(crate) peak_virtual_kb: u64,
}

/// The fields of a `stat` line that follow the command name, from the third one on.
fn stat_fields(stat: &str) -> Option<Process> {
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let number = |at: usize| fields.get(at)?.parse::<u64>().ok();
    Some(Process {
        parent: u32::try_from(number(1)?).ok()?,
        session: u32::try_from(number(3)?).ok()?,
        ticks: number(11)? + number(12)? + number(13)? + number(14)?,
        major_faults: number(9)? + number(10)?,
        ..Process::default()
    })
}

pub(crate) fn process(pid: u32) -> Option<Process> {
    let mut process = stat_fields(&read(pid, "stat"))?;
    // A process that has exited has nothing left to say about its memory.
    let status = read(pid, "status");
    process.resident_kb = value(&status, "RssAnon:") + value(&status, "RssShmem:");
    process.peak_resident_kb = value(&status, "VmHWM:");
    process.virtual_kb = value(&status, "VmSize:");
    process.peak_virtual_kb = value(&status, "VmPeak:");
    Some(process)
}

/// A TCP connection of this host and the inode of the socket that holds its local end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Connection {
    pub(crate) local: SocketAddr,
    pub(crate) remote: SocketAddr,
    pub(crate) established: bool,
    pub(crate) inode: u64,
}

/// An address as `/proc/net/tcp` writes it: the words of the address as the machine holds
/// them and the port, in hexadecimal. An IPv4 address in the clothes of IPv6 is taken out.
fn address(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |at: usize| {
        let word = u32::from_str_radix(ip.get(at..at + 8)?, 16).ok()?;
        Some(word.to_ne_bytes())
    };
    let ip = match ip.len() {
        8 => IpAddr::from(word(0)?),
        32 => {
            let words = [word(0)?, word(8)?, word(16)?, word(24)?];
            let mut all = [0; 16];
            all.copy_from_slice(words.as_flattened());
            IpAddr::from(all)
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip.to_canonical(), port))
}

fn connection(line: &str) -> Option<Connection> {
    let mut words = line.split_whitespace().skip(1);
    let local = address(words.next()?)?;
    let remote = address(words.next()?)?;
    let established = words.next()? == "01";
    // Queues, timer, retransmits, user and timeout come before it.
    let inode = words.nth(5)?.parse().ok()?;
    Some(Connection {
        local,
        remote,
        established,
        inode,
    })
}

/// The TCP connections of this host.
pub(crate) fn connections() -> Vec<Connection> {
    let mut all = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let table = std::fs::read_to_string(table).unwrap_or_default();
        all.extend(table.lines().filter_map(connection));
    }
    all
}

/// The inodes of the sockets a process has open.
pub(crate) fn sockets(pid: u32) -> Vec<u64> {
    let open = std::fs::read_dir(format!("/proc/{pid}/fd"));
    open.into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let target = std::fs::read_link(entry.path()).ok()?;
            let inode = target.to_str()?.strip_prefix("socket:[")?;
            inode.strip_suffix(']')?.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_name_with_spaces_and_parentheses_does_not_confuse() {
        assert_eq!(parent(b"12 (a) b) (c) S 7 12 12"), Some(7));
        assert_eq!(parent(b"12 (a\xff) S 7 12 12"), Some(7));
        assert_eq!(parent(b"nonsense"), None);
    }

    #[test]
    fn connections_and_the_sockets_of_a_process_are_read() {
        let line = "   0: 0100007F:1F90 0100007F:C350 01 00000000:00000000 00:00000000 \
                    00000000  1000        0 54321 1 0000000000000000 20 4 30 10 -1";
        let read = connection(line).unwrap();
        assert_eq!(read.local, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(read.remote, "127.0.0.1:50000".parse().unwrap());
        assert!(read.established && read.inode == 54321);
        // IPv4 as an IPv6 socket has it.
        let mapped = "0000000000000000FFFF00000200000A:0016";
        assert_eq!(address(mapped), Some("10.0.0.2:22".parse().unwrap()));
        assert_eq!(connection("  sl  local_address rem_address   st"), None);

        // A connection of our own is found, with the socket among ours.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (from, to) = (client.local_addr().unwrap(), client.peer_addr().unwrap());
        let found = connections();
        let found = found.iter().find(|c| (c.local, c.remote) == (from, to));
        let mine = sockets(std::process::id());
        assert!(mine.contains(&found.expect("our connection").inode));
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
