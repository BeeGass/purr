//! The note after a submission, as a person at a terminal gets it.

use std::process::Command;
use std::time::{Duration, Instant};

use crate::harness::{Cluster, Plan, can_run};
use crate::top::Terminal;

const WORK: [&str; 5] = ["-J", "train", "--mem=4000", "-t", "1-0"];

#[test]
fn a_person_is_told_when_the_last_runs_used_far_less() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        // Enough for the three concurrent requests on a 16 GB runner.
        mem_mb: 3 * 4000,
        ..Plan::default()
    });
    // Three runs of over a minute, which is what counts.
    let jobs: Vec<u32> = (0..3).map(|_| c.sbatch(&WORK, "sleep 61")).collect();
    let started = Instant::now();
    for job in jobs {
        while c.sacct(job, "State") != "COMPLETED" {
            assert!(started.elapsed() < Duration::from_secs(150), "job {job}");
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    let cache = c.path("cache");
    let submit = |hints: &str| -> Command {
        let args = [&WORK[..], &["--wrap=true"]].concat();
        let mut command = c.command("sbatch", &args);
        command
            .env("XDG_CACHE_HOME", &cache)
            .env("PURR_HINTS", hints);
        command
    };
    let terminal = Terminal::new();
    // Switched off, and for a script that reads what is printed, nothing is looked for.
    let said = terminal.run(submit("0"));
    assert!(said.contains("Submitted batch job"), "{said}");
    assert!(!said.contains("purr: note"), "{said}");
    let said = c.finish(submit("1"), "");
    assert_eq!((said.code, said.err.as_str()), (0, ""));
    assert!(!cache.exists(), "nothing was written down");

    let said = terminal.run(submit("1"));
    let note = "purr: note: the last 3 runs of \"train\" used at most ";
    assert!(said.contains(note), "{said}");
    assert!(said.contains("of memory (asks for 4000M)"), "{said}");
    let time = "2 minutes (asks for 1 day); see purr fit";
    assert!(said.contains(time), "{said}");
    // Once a day is enough.
    let said = terminal.run(submit("1"));
    assert!(said.contains("Submitted batch job"), "{said}");
    assert!(!said.contains("purr: note"), "{said}");
}
