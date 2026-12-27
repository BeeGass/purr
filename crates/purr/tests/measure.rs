//! What the controller costs. Run with
//! `cargo test --release -p purr --test measure -- --ignored --nocapture`.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// These start the daemons of a cluster, which run Linux.
#![cfg(target_os = "linux")]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::{Site, hostname};
use purr_core::ids::JobId;
use purr_core::msg::{JobSel, PROTOCOL, Reply};
use purr_core::spec::{JobKind, JobSpec, MemReq, Resources};
use purr_core::view::{Answer, JobFilter, Query};
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg, paths};

struct Client(Conn);

impl Client {
    fn connect(run_dir: &Path) -> Self {
        let mut conn = Conn::connect(&paths::controller(run_dir)).unwrap();
        conn.queue(&Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        });
        Self(conn)
    }

    fn ask(&mut self, message: &ClientMsg) -> ServerMsg {
        self.0.send(message).unwrap();
        self.0.recv().unwrap().unwrap()
    }

    fn submit(&mut self, env: &[u8]) -> JobId {
        let spec = JobSpec {
            kind: JobKind::Batch,
            name: "measured".into(),
            cwd: "/tmp".into(),
            res: Resources {
                mem: Some(MemReq::PerNode(10)),
                ..Resources::default()
            },
            ..JobSpec::default()
        };
        let message = ClientMsg::Submit {
            spec: Box::new(spec),
            script: Some(b"#!/bin/sh\n# a typical small wrapper\nexec true\n".to_vec()),
            env: env.to_vec(),
            test: false,
            strict: false,
        };
        match self.ask(&message) {
            ServerMsg::Reply(Reply::Submitted { job, .. }) => job,
            other => panic!("{other:?}"),
        }
    }

    fn jobs(&mut self, filter: JobFilter) -> usize {
        match self.ask(&ClientMsg::Query(Query::Jobs(filter))) {
            ServerMsg::Answer(Answer::Jobs(view)) => view.jobs.len(),
            other => panic!("{other:?}"),
        }
    }
}

fn one(job: JobId) -> JobFilter {
    JobFilter {
        jobs: vec![JobSel::job(job)],
        ..JobFilter::default()
    }
}

/// Median, 99th percentile and maximum.
fn spread(mut times: Vec<Duration>) -> String {
    times.sort_unstable();
    let at = |p: usize| times[(times.len() - 1) * p / 100];
    format!(
        "median {:?}, p99 {:?}, max {:?} ({} samples)",
        at(50),
        at(99),
        at(100),
        times.len()
    )
}

fn timed(n: usize, mut what: impl FnMut()) -> Vec<Duration> {
    (0..n)
        .map(|_| {
            let started = Instant::now();
            what();
            started.elapsed()
        })
        .collect()
}

/// Jobs per second when `clients` submit `each` jobs, one at a time.
fn submissions(run_dir: &Path, clients: usize, each: usize, env: &Arc<Vec<u8>>) -> f64 {
    let started = Instant::now();
    let threads: Vec<_> = (0..clients)
        .map(|_| {
            let (run_dir, env) = (run_dir.to_path_buf(), Arc::clone(env));
            std::thread::spawn(move || {
                let mut client = Client::connect(&run_dir);
                for _ in 0..each {
                    client.submit(&env);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    (clients * each) as f64 / started.elapsed().as_secs_f64()
}

fn resident_kb(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .unwrap();
    line.split_whitespace().next().unwrap().parse().unwrap()
}

#[test]
#[ignore = "takes a while and is only meaningful in a release build"]
fn the_controller() {
    let host = hostname();
    let nodes = format!("NodeName={host} CPUs=4 RealMemory=4000");
    let extra = format!("SlurmctldHost={host}\nMaxJobCount=100000");
    let mut site = Site::new(&nodes, &extra);
    let daemon = site.start("ctld", "a", &[]);
    let run_dir = site.path("a/run");
    let pid = site.pid(daemon);
    std::thread::sleep(Duration::from_millis(500));
    println!("memory, idle: {} KB", resident_kb(pid));

    let mut client = Client::connect(&run_dir);
    let ping = ClientMsg::Query(Query::Ping);
    let round = timed(20_000, || drop(client.ask(&ping)));
    println!("ping on an open connection: {}", spread(round));
    let round = timed(2_000, || drop(Client::connect(&run_dir).ask(&ping)));
    println!("connect, ping, close: {}", spread(round));

    // The environment of a shell, shared by the submissions of one user.
    let env: Vec<u8> = (0..80)
        .flat_map(|i| format!("VARIABLE_{i:02}={}\0", "x".repeat(40)).into_bytes())
        .collect();
    let env = Arc::new(env);
    println!("environment: {} bytes", env.len());
    let rate = submissions(&run_dir, 1, 2_000, &env);
    println!("submissions, 1 client: {rate:.0} per second");
    let rate = submissions(&run_dir, 32, 250, &env);
    println!("submissions, 32 clients: {rate:.0} per second");
    submissions(&run_dir, 32, 313, &env);
    let pending = client.jobs(JobFilter::default());
    println!("memory, {pending} jobs pending: {} KB", resident_kb(pid));

    let id = client.submit(&env);
    let round = timed(10_000, || assert_eq!(client.jobs(one(id)), 1));
    println!("squeue -j on an open connection: {}", spread(round));
    let id_text = id.to_string();
    let round = timed(100, || {
        site.text("squeue", &["-h", "-j", &id_text, "-o", "%T"]);
    });
    println!("the squeue -j command: {}", spread(round));

    let stop = Arc::new(AtomicBool::new(false));
    let lister = {
        let (run_dir, stop) = (run_dir.clone(), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut client = Client::connect(&run_dir);
            let mut times = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let started = Instant::now();
                assert!(client.jobs(JobFilter::default()) > 20_000);
                times.push(started.elapsed());
            }
            times
        })
    };
    let until = Instant::now() + Duration::from_secs(5);
    let mut times = Vec::new();
    while Instant::now() < until {
        times.extend(timed(1, || assert_eq!(client.jobs(one(id)), 1)));
        std::thread::sleep(Duration::from_micros(500));
    }
    stop.store(true, Ordering::Relaxed);
    let listings = lister.join().unwrap();
    println!("listing all jobs: {}", spread(listings));
    println!("squeue -j during those listings: {}", spread(times));
}
