//! End-to-end parity tests for the columnar `QueueView` wire projection and
//! `squeue` fast path against `Query::Jobs` on a live Purr cluster.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{Site, hostname, until};
use purr_core::job::JobState;
use purr_core::msg::{JobSel, PROTOCOL};
use purr_core::queue_view::QueueFilter;
use purr_core::view::{Answer, JobFilter, Query};
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg};

const PLAIN_FMT: &str = "%.18i %.9P %.8j %.8u %.2t %.10M %.6D %R";
const LONG_FMT: &str = "%.18i %.9P %.8j %.8u %.8T %.10M %.9l %.6D %R";
const ALL_FAST_FMT: &str =
    "%i|%A|%F|%K|%P|%j|%u|%U|%T|%t|%M|%l|%L|%D|%C|%R|%N|%r|%Q|%p|%a|%q|%w|%S|%V|%e|%f|%b|%k|%v|%Z";
const NAMED_FMT: &str = "JobID:10,Partition:8,Name:10,UserName:10,State:10,NumNodes:6,NumCPUs:6,Account:8,QOS:8,WorkDir:30";

fn strip_last_pipe_column(output: &str) -> String {
    let mut out = String::with_capacity(output.len());
    for line in output.lines() {
        let trimmed = line.rsplit_once('|').map_or(line, |(prefix, _)| prefix);
        out.push_str(trimmed);
        out.push('\n');
    }
    out
}

fn drop_banner(output: &str) -> String {
    output
        .split_once('\n')
        .map_or_else(String::new, |(_, rest)| rest.to_owned())
}

fn assert_same_as_jobs_path(
    site: &Site,
    fast_args: &[&str],
    jobs_args: &[&str],
    skip_banner: bool,
) {
    for attempt in 0..3 {
        let fast_raw = site.text("squeue", fast_args);
        let jobs_raw = site.text("squeue", jobs_args);
        let fast = if skip_banner {
            drop_banner(&fast_raw)
        } else {
            fast_raw
        };
        let jobs = strip_last_pipe_column(&jobs_raw);
        if fast == jobs {
            return;
        }
        // Retry if the running job's elapsed second ticked between the two RPCs.
        if attempt == 2 {
            assert_eq!(
                fast, jobs,
                "columnar fast path ({fast_args:?}) differed from Query::Jobs fallback ({jobs_args:?})"
            );
        }
    }
}

fn query_controller(conn: &mut Conn, query: Query) -> Answer {
    conn.send(&ClientMsg::Query(query)).unwrap();
    match conn.recv().unwrap().expect("controller reply") {
        ServerMsg::Answer(answer) => answer,
        other => panic!("expected Answer, got {other:?}"),
    }
}

#[test]
fn squeue_columnar_matches_jobs_path_and_wire_projection() {
    let host = hostname();
    let nodes = format!(
        "NodeName={host} CPUs=4 RealMemory=4000\n\
         PartitionName=debug Nodes=ALL MaxTime=INFINITE State=UP"
    );
    let mut site = Site::new(&nodes, &format!("SlurmctldHost={host}\n"));
    site.start("daemon", "a", &[]);

    let running_id = site
        .text(
            "sbatch",
            &[
                "--parsable",
                "-J",
                "runjob",
                "-p",
                "main",
                "-A",
                "ml",
                "--comment",
                "epoch1",
                "--wrap",
                "sleep 60",
            ],
        )
        .trim()
        .to_owned();
    let held_debug = site
        .text(
            "sbatch",
            &[
                "--parsable",
                "-H",
                "-J",
                "heldjob",
                "-p",
                "debug",
                "-A",
                "ops",
                "--comment",
                "holdnote",
                "--wrap",
                "sleep 60",
            ],
        )
        .trim()
        .to_owned();
    let _held_main = site
        .text(
            "sbatch",
            &[
                "--parsable",
                "-H",
                "-J",
                "other",
                "-p",
                "main",
                "-A",
                "ml",
                "--wrap",
                "sleep 60",
            ],
        )
        .trim()
        .to_owned();
    let array_id = site
        .text(
            "sbatch",
            &[
                "--parsable",
                "-H",
                "-J",
                "arrjob",
                "-p",
                "main",
                "-a",
                "1-5%2",
                "--wrap",
                "sleep 60",
            ],
        )
        .trim()
        .to_owned();
    assert_ne!(held_debug, "");
    assert_ne!(array_id, "");

    until("runjob is running", || {
        let state = site.text("squeue", &["-h", "-j", &running_id, "-o", "%T"]);
        (state.trim() == "RUNNING").then_some(())
    });

    let plain_jobs = format!("{PLAIN_FMT}|%E");
    let long_jobs = format!("{LONG_FMT}|%E");
    let all_jobs = format!("{ALL_FAST_FMT}|%E");
    let named_jobs = format!("{NAMED_FMT}|,Dependency:10");
    let me = purr_sys::user::by_uid(rustix::process::getuid().as_raw()).map_or_else(
        || rustix::process::getuid().as_raw().to_string(),
        |u| u.name,
    );

    assert_same_as_jobs_path(&site, &[], &["-o", &plain_jobs], false);
    assert_same_as_jobs_path(&site, &["-l"], &["-o", &long_jobs], true);
    assert_same_as_jobs_path(&site, &["-r"], &["-r", "-o", &plain_jobs], false);
    assert_same_as_jobs_path(&site, &["-o", ALL_FAST_FMT], &["-o", &all_jobs], false);
    assert_same_as_jobs_path(&site, &["-O", NAMED_FMT], &["-O", &named_jobs], false);

    for extra in [
        vec!["-S", "-p,i"],
        vec!["-S", "P,t,j"],
        vec!["-S", "S,i"],
        vec!["-S", "P,t,j,u"],
        vec!["-t", "PD"],
        vec!["-t", "R"],
        vec!["-u", &me],
        vec!["-p", "main"],
        vec!["-p", "debug"],
        vec!["-A", "ml"],
        vec!["-A", "ops"],
        vec!["-q", "normal"],
        vec!["-q", "nonexistent"],
        vec!["-n", "runjob"],
        vec!["-n", "arrjob"],
    ] {
        let mut fast_args = extra.clone();
        fast_args.extend(["-o", PLAIN_FMT]);
        let mut jobs_args = extra;
        jobs_args.extend(["-o", &plain_jobs]);
        assert_same_as_jobs_path(&site, &fast_args, &jobs_args, false);
    }

    // Single unknown job id preserves exit status and stderr text.
    let missing = site.run("squeue", &["-j", "999999"]);
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("slurm_load_jobs error: Invalid job id specified"),
        "unexpected stderr: {stderr}"
    );

    // Direct wire check: QueueView matches JobsView and is strictly more compact.
    let mut conn = Conn::connect(&site.path("a/run/ctl.sock")).unwrap();
    conn.queue(&Hello {
        protocol: PROTOCOL,
        role: Role::Client,
    });
    let jview = match query_controller(
        &mut conn,
        Query::Jobs(JobFilter {
            brief: true,
            ..JobFilter::default()
        }),
    ) {
        Answer::Jobs(v) => v,
        other => panic!("expected Answer::Jobs, got {other:?}"),
    };
    let qview = match query_controller(&mut conn, Query::Queue(QueueFilter::default())) {
        Answer::Queue(v) => v,
        other => panic!("expected Answer::Queue, got {other:?}"),
    };
    let qview_cached = match query_controller(&mut conn, Query::Queue(QueueFilter::default())) {
        Answer::Queue(v) => v,
        other => panic!("expected cached Answer::Queue, got {other:?}"),
    };

    assert_eq!(qview.rows.len(), jview.jobs.len());
    assert_eq!(qview.rows.len(), qview_cached.rows.len());
    assert_eq!(qview.pool, qview_cached.pool);
    assert_eq!(qview.has_planned, !jview.planned.is_empty());
    assert_eq!(qview.me, jview.me);
    for (row, job) in qview.rows.iter().zip(&jview.jobs) {
        assert_eq!(row.id, job.id);
        assert_eq!(row.state, job.state);
        assert_eq!(row.reason, job.reason);
        assert_eq!(row.uid, job.spec.cred.uid);
        assert_eq!(row.gid, job.spec.cred.gid);
        assert_eq!(qview.pool.get(row.name), job.spec.name);
        assert_eq!(qview.pool.get_opt(row.account), job.spec.account.as_deref());
        assert_eq!(qview.pool.get_opt(row.qos), job.spec.qos.as_deref());
        assert_eq!(qview.pool.get_opt(row.comment), job.spec.comment.as_deref());
        assert_eq!(qview.pool.get(row.work_dir), job.spec.cwd);
        assert_eq!(qview.row_parts(row), job.parts.as_slice());
        assert_eq!(row.has_array(), job.array.is_some());
        if let Some(array) = job.array {
            assert_eq!(row.array_base, array.base);
            assert_eq!(row.array_task, array.task);
            let expected = jview
                .throttles
                .iter()
                .find(|t| t.0 == array.base)
                .map(|t| t.1)
                .filter(|n| *n > 0);
            assert_eq!(row.throttle(), expected);
        }
    }
    assert!(qview.rows.iter().any(|r| r.state == JobState::Running));
    assert!(qview.rows.iter().any(|r| r.throttle() == Some(2)));

    let mut q_frame = Vec::new();
    let mut j_frame = Vec::new();
    purr_net::encode(&ServerMsg::Answer(Answer::Queue(qview)), &mut q_frame);
    purr_net::encode(&ServerMsg::Answer(Answer::Jobs(jview)), &mut j_frame);
    assert!(
        q_frame.len() < j_frame.len(),
        "expected Queue frame ({}) < Jobs frame ({})",
        q_frame.len(),
        j_frame.len()
    );

    // Missing selector parity.
    let missing_sel = vec![JobSel::job(purr_core::ids::JobId(999_999))];
    let q_missing = match query_controller(
        &mut conn,
        Query::Queue(QueueFilter {
            jobs: missing_sel.clone(),
            ..QueueFilter::default()
        }),
    ) {
        Answer::Queue(v) => v.missing,
        other => panic!("expected Answer::Queue, got {other:?}"),
    };
    let j_missing = match query_controller(
        &mut conn,
        Query::Jobs(JobFilter {
            jobs: missing_sel,
            brief: true,
            ..JobFilter::default()
        }),
    ) {
        Answer::Jobs(v) => v.missing,
        other => panic!("expected Answer::Jobs, got {other:?}"),
    };
    assert_eq!(q_missing, j_missing);
}
