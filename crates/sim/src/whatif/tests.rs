//! Tests of playing a history through the controller, and of the command that does.

use super::*;
use purr_core::cluster::PartitionConfig;

fn config(cores: u16) -> ClusterConfig {
    let mut part = PartitionConfig::simple("main", vec!["n0".into()]);
    part.default = true;
    ClusterConfig {
        nodes: vec![NodeConfig::simple("n0", cores, 1, 1000)],
        partitions: vec![part],
        ..ClusterConfig::default()
    }
}

fn job(eligible: i64, cpus: u32, limit: i64, runtime: i64) -> Job {
    Job {
        id: eligible.to_string(),
        submitted: eligible,
        eligible,
        nodes: 1,
        cpus,
        mem_mb: 10,
        limit,
        runtime,
        ..Job::default()
    }
}

fn history() -> Workload {
    Workload {
        jobs: vec![
            job(1000, 2, 200, 100),
            job(1010, 4, 100, 10),
            job(1020, 2, 50, 30),
            Job {
                gpus: 1,
                ..job(1030, 1, 100, 10)
            },
            Job {
                withdrawn: Some(1060),
                ..job(1040, 4, 100, 0)
            },
            Job {
                capped: true,
                ..job(1050, 2, 10, 10)
            },
        ],
        skipped: Vec::new(),
    }
}

#[test]
fn the_controller_plays_a_history() {
    let played = play("four cores", &config(4), &history(), Options::default()).unwrap();
    // The third and last fit beside the first without delaying the second; the fourth
    // asks for a GPU that is not there; the fifth is cancelled before it fits.
    assert_eq!(
        played.starts,
        [Some(1000), Some(1100), Some(1020), None, None, Some(1050)]
    );
    assert_eq!(played.refused_jobs, BTreeSet::from([3]));
    assert_eq!(played.held[1].cpus, 4.0);
}

#[test]
fn a_bigger_node_changes_who_waits() {
    let work = history();
    let played = play("eight cores", &config(8), &work, Options::default()).unwrap();
    assert_eq!(
        played.starts,
        [
            Some(1000),
            Some(1010),
            Some(1020),
            None,
            Some(1040),
            Some(1050)
        ],
        "everything fits at once, the cancelled job too"
    );
    let held = Options {
        hold_cancelled: true,
        ..Options::default()
    };
    // The cancelled job then keeps four cores from 1040 until 1060, and a job that
    // wants four at 1055 has to wait for them.
    let mut work = history();
    work.jobs.push(job(1055, 4, 100, 10));
    let played = play("eight cores", &config(8), &work, held).unwrap();
    assert_eq!(played.starts[4], Some(1040));
    assert_eq!(played.starts[6], Some(1060));
    let played = play("eight cores", &config(8), &work, Options::default()).unwrap();
    assert_eq!(played.starts[6], Some(1055));
    let work = history();

    let report = compare(
        &work,
        &[("four".into(), config(4)), ("eight".into(), config(8))],
        Options {
            movers: 3,
            ..Options::default()
        },
    )
    .unwrap();
    assert!(report.contains("what happened"), "{report}");
    assert!(report.contains("four: 1 jobs refused"), "{report}");
    assert!(report.contains("from \"four\" to \"eight\" (1 jobs start earlier, 0 later)"));
}

#[test]
fn paths_are_named_by_as_much_of_their_ends_as_tells_them_apart() {
    let paths = |a: &str, b: &str| short(&[a.to_owned(), b.to_owned()]);
    assert_eq!(paths("/etc/a.conf", "/tmp/b.conf"), ["a.conf", "b.conf"]);
    assert_eq!(
        paths("/etc/slurm/slurm.conf", "new/slurm.conf"),
        ["slurm/slurm.conf", "new/slurm.conf"]
    );
    assert_eq!(paths("x.conf", "x.conf"), ["x.conf", "x.conf"]);
    assert_eq!(short(&["/etc/slurm/slurm.conf".to_owned()]), ["slurm.conf"]);
}

#[test]
fn the_command_reads_a_history_and_configuration_files() {
    let dir = std::env::temp_dir().join(format!("purr-replay-{}", std::process::id()));
    let history =
        "JobIDRaw|Partition|Submit|Eligible|Start|End|ElapsedRaw|TimelimitRaw|ReqTRES|State
1|main|1000|1000|1000|1100|100|10|cpu=4,mem=10M,node=1|COMPLETED
2|main|1010|1010|1100|1110|10|10|cpu=4,mem=10M,node=1|COMPLETED
";
    let conf = |cpus| {
        format!(
            "ClusterName=t\nSlurmctldHost=localhost\n\
             NodeName=n0 CPUs={cpus} RealMemory=1000\n\
             PartitionName=main Nodes=n0 Default=YES\n"
        )
    };
    let file = |name: &str, text: &str| {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    };
    let args = [
        file("history.txt", history),
        file("four/slurm.conf", &conf(4)),
        file("eight/slurm.conf", &conf(8)),
    ];
    let report = command("replay", &args);
    std::fs::remove_dir_all(&dir).unwrap();
    let report = report.unwrap();
    assert!(report.contains("four/slurm.conf"), "{report}");
    assert!(
        report.contains(
            "from \"four/slurm.conf\" to \"eight/slurm.conf\" (1 jobs start earlier, 0 later)"
        ),
        "{report}"
    );
    let usage = "usage: replay [options] HISTORY CONFIG [CONFIG], see --help";
    assert_eq!(command("replay", &args[..1]).unwrap_err(), usage);
    let help = command("replay", &["--help".to_owned()]).unwrap();
    assert!(help.starts_with("Usage: replay [options]") && help.contains("--list N"));
}
