//! Accounting from the actual cgroups of a private cluster. The GPU meter
//! is deterministic and names only /dev/null.

use std::os::unix::fs::PermissionsExt;

use crate::harness::{BINARY, Cluster, Plan, can_run, reserve_port};

#[test]
fn v3_history_and_running_shepherds_retain_the_recorded_step() {
    let Some(previous) = std::env::var_os("PURR_V3_VERSION") else {
        eprintln!("skipped: set PURR_V3_VERSION to exercise a v3 upgrade");
        return;
    };
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        binary: previous.into(),
        ..Plan::default()
    });
    let older = c.sbatch(&[], "srun true");
    c.wait_state(older, &["COMPLETED"]);
    let columns = "JobID,State,ExitCode,UserCPU,SystemCPU,MaxRSS";
    let saved = rows(&c, older, columns);
    assert!(saved.contains(&format!("{older}.0|COMPLETED|")));
    let live = c.sbatch(
        &[],
        "srun true && echo yes > active; until [ -e finish ]; do sleep 0.05; done",
    );
    c.wait_file("active", "yes");
    let binary = std::path::Path::new(BINARY);
    c.upgrade(None, binary);
    c.install_commands(binary);
    c.wait("controller restarted with the old state", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    assert_eq!(rows(&c, older, columns), saved);
    assert!(rows(&c, live, columns).contains(&format!("{live}.0|COMPLETED|")));
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(live, &["COMPLETED"]);
    let finished = rows(&c, live, "JobID,State,CPUThrottledUS,GPUEnergyMJ");
    assert!(
        finished.contains(&format!("{live}.0|COMPLETED||\n")),
        "{finished}"
    );
    let current = c.sbatch(&[], "true");
    c.wait_state(current, &["COMPLETED"]);
    assert_eq!(c.sacct(current, "OOMKills"), "0");
    c.controller.as_ref().unwrap().restart();
    c.wait("controller recovered mixed version records", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    assert_eq!(rows(&c, older, columns), saved);
    assert_eq!(
        rows(&c, live, "JobID,State,CPUThrottledUS,GPUEnergyMJ"),
        finished
    );
    assert_eq!(c.sacct(current, "OOMKills"), "0");
}

fn rows(c: &Cluster, job: u32, columns: &str) -> String {
    c.run("sacct", &["-nP", "-j", &job.to_string(), "-o", columns])
        .ok()
}

fn field<'a>(table: &'a str, key: &str) -> Vec<&'a str> {
    table
        .lines()
        .find_map(|row| {
            let mut items = row.split('|');
            (items.next() == Some(key)).then(|| items.collect())
        })
        .unwrap_or_else(|| panic!("missing {key}: {table}"))
}

#[test]
fn committed_steps_and_job_counters_survive_a_restart() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        own: "SampleInterval=1\n".into(),
        ..Plan::default()
    });
    let script = r"srun -N2 -n2 sh -c 'dd if=/dev/zero of=page-$SLURM_PROCID bs=1M count=4 status=none && sleep 2.5' || exit 7
echo ready > recorded
until [ -e finish ]; do sleep 0.05; done";
    let job = c.sbatch(&["-N2", "-n2", "--mem=128M", "-o", "out"], script);
    c.wait_file("recorded", "ready");
    let step = format!("{job}.0");
    let columns = "JobID,CPUMeasuredNodes,MemoryMeasuredNodes,MemorySamples,MaxAnonKB,MaxFileKB,MemPeakKB,OOMMeasuredNodes,OOMKills,GPUEnergyMJ";
    let current = rows(&c, job, columns);
    let f = field(&current, &step);
    assert_eq!(&f[..2], ["2", "2"], "{current}");
    assert!(f[2].parse::<u64>().unwrap() >= 4, "{current}");
    assert!(f[3].parse::<u64>().unwrap() > 0, "{current}");
    for n in &f[4..=5] {
        assert!(n.parse::<u64>().unwrap() >= 3 * 1024, "{current}");
    }
    assert_eq!(&f[6..], ["2", "0", ""], "{current}");
    std::fs::write(c.path("finish"), "").unwrap();
    c.wait_state(job, &["COMPLETED"]);
    let committed = rows(&c, job, columns);
    assert_eq!(field(&committed, &step), f, "{committed}");
    assert_eq!(
        &field(&committed, &job.to_string())[..2],
        ["2", "2"],
        "{committed}"
    );
    assert_eq!(
        &field(&committed, &format!("{job}.batch"))[..2],
        ["1", "1"],
        "{committed}"
    );
    let json = c.run("sacct", &["--json", "-j", &job.to_string()]).ok();
    assert_eq!(json.matches("\"purr_usage\"").count(), 3);
    c.controller.as_ref().unwrap().restart();
    c.wait("the controller recovered", |c| {
        c.run("squeue", &["-h"]).code == 0
    });
    assert_eq!(rows(&c, job, columns), committed);
}

#[test]
fn a_live_pid_and_a_fake_counter_feed_only_the_matching_gpu_step() {
    if !can_run() {
        return;
    }
    let c = Cluster::prepared(
        Plan {
            conf: "GresTypes=gpu\nNodeName=DEFAULT Gres=gpu:1\n".into(),
            ..Plan::default()
        },
        reserve_port(),
    );
    std::fs::write(c.path("gres.conf"), "Name=gpu File=/dev/null\n").unwrap();
    let meter = c.path("test-meter");
    let text = r#"#!/bin/sh
if [ "$1" = --describe ]; then exit 0; fi
counter=100
while :; do
    counter=$((counter + 250))
    echo "gpu /dev/null memory 2000 used 123 busy 61 energy_mj $counter"
    if read -r pid 2>/dev/null < "$0.pid"; then
        echo "use /dev/null pid $pid used 123 busy 61"
    fi
    echo end
    sleep 0.1
done
"#;
    std::fs::write(&meter, text).unwrap();
    std::fs::set_permissions(&meter, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        c.path("purr.conf"),
        format!("GpuMeter={}\n", meter.display()),
    )
    .unwrap();
    let c = c.started();
    let job = c.sbatch(
        &["--gres=gpu:1", "--mem=128M", "-o", "out"],
        "srun --gres=gpu:1 sh -c 'echo $$ > test-meter.pid; exec sleep 2'",
    );
    c.wait_state(job, &["COMPLETED"]);
    let output = rows(
        &c,
        job,
        "JobID,GPUMemMaxMiB,GPUUtilMax,GPUUtilAvg,GPUEnergyMJ,GPUEnergyObservedUS,ConsumedEnergyRaw",
    );
    let part = field(&output, &format!("{job}.0"));
    assert_eq!(&part[..3], ["123", "61", "61"], "{output}");
    let energy: u64 = part[3].parse().unwrap();
    assert!(energy > 0 && energy.is_multiple_of(250), "{output}");
    assert!(part[4].parse::<u64>().unwrap() > 0);
    assert_eq!(part[5], (energy / 1000).to_string());
    let whole = field(&output, &job.to_string());
    assert_eq!(&whole[3..], &part[3..], "{output}");
    let idle = field(&output, &format!("{job}.batch"));
    assert_eq!(idle, ["", "", "", "", "", ""], "{output}");
}
