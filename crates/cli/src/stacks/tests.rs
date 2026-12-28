use std::path::{Path, PathBuf};

use super::collect::{frames, functions, groups, places, state_of};
use super::report::{Process, Record, Waits};
use super::{read, show};

fn waits(state: char, wchan: &str) -> Waits {
    Waits {
        state,
        wchan: wchan.to_owned(),
        stack: Vec::new(),
    }
}

fn process(pid: u32, rank: Option<u32>, command: &str, main: Waits) -> Process {
    Process {
        pid,
        step: "0".to_owned(),
        rank,
        command: command.to_owned(),
        main,
        others: Vec::new(),
        python: None,
    }
}

#[test]
fn a_line_is_read_back_whatever_srun_puts_before_it() {
    let record = Record {
        node: "n1".to_owned(),
        process: Some(process(
            7,
            Some(3),
            "train --rank 3",
            waits('S', "futex_wait"),
        )),
    };
    let line = record.line();
    assert_eq!(Record::read(&line), Some(record.clone()));
    assert_eq!(Record::read(&format!("0: {line}\n")), Some(record));
    assert_eq!(Record::read("srun: nothing"), None);
    assert_eq!(Record::read("purr-stacks:1:zz"), None);
    assert_eq!(Record::read("purr-stacks:1:0"), None);
}

#[test]
fn the_files_of_the_kernel_are_understood() {
    // A name may hold spaces and parentheses.
    assert_eq!(state_of("12 (a) b (c) D 1 12 12 0 -1"), Some('D'));
    assert_eq!(state_of("12"), None);
    let stack = "[<0>] futex_wait_queue+0x69/0x90\n[<0>] do_syscall_64+0x38/0x90\n";
    assert_eq!(functions(stack), ["futex_wait_queue", "do_syscall_64"]);
    assert_eq!(functions(""), Vec::<String>::new());
}

#[test]
fn the_group_of_the_job_is_that_above_ours() {
    let mount = Path::new("/sys/fs/cgroup");
    let found = |own: &str| groups(mount, own, 7);
    let at = |path: &str| PathBuf::from(format!("/sys/fs/cgroup/a/{path}"));
    let own = "0::/a/job_7/step_2\n";
    assert_eq!(found(own), Some((at("job_7"), at("job_7/step_2"))));
    let own = "0::/a/job_7.1/step_0\n";
    assert_eq!(found(own), Some((at("job_7.1"), at("job_7.1/step_0"))));
    // Another job, or no groups of ours at all.
    assert_eq!(found("0::/a/job_70/step_0\n"), None);
    assert_eq!(found("0::/user.slice/session.scope\n"), None);
    assert_eq!(found("1:cpu:/\n"), None);
}

#[test]
fn what_differs_between_processes_is_left_out_of_a_python_stack() {
    let dump = "Process 4711: python train.py\nPython v3.12.1 (/usr/bin/python3.12)\n\n\
                Thread 0x7F12 (idle): \"MainThread\"\n    wait (threading.py:320)\n\
                Thread 4712 (active): \"loader\"\n    get (queue.py:171)\n";
    assert_eq!(
        frames(dump),
        "Thread (idle): \"MainThread\"\n    wait (threading.py:320)\n\
         Thread (active): \"loader\"\n    get (queue.py:171)"
    );
}

#[test]
fn threads_are_counted_by_where_they_stand() {
    let threads = [
        waits('S', "futex_wait"),
        waits('S', "ep_poll"),
        waits('S', "futex_wait"),
    ];
    assert_eq!(
        places(threads.into_iter()),
        [(2, waits('S', "futex_wait")), (1, waits('S', "ep_poll"))]
    );
}

/// Four ranks on two nodes: three wait alike, one is somewhere else.
fn job() -> Vec<(String, Process)> {
    let rank = |node: &str, pid, rank, main: Waits| {
        let command = format!("/usr/bin/python3 train.py --rank {rank}");
        let mut process = process(pid, Some(rank), &command, main);
        process.python = Some(Ok(
            "Thread (idle): \"MainThread\"\n    allreduce (d.py:12)".into()
        ));
        process.others = vec![(3, waits('S', "futex_wait"))];
        (node.to_owned(), process)
    };
    vec![
        rank("n2", 21, 2, waits('S', "futex_wait")),
        rank("n1", 12, 1, waits('S', "futex_wait")),
        rank("n1", 11, 0, waits('S', "futex_wait")),
        rank("n2", 22, 3, waits('D', "nfs_wait")),
    ]
}

#[test]
fn processes_at_the_same_place_are_listed_together() {
    let job = job();
    let groups = show::groups(&job);
    let seen: Vec<Vec<u32>> = groups
        .iter()
        .map(|g| g.members.iter().map(|m| m.1.pid).collect())
        .collect();
    // The one that cannot be interrupted comes first.
    assert_eq!(seen, [vec![22], vec![11, 12, 21]]);
    let said = show::words("job 5 (train) on n[1-2]", &groups, &["n3".to_owned()]);
    let expected = "\
job 5 (train) on n[1-2]: 4 processes at 2 places

1 process: stuck in the kernel (D) in nfs_wait
  /usr/bin/python3 train.py --rank 3
    Thread (idle): \"MainThread\"
        allreduce (d.py:12)
  other threads: 3 sleeping (S) in futex_wait
    n2: 22 rank 3

3 processes: sleeping (S) in futex_wait
  /usr/bin/python3 train.py --rank 0  (and 2 like it)
    Thread (idle): \"MainThread\"
        allreduce (d.py:12)
  other threads: 3 sleeping (S) in futex_wait
    n1: 11 rank 0, 12 rank 1
    n2: 21 rank 2

no answer from n3
";
    assert_eq!(said, expected);
}

#[test]
fn what_others_wrote_cannot_move_the_cursor() {
    let mut p = process(7, None, "evil\x1b[2J", waits('S', "x\x07"));
    p.python = Some(Err("py-spy: \x1b]0;x\x07".to_owned()));
    let processes = vec![("n1".to_owned(), p)];
    let said = show::words("job 1", &show::groups(&processes), &[]);
    assert!(!said.contains(['\x1b', '\x07']), "{said:?}");
}

#[test]
fn a_node_without_processes_has_answered() {
    let empty = Record {
        node: "n2".to_owned(),
        process: None,
    };
    let other = Record {
        node: "n1".to_owned(),
        process: Some(process(7, None, "sleep 9", waits('S', ""))),
    };
    let said = format!("{}\nstray\n{}\n", other.line(), empty.line());
    let (processes, answered) = read(&said);
    assert_eq!(processes.len(), 1);
    assert_eq!(answered.into_iter().collect::<Vec<_>>(), ["n1", "n2"]);
}
