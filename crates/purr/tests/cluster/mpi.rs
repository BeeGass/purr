//! MPI steps on several nodes: `srun` connects the ranks of all of them by PMI.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::harness::{Cluster, Plan, can_run};

/// A PMI-1 client in bash, speaking as MPICH does: every rank puts a card, waits for the
/// others and reads all of them. Then, by its first argument, it aborts (`abort RANK`), reads
/// its standard input (`stdin`) or publishes and looks up a name (`names`).
const CLIENT: &str = r#"#!/bin/bash
pmi() { echo "$1" >&$PMI_FD; read -r -u $PMI_FD answer; }
pmi 'cmd=init pmi_version=1 pmi_subversion=1'
pmi 'cmd=get_my_kvsname'; kvs=${answer##*kvsname=}
pmi "cmd=put kvsname=$kvs key=card-$PMI_RANK value=$PMI_RANK@$SLURMD_NODENAME"
pmi 'cmd=barrier_in'
cards=
for ((r = 0; r < PMI_SIZE; r++)); do
    pmi "cmd=get kvsname=$kvs key=card-$r"; cards+=" ${answer##*value=}"
done
pmi "cmd=get kvsname=$kvs key=PMI_process_mapping"
echo "$PMI_RANK of $PMI_SIZE ${answer##*value=}:$cards"
case $1 in
    abort)
        if [[ $PMI_RANK == "$2" ]]; then
            # The others have said their part by then.
            sleep 0.5
            echo 'cmd=abort exitcode=3' >&$PMI_FD
            sleep 30
        fi
        pmi 'cmd=barrier_in' ;;
    stdin) wc -c ;;
    names)
        [[ $PMI_RANK == 0 ]] && pmi 'cmd=publish_name service=meet port=here'
        pmi 'cmd=barrier_in'
        pmi 'cmd=lookup_name service=meet'
        echo "found ${answer##*port=}"
        pmi 'cmd=barrier_in' ;;
esac
pmi 'cmd=finalize'
"#;

fn cluster(conf: &str) -> Cluster {
    let c = Cluster::new(Plan {
        nodes: vec![2, 2, 2],
        conf: format!("KillWait=1\n{conf}"),
        ..Plan::default()
    });
    let path = c.path("pmi.sh");
    std::fs::write(&path, CLIENT).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    c
}

fn lines(text: &str) -> BTreeSet<String> {
    text.lines().map(str::to_owned).collect()
}

#[test]
fn a_site_can_end_stalled_peers_on_a_bad_rank_and_the_step_can_override_it() {
    if !can_run() {
        return;
    }
    let c = cluster("KillOnBadExit=1\nMpiDefault=pmi2\n");
    let script = r#"
echo "$SLURM_PROCID" > "ready.$SLURM_JOB_ID.$SLURM_PROCID"
if [ "$SLURM_PROCID" = 2 ]; then
    until [ -s "ready.$SLURM_JOB_ID.0" ] && [ -s "ready.$SLURM_JOB_ID.1" ]; do sleep 0.01; done
    exit 33
fi
sleep 2
touch leaked"#;
    let said = c.run("srun", &["-N3", "-n3", "--mpi=pmi2", "sh", "-c", script]);
    assert_ne!(said.code, 0, "{said:?}");
    assert!(c.path("ready.1.2").exists() && !c.path("leaked").exists());
    let batch = c.sbatch(&["-N3", "-n3"], &format!("srun -N3 -n3 sh -c '{script}'"));
    c.wait_state(batch, &["FAILED"]);
    assert!(!c.path("leaked").exists());
    let keep = "if [ \"$SLURM_PROCID\" = 0 ]; then exit 9; fi; sleep 0.3; touch survived";
    let said = c.run(
        "srun",
        &["-N2", "-n2", "--kill-on-bad-exit=0", "sh", "-c", keep],
    );
    assert_ne!(said.code, 0);
    assert!(c.path("survived").exists());
    c.wait("the servers are gone", |c| servers(c).is_empty());
}

/// What the client says for `size` ranks placed on these nodes.
fn cards(mapping: &str, nodes: &[&str]) -> BTreeSet<String> {
    let size = nodes.len();
    let card = |r: usize| format!("{r}@{}", nodes[r]);
    let all: Vec<String> = (0..size).map(card).collect();
    let all = all.join(" ");
    (0..size)
        .map(|r| format!("{r} of {size} {mapping}: {all}"))
        .collect()
}

/// The PMI servers that run in the jobs of this cluster.
fn servers(c: &Cluster) -> Vec<u32> {
    let scopes: Vec<String> = (0..c.nodes.len())
        .filter_map(|i| {
            let note = std::fs::read_to_string(c.path(&format!("spool-n{i}/purr/scope"))).ok()?;
            note.lines().next().map(str::to_owned)
        })
        .collect();
    let ours = |pid: u32| {
        let of = |file: &str| std::fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
        let group = String::from_utf8_lossy(&of("cgroup")).trim().to_owned();
        let group = group
            .strip_prefix("0::")
            .map(|g| format!("/sys/fs/cgroup{g}"));
        of("cmdline") == b"purr\0pmi\0"
            && group.is_some_and(|g| scopes.iter().any(|s| Path::new(&g).starts_with(s)))
    };
    let all = std::fs::read_dir("/proc").unwrap().flatten();
    all.filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|&pid| ours(pid))
        .collect()
}

#[test]
fn the_controller_sees_a_live_wait_before_a_delayed_collective_finishes() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        own: "TracePhases=yes\nSlowFenceMs=80\n".into(),
        ..Plan::default()
    });
    let path = c.path("slow.sh");
    let client=CLIENT.replacen("pmi 'cmd=barrier_in'",
        "if [[ $PMI_RANK = 1 ]]; then while [[ ! -e release ]]; do sleep 0.05; done; fi\npmi 'cmd=barrier_in'",1);
    std::fs::write(&path, client).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let id = c.sbatch(
        &["-N2", "-n2", "-o", "slow-log"],
        "srun --mpi=pmi2 -N2 -n2 ./slow.sh",
    );
    c.wait("live fence threshold", |c| {
        c.run("purr", &["status", &id.to_string()])
            .out
            .contains("collective_wait")
    });
    assert_eq!(c.shown(id, "JobState"), "RUNNING");
    std::fs::write(c.path("release"), "ok").unwrap();
    assert_eq!(c.wait_state(id, &["COMPLETED", "FAILED"]), "COMPLETED");
    c.controller.as_ref().unwrap().restart();
    let status = c.run("sacct", &["-j", &id.to_string(), "--json"]).ok();
    assert!(status.contains("collective_wait"), "{status}");
}

#[test]
fn traced_attempt_reports_fences_for_both_allocation_ranks() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2, 2],
        own: "TracePhases=yes\n".into(),
        ..Plan::default()
    });
    let path = c.path("pmi.sh");
    std::fs::write(&path, CLIENT).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = c
        .run("srun", &["--mpi=pmi2", "-N2", "-n2", "./pmi.sh"])
        .ok();
    assert_eq!(lines(&output), cards("(vector,(0,2,1))", &["n0", "n1"]));
    c.wait("the attempt is in accounting", |c| {
        c.run("sacct", &["--json"]).ok().contains("COMPLETED")
    });
    let history = c.run("sacct", &["--json"]).ok();
    let record = purr_plugin::Value::parse(&history).unwrap();
    let job = &record.get("jobs").unwrap().as_array().unwrap()[0];
    let intervals = job
        .get("phase_trace")
        .unwrap()
        .get("intervals")
        .unwrap()
        .as_array()
        .unwrap();
    for name in ["pmi.prepare", "mpi.fence", "step.execute"] {
        let ranks: BTreeSet<_> = intervals
            .iter()
            .filter(|s| s.get("phase").unwrap().as_str() == Some(name))
            .map(|s| s.get("node_rank").unwrap().as_int().unwrap())
            .collect();
        assert_eq!(ranks, BTreeSet::from([0, 1]), "{name} {history}");
    }
}

#[test]
fn ranks_on_several_nodes_find_each_other() {
    if !can_run() {
        return;
    }
    let c = cluster("");
    let run = |args: &[&str]| {
        let args = [&["--mpi=pmi2"], args].concat();
        lines(&c.run("srun", &args).ok())
    };
    let got = run(&["-N3", "-n6", "./pmi.sh"]);
    let nodes = ["n0", "n0", "n1", "n1", "n2", "n2"];
    assert_eq!(got, cards("(vector,(0,3,2))", &nodes));
    let got = run(&["-N3", "-n5", "./pmi.sh"]);
    let nodes = ["n0", "n0", "n1", "n1", "n2"];
    assert_eq!(got, cards("(vector,(0,2,2),(2,1,1))", &nodes));
    // A name published on one node is found on another.
    let args = ["--mpi=pmi2", "-N2", "-n2", "./pmi.sh", "names"];
    let said = c.run("srun", &args).ok();
    let found = said.lines().filter(|l| *l == "found here").count();
    assert_eq!(found, 2, "{said}");

    // What ranks do not read of their input yet does not keep them from each other.
    let input = "x".repeat(3 << 20);
    let args = ["--mpi=pmi2", "-N2", "-n2", "./pmi.sh", "stdin"];
    let said = c.run_with("srun", &args, &input).ok();
    let taken = said.lines().filter(|l| *l == "3145728").count();
    assert_eq!(taken, 2, "{said}");
    c.wait("the servers are gone", |c| servers(c).is_empty());
}

#[test]
fn a_rank_that_aborts_ends_the_step_on_every_node() {
    if !can_run() {
        return;
    }
    let c = cluster("");
    let said = c.run(
        "srun",
        &["--mpi=pmi2", "-N3", "-n3", "./pmi.sh", "abort", "1"],
    );
    assert_eq!(said.code, 137, "{said:?}");
    for text in [
        "Job step aborted: Waiting up to 32 seconds",
        "DUE to SIGNAL Killed",
        "Killed",
    ] {
        assert!(said.err.contains(text), "{said:?}");
    }
    assert_eq!(lines(&said.out).len(), 3, "{said:?}");
    c.wait("the servers are gone", |c| servers(c).is_empty());
}

#[test]
fn steps_of_a_job_and_the_types_of_mpi() {
    if !can_run() {
        return;
    }
    let c = cluster("MpiDefault=pmi2\n");
    let said = c.run("srun", &["--mpi=list"]);
    assert_eq!(said.code, 0, "{said:?}");
    assert!(said.out.contains("\tpmi2\n"), "{said:?}");
    let said = c.run("srun", &["--mpi=cray_shasta", "true"]);
    assert_eq!(said.code, 1, "{said:?}");
    assert!(
        said.err.contains("Invalid MPI type 'cray_shasta'"),
        "{said:?}"
    );

    // MpiDefault, and what overrides it.
    let show = ["sh", "-c", "echo ${SLURM_MPI_TYPE:-none} ${PMI_FD:+kept}"];
    assert_eq!(c.run("srun", &show).ok(), "pmi2 kept\n");
    let none = [&["--mpi=none"], &show[..]].concat();
    assert_eq!(c.run("srun", &none).ok(), "none\n");

    // Several steps of one job, at once and one after the other.
    let script = "srun -N2 -n2 --overlap ./pmi.sh >a &\n\
                  srun -N3 -n3 --overlap ./pmi.sh >b &\n\
                  wait\n\
                  srun -n4 ./pmi.sh >c";
    let job = c.sbatch(&["-N3", "-n6", "-o", "job.out"], script);
    assert_eq!(c.wait_state(job, &["COMPLETED", "FAILED"]), "COMPLETED");
    assert_eq!(
        lines(&c.read("a")),
        cards("(vector,(0,2,1))", &["n0", "n1"])
    );
    let three = ["n0", "n1", "n2"];
    assert_eq!(lines(&c.read("b")), cards("(vector,(0,3,1))", &three));
    let nodes = ["n0", "n0", "n1", "n2"];
    assert_eq!(
        lines(&c.read("c")),
        cards("(vector,(0,1,2),(1,2,1))", &nodes)
    );

    let said = c.run("salloc", &["-Q", "-N2", "srun", "-N2", "-n2", "./pmi.sh"]);
    let two = cards("(vector,(0,2,1))", &["n0", "n1"]);
    assert_eq!(lines(&said.ok()), two);
    c.wait("the servers are gone", |c| servers(c).is_empty());
}

#[test]
fn a_step_connects_its_ranks_even_when_the_first_node_only_holds_the_grant() {
    if !can_run() {
        return;
    }
    let c = cluster("AccountingStorageEnforce=associations,limits,qos");
    let id = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    let user = String::from_utf8(id.stdout).unwrap();
    c.run("sacctmgr", &["-i", "add", "account", "lab"]).ok();
    c.run(
        "sacctmgr",
        &["-i", "add", "user", user.trim(), "account=lab"],
    )
    .ok();

    // Neither the PMI socket nor its contents belong to the prolog.
    let hook = c.path("hook");
    let body = r#"#!/bin/sh
test "$SLURM_JOB_ACCOUNT/$SLURM_JOB_QOS" = lab/normal || exit 10
test ! -S "/proc/self/fd/$PMI_FD" || exit 11
echo "print ready $PMI_RANK"
"#;
    std::fs::write(&hook, body).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(c.path("ranks"), "0 ./pmi.sh\n1 ./pmi.sh\n").unwrap();
    let script = r#"set -e
srun --mpi=pmi2 -N2 -n2 -x n0 --task-prolog="$PWD/hook" --bcast ./pmi.sh > sent
srun --mpi=pmi2 -N2 -n2 -w n1,n2 --multi-prog ranks > many"#;
    let job = c.sbatch(&["-N3", "-n3", "-A", "lab", "-o", "batch"], script);
    assert_eq!(
        c.wait_state(job, &["COMPLETED", "FAILED"]),
        "COMPLETED",
        "{}",
        c.read("batch")
    );
    let mut expected = cards("(vector,(0,2,1))", &["n1", "n2"]);
    assert_eq!(lines(&c.read("many")), expected);
    expected.extend(["ready 0".to_owned(), "ready 1".to_owned()]);
    assert_eq!(lines(&c.read("sent")), expected);
    c.wait("the servers are gone", |c| servers(c).is_empty());
}

#[test]
fn pmix_serves_tasks_on_every_node() {
    if !can_run() {
        return;
    }
    if let Err(e) = purr_sys::pmix::version() {
        eprintln!("skipped: {e}");
        return;
    }
    let c = cluster("");
    let show = "echo $PMIX_RANK ${PMIX_NAMESPACE%.*.*} $(env | grep -c ^PMIX_SERVER_URI)";
    let said = c.run("srun", &["--mpi=pmix", "-N3", "-n3", "sh", "-c", show]);
    let ranks = lines(&said.ok());
    let started = |r: u32| {
        ranks
            .iter()
            .any(|l| l.starts_with(&format!("{r} slurm.pmix ")))
    };
    assert!((0..3).all(started), "{ranks:?}");
    assert!(ranks.iter().all(|l| !l.ends_with(" 0")), "{ranks:?}");
    c.wait("the servers are gone", |c| servers(c).is_empty());
}

#[test]
#[ignore = "measures fences and step launches on 2, 16 and 64 nodes"]
fn measure_the_fence_over_many_nodes() {
    if !can_run() {
        return;
    }
    let binary: std::path::PathBuf =
        std::env::var_os("MEASURE_PURR").map_or_else(|| crate::harness::BINARY.into(), Into::into);
    for nodes in [2_u32, 16, 64] {
        let c = Cluster::new(Plan {
            nodes: vec![1; nodes as usize],
            mem_mb: 100,
            binary: binary.clone(),
            ..Plan::default()
        });
        c.install_commands(&binary);
        let script = r#"#!/bin/bash
set -e
pmi() { echo "$1" >&$PMI_FD; read -r -u $PMI_FD answer; }
pmi 'cmd=init pmi_version=1 pmi_subversion=1'
v=$(printf '%0200d' $PMI_RANK)
pmi "cmd=put kvsname=x key=card-$PMI_RANK value=$v"
pmi 'cmd=barrier_in'
for i in 1 2 3 4 5; do
    pmi "cmd=put kvsname=x key=card$i-$PMI_RANK value=$v"
    if ((PMI_RANK == 0)); then sleep 0.5; echo "in $i ${EPOCHREALTIME/./}"; fi
    pmi 'cmd=barrier_in'
    echo "out $i ${EPOCHREALTIME/./}"
done
"#;
        let path = c.path("fence.sh");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let n = format!("-N{nodes}");
        let said = c.run("srun", &["--mpi=pmi2", &n, "./fence.sh"]).ok();
        let at = |what: &str, i: u32| -> Vec<u64> {
            let start = format!("{what} {i} ");
            said.lines()
                .filter_map(|l| l.strip_prefix(&start)?.parse().ok())
                .collect()
        };
        let mut took: Vec<u64> = (1..=5)
            .map(|i| {
                let (start, ends) = (at("in", i), at("out", i));
                assert_eq!(start.len(), 1, "fence {i} start");
                assert_eq!(ends.len(), nodes as usize, "fence {i} participants");
                ends.into_iter().max().unwrap() - start[0]
            })
            .collect();
        took.sort_unstable();
        println!("{nodes} nodes: a fence takes {took:?} us");
        for args in [["--mpi=none", &n, "true"], ["--mpi=pmi2", &n, "true"]] {
            let mut times: Vec<_> = (0..9)
                .map(|_| {
                    let started = std::time::Instant::now();
                    c.run("srun", &args).ok();
                    started.elapsed()
                })
                .collect();
            times.sort_unstable();
            println!("{nodes} nodes: srun {args:?} median {:?}", times[4]);
        }
    }
}

#[test]
fn repeated_fences_on_sixty_four_nodes() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![1; 64],
        mem_mb: 100,
        ..Plan::default()
    });
    // One key per node. Reuse it to check that a fence publishes this round's value.
    let script = r#"
pmi() {
    echo "$1" >&$PMI_FD
    read -r -u $PMI_FD answer || exit 1
}
pmi 'cmd=init pmi_version=1 pmi_subversion=1'
pmi 'cmd=get_my_kvsname'; kvs=${answer##*kvsname=}
other=$(((PMI_RANK+1) % PMI_SIZE))
printf -v v '%0200d' "$PMI_RANK"
printf -v expected '%0200d' "$other"
for i in 1 2 3; do
    pmi "cmd=put kvsname=$kvs key=card-$PMI_RANK value=$i-$v"
    pmi 'cmd=barrier_in'
    pmi "cmd=get kvsname=$kvs key=card-$other"
    [[ ${answer##*value=} == "$i-$expected" ]] || exit 2
done
pmi 'cmd=finalize'
echo "$PMI_RANK"
"#;
    let args = ["--mpi=pmi2", "-N64", "-n64", "bash", "-c", script];
    let said = c.run("srun", &args).ok();
    assert_eq!(said.lines().count(), 64);
    let expected = (0..64).map(|i| i.to_string()).collect();
    assert_eq!(lines(&said), expected);
}
