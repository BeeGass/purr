//! Steps inside an allocation: numbering, sharing the job's resources, their environment,
//! their limits and records.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use purr_core::job::{EndCause, Exit, JobState, NodeEnd, StepId};
use purr_core::msg::CtlMsg;
use purr_core::spec::JobKind;
use purr_core::step::{FromStep, Knock, StepRequest, StepSpec};
use purr_core::time::Span;

use crate::fixture::{
    Client, Ctl, Job, Node, Streams, alive, core_cpus, line_of, read_all, request, step,
};

tests!(
    steps_share_the_job_in_turn,
    a_single_task_step_gets_the_clients_descriptors,
    a_step_has_a_time_limit_of_its_own,
    losing_its_client_ends_a_step_and_frees_its_share,
    a_batch_script_can_be_joined_and_takes_its_steps_with_it,
    ending_the_job_ends_its_steps,
    a_step_of_a_job_that_is_not_here_is_refused,
    tasks_are_bound_to_the_cpus_of_cpu_bind,
    a_bad_binding_starts_no_task_and_keeps_no_share,
    tasks_set_memory_policy_and_report_their_bindings,
    a_step_inherits_its_shards_but_an_explicit_empty_request_hides_them,
    one_cpu_steps_stay_disjoint_even_on_sibling_threads,
);

/// The CPUs of a list such as `0-1,16`.
fn cpus(list: &str) -> BTreeSet<usize> {
    let ranges = list
        .trim()
        .split(',')
        .map(|r| r.split_once('-').unwrap_or((r, r)));
    ranges
        .flat_map(|(a, b)| a.parse::<usize>().unwrap()..=b.parse().unwrap())
        .collect()
}

fn tasks_are_bound_to_the_cpus_of_cpu_bind() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let hardware = &node.hello.hardware;
    if u32::from(hardware.sockets) * u32::from(hardware.cores_per_socket) < 2 {
        println!("skipped: needs two cores");
        return;
    }
    let threads = core_cpus(&node);
    let mut job = Job::new(&node, JobKind::Alloc);
    job.alloc()[0].cores = [0, 1].into_iter().collect();
    job.alloc()[0].cpus = 2 * threads;
    job.launch(&mut node);
    let mine = std::fs::read_to_string("/proc/self/status").unwrap();
    let mine = mine
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
        .map(cpus)
        .unwrap();

    // The CPUs that each of two tasks may use, and what they said on standard error.
    let bound = |binding: &str| {
        let list = "sed -n 's/^Cpus_allowed_list:\\t//p' /proc/self/status";
        let mut spec = step(list, &job.work());
        spec.ntasks = Some(2);
        spec.tasks.overcommit = true;
        let binding = format!("SLURM_CPU_BIND={binding}\0");
        spec.env.extend_from_slice(binding.as_bytes());
        let outcome = ask(&node, &job, spec).finish();
        let said = |err, task| {
            let data = outcome.output.get(&(err, task));
            String::from_utf8_lossy(data.map_or(&[][..], Vec::as_slice)).into_owned()
        };
        let sets = [0, 1].map(|task| said(false, task));
        let errors = said(true, 0) + &said(true, 1);
        (sets, errors, format!("{outcome:?}"))
    };
    let (by_itself, errors, _) = bound("");
    let by_itself = by_itself.map(|l| cpus(&l));
    assert_eq!(errors, "");
    assert!(
        by_itself.iter().all(|c| c.len() == threads as usize),
        "{by_itself:?}"
    );
    assert!(by_itself[0].is_disjoint(&by_itself[1]), "{by_itself:?}");

    let (none, ..) = bound("quiet,none");
    assert_eq!(none.map(|l| cpus(&l)), [mine.clone(), mine.clone()]);

    let assigned: BTreeSet<_> = by_itself.iter().flatten().copied().collect();
    for mode in ["sockets", "ldoms", "rank_ldom"] {
        let (sets, errors, outcome) = bound(mode);
        assert!(errors.is_empty(), "{errors}");
        for set in sets {
            let cpus = cpus(&set);
            assert!(!cpus.is_empty() && cpus.is_subset(&assigned), "{outcome}");
        }
    }
    let one = *by_itself[1].first().unwrap();
    let (mapped, errors, _) = bound(&format!("verbose,map_cpu:{one}"));
    assert_eq!(mapped.map(|l| cpus(&l)), [[one].into(), [one].into()]);
    for task in [0, 1] {
        let said = format!("cpu-bind=MASK - n1, task {task:2} {task:2} [");
        assert!(errors.contains(&said), "{errors}");
    }
    assert_eq!(errors.matches("]: mask 0x").count(), 2, "{errors}");

    // Two steps at once, a core for each: the second keeps off what the first is bound to.
    let list = "sed -n 's/^Cpus_allowed_list:\\t//p' /proc/self/status; sleep 0.5";
    let mut spec = step(list, &job.work());
    spec.ntasks = Some(1);
    spec.cpus_per_task = Some(threads);
    let mut first = ask(&node, &job, spec.clone());
    first.wait_for(|m| *m == FromStep::Started);
    let second = ask(&node, &job, spec).finish();
    assert!(!second.waited, "{second:?}");
    let first = first.finish();
    assert!(
        cpus(&first.text(false)).is_disjoint(&cpus(&second.text(false))),
        "{first:?} {second:?}"
    );

    // What the job does not have binds nothing, and is said.
    let job_cpus: BTreeSet<usize> = by_itself.iter().flatten().copied().collect();
    if let Some(&other) = mine.difference(&job_cpus).next() {
        let (unbound, errors, outcome) = bound(&format!("map_cpu:{other}"));
        assert_eq!(
            unbound.map(|l| cpus(&l)),
            [mine.clone(), mine.clone()],
            "{outcome}"
        );
        assert!(
            errors.contains("outside of the job's allocation"),
            "{errors}"
        );
    }
    release(&mut node, &job);
}

fn a_step_inherits_its_shards_but_an_explicit_empty_request_hides_them() {
    use crate::fixture::fake_gpu;
    use purr_core::ids::GresIdx;
    use purr_core::job::DeviceAlloc;
    use purr_core::spec::{GresReq, Per};
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::new(&node, JobKind::Alloc);
    job.info.gres_names = vec!["gpu".into(), "shard".into()];
    job.info.peers[0].devices = vec![fake_gpu(10)];
    job.alloc()[0].devices = vec![DeviceAlloc {
        kind: GresIdx(1),
        device: 0,
        units: 4,
    }];
    job.launch(&mut node);
    let shards = |count| {
        Some(vec![GresReq {
            kind: "shard".into(),
            model: None,
            count,
            per: Per::Node,
        }])
    };
    let invoke = |gres| {
        let mut spec = step(
            "echo \"${CUDA_VISIBLE_DEVICES-unset}|${SLURM_STEP_GPUS-unset}|${SLURM_SHARDS_ON_NODE-unset}|${SLURM_JOB_GPUS-unset}\"",
            &job.work(),
        );
        spec.gres = gres;
        ask(&node, &job, spec).finish()
    };
    assert_eq!(invoke(None).text(false), "0|0|4|0\n");
    assert_eq!(invoke(shards(2)).text(false), "0|0|2|0\n");
    assert!(invoke(shards(5)).refused.is_some());
    assert_eq!(invoke(Some(Vec::new())).text(false), "|unset|unset|0\n");
    release(&mut node, &job);
}

fn one_cpu_steps_stay_disjoint_even_on_sibling_threads() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = Job::new(&node, JobKind::Alloc);
    let threads = core_cpus(&node);
    if threads == 1 {
        let hw = &node.hello.hardware;
        if u32::from(hw.sockets) * u32::from(hw.cores_per_socket) < 2 {
            println!("skipped: needs two CPUs");
            return;
        }
        job.alloc()[0].cores = [0, 1].into_iter().collect();
        job.alloc()[0].cpus = 2;
    }
    job.launch(&mut node);
    for kind in ["", "none", "cores"] {
        let mut spec = step(
            "sed -n 's/^Cpus_allowed_list:\\t//p' /proc/self/status; sleep 0.2",
            &job.work(),
        );
        spec.ntasks = Some(1);
        spec.cpus_per_task = Some(1);
        spec.env
            .extend_from_slice(format!("SLURM_CPU_BIND={kind}\0").as_bytes());
        let mut first = ask(&node, &job, spec.clone());
        first.wait_for(|msg| *msg == FromStep::Started);
        let second = ask(&node, &job, spec).finish();
        let first = first.finish();
        assert!(!second.waited, "{second:?}");
        let a = cpus(&first.text(false));
        let b = cpus(&second.text(false));
        assert_eq!((a.len(), b.len()), (1, 1), "{kind}: {first:?} {second:?}");
        assert!(a.is_disjoint(&b), "{kind}: {first:?} {second:?}");
    }
    release(&mut node, &job);
}

fn a_bad_binding_starts_no_task_and_keeps_no_share() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = allocation(&mut node);
    for (name, value, reason) in [
        ("SLURM_MEM_BIND", "map_mem:65535", "NUMA memory node"),
        ("SLURM_TRES_BIND", "gres/gpu:map:0", "GPU 0"),
        ("SLURM_CPU_BIND", "map_ldom:65535", "CPU domain"),
    ] {
        let mut spec = step("echo should-not-run > started", &job.work());
        spec.env
            .extend_from_slice(format!("{name}={value}\0").as_bytes());
        let refused = ask(&node, &job, spec).finish();
        assert!(
            refused
                .refused
                .as_deref()
                .is_some_and(|s| s.contains(reason)),
            "{refused:?}"
        );
        assert!(!job.work().join("started").exists());
    }
    let ordinary = ask(&node, &job, step("echo okay", &job.work())).finish();
    assert_eq!(ordinary.text(false), "okay\n", "{ordinary:?}");
    release(&mut node, &job);
}

fn tasks_set_memory_policy_and_report_their_bindings() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = allocation(&mut node);
    let mut spec = step(
        "echo $SLURM_MEM_BIND_TYPE $SLURM_MEM_BIND_VERBOSE $SLURM_CPU_BIND_TYPE $SLURM_CPU_BIND_LIST; \
         head -1 /proc/self/numa_maps | cut -d' ' -f2",
        &job.work(),
    );
    spec.env
        .extend_from_slice(b"SLURM_MEM_BIND=verbose,local\0SLURM_CPU_BIND=verbose,sockets\0");
    let out = ask(&node, &job, spec).finish();
    release(&mut node, &job);
    let errors = out.text(true);
    if errors.contains("cannot bind task memory")
        && (errors.contains("Operation not permitted")
            || errors.contains("Function not implemented"))
    {
        println!("skipped: kernel refused NUMA memory policy: {errors}");
        return;
    }
    assert!(
        out.text(false).starts_with("local verbose mask_cpu: 0x"),
        "{out:?}"
    );
    assert!(out.text(false).ends_with("\nlocal\n"), "{out:?}");
    assert!(
        errors.contains("cpu-bind=MASK") && errors.contains("mem-bind - n1"),
        "{errors}"
    );
}

/// An allocation of one core, as `salloc` holds it.
fn allocation(node: &mut Node) -> Job {
    let job = Job::new(node, JobKind::Alloc);
    job.launch(node);
    job
}

fn ask(node: &Node, job: &Job, spec: StepSpec) -> Client {
    Client::knock(node, &request(job, spec), &[])
}

fn release(node: &mut Node, job: &Job) -> purr_core::msg::Report {
    node.send(&CtlMsg::End {
        run: job.run(),
        cause: EndCause::Released(Exit::default()),
    });
    node.report(job.run())
}

fn steps_share_the_job_in_turn() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = allocation(&mut node);
    let work = job.work();
    let mut first = ask(&node, &job, step("echo $SLURM_STEP_ID; sleep 0.8", &work));
    first.wait_for(|m| *m == FromStep::Started);
    assert_eq!(first.outcome.granted.as_ref().map(|g| g.0), Some(0));

    let shown = "echo $SLURM_STEP_ID $SLURM_JOB_ID $SLURM_STEP_NUM_TASKS $SLURM_CPUS_ON_NODE";
    let mut second = ask(&node, &job, step(shown, &work));
    second.wait_for(|m| *m == FromStep::Waiting);

    let mut sharing = step("echo $SLURM_STEP_ID", &work);
    sharing.overlap = true;
    let sharing = ask(&node, &job, sharing).finish();
    assert_eq!(sharing.text(false), "1\n", "numbered when it starts");

    let immediate = Knock::Step(Box::new(StepRequest {
        job: job.run().job,
        spec: step("true", &work),
        immediate: true,
    }));
    let immediate = Client::knock(&node, &immediate, &[]).finish();
    assert_eq!(
        immediate.refused.as_deref(),
        Some("Requested nodes are busy")
    );
    let mut greedy = step("true", &work);
    greedy.ntasks = Some(1000);
    let greedy = ask(&node, &job, greedy).finish();
    assert_eq!(
        greedy.refused.as_deref(),
        Some("More processors requested than permitted")
    );

    assert_eq!(first.finish().text(false), "0\n");
    let second = second.finish();
    assert!(second.waited);
    let want = format!("2 {} 1 {}\n", job.run().job, job.info.alloc.nodes[0].cpus);
    assert_eq!(second.text(false), want);

    let report = release(&mut node, &job);
    let ids: Vec<(StepId, JobState, &str)> = report
        .steps
        .iter()
        .map(|s| (s.id, s.state, s.name.as_str()))
        .collect();
    let done = JobState::Completed;
    assert_eq!(
        ids,
        [0, 1, 2].map(|n| (StepId::Num(n), done, "sh")),
        "{report:?}"
    );
}

fn a_single_task_step_gets_the_clients_descriptors() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = allocation(&mut node);
    let spec = step("echo direct; echo aside >&2; exit 4", &job.work());
    let (client, streams) = Streams::attach(&node, &request(&job, spec));
    assert_eq!(read_all(streams.stdout), "direct\n");
    assert_eq!(read_all(streams.stderr), "aside\n");
    let outcome = client.finish();
    assert!(outcome.output.is_empty());
    assert_eq!(
        outcome.ended.map(|e| e.0),
        Some(Exit { code: 4, signal: 0 })
    );
    release(&mut node, &job);
}

fn a_step_has_a_time_limit_of_its_own() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = allocation(&mut node);
    let mut spec = step("sleep 30", &job.work());
    spec.limit = Some(Span::from_secs(1));
    let start = Instant::now();
    let outcome = ask(&node, &job, spec).finish();
    assert!(start.elapsed() < Duration::from_secs(4));
    assert_eq!(outcome.ended.map(|e| e.1), Some(NodeEnd::TimeLimit));
    let err = outcome.text(true);
    let notice = format!(
        "slurmstepd: error: *** STEP {}.0 ON n1 CANCELLED AT ",
        job.run().job
    );
    assert!(err.starts_with(&notice), "{err}");
    // The job goes on.
    let next = ask(&node, &job, step("echo still here", &job.work())).finish();
    assert_eq!(next.text(false), "still here\n");
    let report = release(&mut node, &job);
    assert_eq!(report.end, NodeEnd::Ended);
    assert_eq!(report.steps[0].state, JobState::Timeout);
}

fn losing_its_client_ends_a_step_and_frees_its_share() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = allocation(&mut node);
    let work = job.work();
    let holder = ask(&node, &job, step("echo $$ > pid; exec sleep 30", &work));
    let pid: u32 = line_of(&work.join("pid")).parse().unwrap();
    let mut gone = ask(&node, &job, step("echo never > never", &work));
    gone.wait_for(|m| *m == FromStep::Waiting);
    let mut last = ask(&node, &job, step("echo after", &work));
    last.wait_for(|m| *m == FromStep::Waiting);
    drop(gone);
    std::thread::sleep(Duration::from_millis(100));
    drop(holder);
    assert_eq!(last.finish().text(false), "after\n");
    assert!(!alive(pid));
    assert!(
        !work.join("never").exists(),
        "the step of the client that left"
    );
    let report = release(&mut node, &job);
    assert_eq!(report.steps[0].state, JobState::Cancelled);
    assert_eq!(report.steps.len(), 2, "{report:?}");
}

fn a_batch_script_can_be_joined_and_takes_its_steps_with_it() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = Job::batch(&node, "#!/bin/sh\nsleep 1\n");
    let run = job.launch(&mut node);
    let work = job.work();
    let mut inside = ask(
        &node,
        &job,
        step("echo $SLURM_JOB_ID; exec sleep 30", &work),
    );
    inside.wait_for(|m| *m == FromStep::Started);
    let report = node.report(run);
    let outcome = inside.finish();
    assert_eq!(outcome.text(false), format!("{}\n", run.job));
    assert_eq!(outcome.ended.map(|e| e.0.signal), Some(15));
    let states: Vec<(StepId, JobState)> = report.steps.iter().map(|s| (s.id, s.state)).collect();
    assert_eq!(
        states,
        [
            (StepId::Batch, JobState::Completed),
            (StepId::Num(0), JobState::Cancelled)
        ]
    );
    assert_eq!((report.end, report.exit), (NodeEnd::Ended, Exit::default()));
}

fn ending_the_job_ends_its_steps() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let job = allocation(&mut node);
    let mut running = ask(&node, &job, step("echo up; exec sleep 30", &job.work()));
    running.wait_for(|m| matches!(m, FromStep::Output { .. }));
    node.send(&CtlMsg::End {
        run: job.run(),
        cause: EndCause::Cancelled(0),
    });
    let outcome = running.finish();
    assert!(outcome.text(true).contains("DUE to SIGNAL Terminated ***"));
    node.report_unconfirmed(job.run());
    let late = ask(&node, &job, step("true", &job.work())).finish();
    assert_eq!(
        late.refused.as_deref(),
        Some("Job/step already completing or completed")
    );
    node.send(&CtlMsg::Confirm(job.run()));
}

fn a_step_of_a_job_that_is_not_here_is_refused() {
    let ctl = Ctl::new();
    let node = ctl.node("n1");
    let job = Job::new(&node, JobKind::Alloc);
    let start = Instant::now();
    let outcome = ask(&node, &job, step("true", &job.work())).finish();
    assert_eq!(outcome.refused.as_deref(), Some("Invalid job id specified"));
    assert!(start.elapsed() < Duration::from_secs(4));
}
