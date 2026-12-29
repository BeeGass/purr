//! Observe actual process exits, independent of scheduler timestamps and
//! command polling. Each PID is reported by this private fixture before the
//! gate opens. A pidfd continues to identify that task after PID reuse.

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use purr_core::ids::JobId;
use purr_core::job::JobState;
use purr_core::msg::{JobSel, PROTOCOL};
use purr_core::view::{Answer, JobFilter, Query};
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use crate::harness::{Cluster, Plan, can_run};

fn exits(c: &Cluster, gate: &str, fds: &[OwnedFd]) -> Vec<u128> {
    let mut stamps = vec![None; fds.len()];
    let start = Instant::now();
    std::fs::write(c.path(gate), "").unwrap();
    while stamps.iter().any(Option::is_none) {
        let active: Vec<_> = (0..fds.len()).filter(|&i| stamps[i].is_none()).collect();
        let mut waiting: Vec<_> = active
            .iter()
            .map(|&i| PollFd::new(&fds[i], PollFlags::IN))
            .collect();
        let timeout = Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        match poll(&mut waiting, Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => panic!("pidfd poll failed: {e}"),
        }
        let now = start.elapsed();
        assert!(now < Duration::from_secs(15), "still running: {stamps:?}");
        for (id, fd) in active.iter().zip(waiting) {
            if fd.revents().contains(PollFlags::IN) {
                stamps[*id] = Some(now.as_micros());
            }
        }
    }
    stamps.into_iter().map(Option::unwrap).collect()
}

fn round(c: &Cluster, n: usize, tasks: usize, restart: bool) -> (u128, u128, u128) {
    let scope = format!("race-{n}");
    let winner = n % tasks;
    let gate = format!("open-{n}");
    c.run("purr", &["agent", "start", &scope, "--win-if=quality.ge.9"])
        .ok();
    let script = format!(
        r#"
set -eu
i=$SLURM_ARRAY_TASK_ID
printf '%s\n' "$$" > pid-{n}-$i
if [ "$i" = {winner} ]; then
    echo quality=10 > "$PURR_OUTCOME"
    while [ ! -f {gate} ]; do sleep .005; done
    exit 0
fi
exec sleep 60
"#
    );
    let id = c.sbatch(
        &[
            &format!("--array=0-{}", tasks - 1),
            &format!("--scope={scope}"),
            "-c1",
            "-t2",
            "--mem=32M",
        ],
        &script,
    );
    let pid = |i| c.read(&format!("pid-{n}-{i}")).trim().parse::<i32>().ok();
    c.wait("every candidate acknowledged its start", |_| {
        (0..tasks).all(|i| pid(i).is_some())
    });
    let fds: Vec<_> = (0..tasks)
        .map(|i| pidfd_open(Pid::from_raw(pid(i).unwrap()).unwrap(), PidfdFlags::empty()).unwrap())
        .collect();
    if restart {
        c.controller.as_ref().unwrap().crash();
        c.wait("the controller recovered the race", |c| {
            c.run("squeue", &["-h", "-j", &id.to_string()]).code == 0
        });
    }
    let mut stamps = exits(c, &gate, &fds);
    let won = stamps.remove(winner);
    stamps.sort_unstable();
    let last = *stamps.last().unwrap();
    assert!(
        won <= stamps[0],
        "a loser left before the successful candidate"
    );

    let mut ctl = Conn::connect(&c.from.join("ctl.sock")).unwrap();
    ctl.queue(&Hello {
        protocol: PROTOCOL,
        role: Role::Client,
    });
    let ask = ClientMsg::Query(Query::Jobs(JobFilter {
        jobs: vec![JobSel::job(JobId(id))],
        brief: true,
        ..JobFilter::default()
    }));
    c.wait("every worker reported its release", |_| {
        ctl.send(&ask).unwrap();
        let Some(ServerMsg::Answer(Answer::Jobs(view))) = ctl.recv().unwrap() else {
            panic!("missing race result");
        };
        assert_eq!(view.jobs.len(), tasks);
        view.jobs.iter().all(|j| {
            let win = j.array.unwrap().task as usize == winner;
            let state = if win {
                JobState::Completed
            } else {
                JobState::Cancelled
            };
            j.state == state && j.end.is_some() && !j.holds_resources()
        })
    });
    (stamps[0] - won, last - won, last)
}

#[test]
fn a_recovered_metric_race_stops_real_loser_processes() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        ..Plan::default()
    });
    let (first, last, gate) = round(&c, 0, 4, true);
    println!("recovered processes=4 first_us={first} last_us={last} gate_to_last_us={gate}");
}

#[test]
#[ignore = "timing sample with sixteen live processes on four isolated node daemons"]
fn time_the_last_of_fifteen_actual_process_exits() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![4; 4],
        ..Plan::default()
    });
    measure(&c, "idle", 0);
}

fn measure(c: &Cluster, label: &str, start: usize) {
    let mut times = Vec::new();
    for i in 0..16 {
        let (first, last, gate) = round(c, start + i, 16, false);
        println!(
            "{label} round={i} processes=16 first_us={first} last_us={last} gate_to_last_us={gate}"
        );
        times.push(last);
    }
    times.sort_unstable();
    println!(
        "{label} last process n=16 p50_us={} p95_us={} max_us={}",
        times[7], times[14], times[15]
    );
}

struct StopReaders<'a>(&'a AtomicBool);

impl Drop for StopReaders<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
#[ignore = "sixteen real candidates alongside live queue and inventory readers"]
fn time_process_exits_while_readers_are_active() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![4; 4],
        ..Plan::default()
    });
    let stop = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let mut readers = Vec::new();
        for query in [
            Query::Jobs(JobFilter {
                brief: true,
                ..JobFilter::default()
            }),
            Query::Cluster,
            Query::Stats,
        ] {
            let socket = c.from.join("ctl.sock");
            let stop = &stop;
            readers.push(threads.spawn(move || {
                let mut client = Conn::connect(&socket).unwrap();
                client
                    .stream()
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                client.queue(&Hello {
                    protocol: PROTOCOL,
                    role: Role::Client,
                });
                let query = ClientMsg::Query(query);
                let mut replies = 0;
                while !stop.load(Ordering::Acquire) {
                    client.send(&query).unwrap();
                    assert!(matches!(client.recv(), Ok(Some(ServerMsg::Answer(_)))));
                    replies += 1;
                }
                replies
            }));
        }
        let guard = StopReaders(&stop);
        measure(&c, "loaded", 0);
        drop(guard);
        let counts: Vec<_> = readers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert!(counts.iter().all(|&n| n > 0));
        println!("verified concurrent job, node and statistics replies: {counts:?}");
    });
}
