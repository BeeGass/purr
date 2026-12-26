//! `node measure`: how long a launch and a report take, and what a shepherd weighs. Not a
//! test; it prints figures.

use std::path::Path;

use crate::fixture::{Ctl, Job, Node, Setup, me, read, wait_until};
use crate::monotonic_ns;

const ROUNDS: usize = 40;

fn median(mut values: Vec<u64>) -> String {
    values.sort_unstable();
    let ms = |n: u64| n as f64 / 1e6;
    let (first, mid, last) = (
        values[0],
        values[values.len() / 2],
        values[values.len() - 1],
    );
    format!(
        "{:.2} ms (best {:.2}, worst {:.2})",
        ms(mid),
        ms(first),
        ms(last)
    )
}

fn rounds(ctl: &Ctl, node: &mut Node) {
    // A short way to this binary, for the line a script starts with.
    let stamp = ctl.path("stamp");
    if !stamp.exists() {
        std::os::unix::fs::symlink(me(), &stamp).unwrap();
    }
    let script = format!("#!{} stamp\n", stamp.display());
    let (mut start, mut back) = (Vec::new(), Vec::new());
    for _ in 0..ROUNDS {
        let job = Job::batch(node, &script);
        let sent = monotonic_ns();
        let run = job.launch(node);
        node.report(run);
        let reported = monotonic_ns();
        let began: u64 = read(&job.out()).trim().parse().unwrap();
        start.push(began - sent);
        back.push(reported - began);
        std::fs::remove_file(job.out()).unwrap();
    }
    println!("  launch to the program's first line: {}", median(start));
    println!("  that line to the report:            {}", median(back));
    let job = Job::batch(node, "#!/bin/sh\necho up > up\nexec sleep 3\n");
    let run = job.launch(node);
    wait_until("the job", || job.work().join("up").exists());
    std::thread::sleep(std::time::Duration::from_millis(200));
    let shepherd = node.shepherd(run);
    let rollup = read(Path::new(&format!("/proc/{shepherd}/smaps_rollup")));
    let pss = rollup
        .lines()
        .find(|l| l.starts_with("Pss:"))
        .unwrap_or("Pss: ?");
    println!("  a shepherd with one task:           {pss}");
    node.report(run);
}

pub fn main() {
    println!("without a cgroup of its own:");
    let ctl = Ctl::new();
    rounds(&ctl, &mut ctl.node("n1"));
    if crate::system::systemd() {
        println!("with cgroups (a delegated scope):");
        let ctl = Ctl::new();
        let setup = Setup {
            scope: true,
            ..Setup::default()
        };
        rounds(&ctl, &mut ctl.start("n1", setup));
    }
}
