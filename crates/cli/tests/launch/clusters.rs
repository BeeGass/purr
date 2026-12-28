//! Several clusters: which one a new job goes to, and the commands of a job on another one.

use std::io::Write;
use std::os::unix::net::UnixListener;
use std::process::Stdio;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::job::{JobState, NodeEnd};
use purr_core::msg::{ApiError, ErrorCode, JobEvent, Reply, Request};
use purr_core::scope::Cost;
use purr_core::step::{FromStep, Knock, ToStep};
use purr_core::time::Time;
use purr_core::view::{Answer, Query};
use purr_net::{ClientMsg, Conn, Hello, ServerMsg};

use crate::{AWAY, Done, HERE, OK, Running, Site, greeted, record, run_info, tunnel};

/// Answers every question of every connection with `answer`, until the test ends.
fn serve(
    listener: UnixListener,
    answer: impl Fn(ClientMsg) -> Vec<ServerMsg> + Send + Sync + 'static,
) {
    let answer = Arc::new(answer);
    thread::spawn(move || {
        loop {
            let Ok((stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let answer = Arc::clone(&answer);
            thread::spawn(move || {
                let mut conn = Conn::new(stream);
                let _: Option<Hello> = conn.recv().unwrap();
                while let Ok(Some(message)) = conn.recv::<ClientMsg>() {
                    for reply in answer(message) {
                        if conn.send(&reply).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
}

fn a_cluster(name: &'static str, start: i64) -> impl Fn(ClientMsg) -> Vec<ServerMsg> {
    move |message| {
        let reply = match message {
            ClientMsg::Query(Query::Ping) => {
                return vec![ServerMsg::Answer(Answer::Pong {
                    cluster: name.into(),
                    version: "0".into(),
                    host: "h".into(),
                    started: Time(0),
                })];
            }
            ClientMsg::Submit { test: true, .. } => Reply::Estimate {
                start: Time::from_secs(start),
                partition: "p".into(),
                nodes: vec!["x".into()],
                cpus: 1,
                cost: Cost::default(),
                left: (None, None),
                credits: None,
            },
            ClientMsg::Submit { .. } => Reply::Submitted {
                job: JobId(start as u32),
                tasks: 0,
                known: false,
            },
            other => panic!("{other:?}"),
        };
        vec![ServerMsg::Reply(reply)]
    }
}

/// What `sbatch` says when it submits to one of `list`.
fn submit_to(site: &Site, list: &str) -> Done {
    Running::quiet(site.command("sbatch", &["-M", list, "--wrap=true"])).finish()
}

fn sbatch_picks_the_cluster_that_starts_the_job_first() {
    let site = Site::new();
    serve(site.ctl.try_clone().unwrap(), a_cluster("alpha", 200));
    serve(site.neighbour("beta"), a_cluster("beta", 100));
    let done = submit_to(&site, "alpha,beta");
    assert_eq!(done.out, "Submitted batch job 100 on cluster beta\n");
    assert_eq!(done.err, "");
    let mut command = site.command("sbatch", &["--parsable", "--wrap=true"]);
    command.env("SLURM_CLUSTERS", "alpha");
    let done = Running::quiet(command).finish();
    assert_eq!((done.code, done.out.as_str()), (0, "200;alpha\n"));
    let done = submit_to(&site, "beta,gamma");
    assert_eq!((done.code, done.out.as_str()), (1, ""));
    let said = "sbatch: error: No cluster 'gamma' is known here, only: alpha, beta\n";
    assert_eq!(done.err, said);
}

fn a_tie_goes_to_the_own_cluster_then_to_the_order_given() {
    let site = Site::new();
    serve(site.ctl.try_clone().unwrap(), a_cluster("beta", 100));
    serve(site.neighbour("alpha"), a_cluster("alpha", 100));
    serve(site.neighbour("delta"), a_cluster("delta", 100));
    for (list, chosen) in [
        ("delta,alpha,beta", "beta"),
        ("delta,alpha", "delta"),
        ("alpha,delta", "alpha"),
    ] {
        let said = format!("Submitted batch job 100 on cluster {chosen}\n");
        assert_eq!(submit_to(&site, list).out, said, "{list}");
    }
}

fn a_cluster_that_cannot_be_asked_or_refuses_is_left_out() {
    let site = Site::new();
    serve(site.ctl.try_clone().unwrap(), a_cluster("alpha", 200));
    // A socket that nobody listens on any more.
    drop(site.neighbour("beta"));
    serve(site.neighbour("delta"), |message| match message {
        ClientMsg::Submit { test: true, .. } => {
            let refusal = ApiError::from(ErrorCode::Memory);
            vec![ServerMsg::Reply(Reply::Refused(refusal))]
        }
        other => panic!("{other:?}"),
    });
    let gone = "sbatch: error: Problem with submit to cluster beta: Unable to contact slurm \
                controller (connect failure)\n";
    let full = "sbatch: error: Problem with submit to cluster delta: Memory specification can \
                not be satisfied\n";
    let done = submit_to(&site, "beta,delta,alpha");
    assert_eq!(done.out, "Submitted batch job 200 on cluster alpha\n");
    assert_eq!(done.err, format!("{gone}{full}"));
    let done = submit_to(&site, "beta,delta");
    let none = "sbatch: error: Can't run on any of the specified clusters\n";
    assert_eq!((done.code, done.out.as_str()), (1, ""));
    assert_eq!(done.err, format!("{gone}{full}{none}"));
}

fn srun_runs_tasks_on_another_cluster() {
    let site = Site::new();
    serve(site.ctl.try_clone().unwrap(), a_cluster("alpha", 0));
    let beta = site.neighbour("beta");
    let mut command = site.command("srun", &["-M", "beta", "cat"]);
    command.stdin(Stdio::piped());
    let mut srun = Running::start(command);
    let mut input = srun.child.stdin.take().unwrap();
    let (mut ctl, _) = greeted(&beta);
    ctl.submitted(8);
    // The name of the node of this host, which on another cluster means another node.
    ctl.event(JobEvent::Started(run_info(8, &[HERE], 1)));
    let mut node = tunnel(&beta, "n1");
    let (knock, fds) = node.knock();
    assert!(matches!(knock, Knock::Attach(_)), "{knock:?}");
    assert!(fds.is_empty());
    node.send(&FromStep::Started);
    input.write_all(b"there\n").unwrap();
    assert_eq!(node.receive::<ToStep>(), ToStep::Stdin(b"there\n".to_vec()));
    drop(input);
    assert_eq!(node.receive::<ToStep>(), ToStep::StdinEnd);
    node.output(0, b"back\n");
    node.task(0, OK);
    node.ended(OK, NodeEnd::Ended);
    ctl.event(JobEvent::Finished(record(8, JobState::Completed, OK)));
    let done = srun.finish();
    assert_eq!(
        (done.code, done.out.as_str(), done.err.as_str()),
        (0, "back\n", "")
    );
    site.nobody_else_knocks();
}

fn salloc_on_another_cluster_names_it_to_its_command() {
    let site = Site::new();
    serve(site.ctl.try_clone().unwrap(), a_cluster("alpha", 0));
    let beta = site.neighbour("beta");
    let command = "echo $SLURM_CLUSTERS $SLURM_JOB_ID";
    let args = ["-M", "beta", "sh", "-c", command];
    let salloc = Running::quiet(site.command("salloc", &args));
    let (mut ctl, _) = greeted(&beta);
    ctl.submitted(9);
    ctl.event(JobEvent::Started(run_info(9, &[AWAY], 1)));
    assert!(matches!(ctl.request(), Request::Relinquish { .. }));
    ctl.reply(Reply::Failed(Vec::new()));
    ctl.event(JobEvent::Finished(record(9, JobState::Completed, OK)));
    let done = salloc.finish();
    assert_eq!((done.code, done.out.as_str()), (0, "beta 9\n"));
}

tests![
    sbatch_picks_the_cluster_that_starts_the_job_first,
    a_tie_goes_to_the_own_cluster_then_to_the_order_given,
    a_cluster_that_cannot_be_asked_or_refuses_is_left_out,
    srun_runs_tasks_on_another_cluster,
    salloc_on_another_cluster_names_it_to_its_command,
];
