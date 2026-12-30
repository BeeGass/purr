//! Conformance tests comparing `Purr.Hospitality` in Lean (`proof/Conform/Main.lean`)
//! against the live Rust `purr_core::sched::Scheduler` eviction logic and
//! `purr_core::machine::Core` deadline-capped arrival grants.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;

use purr_core::cluster::{ClusterConfig, NodeConfig, PartitionConfig, SelectBy, Sharing};
use purr_core::ids::{ConnId, JobId, NodeIdx, PartIdx, Run};
use purr_core::job::{EndCause, Exit, NodeEnd};
use purr_core::machine::{Caller, Core, Effect, Input};
use purr_core::msg::{CtlMsg, Hardware, NodeHello, NodeMsg, Reply, Report, Request};
use purr_core::sched::{NodeInput, Scheduler, Start};
use purr_core::spec::{Cred, JobKind, JobSpec, MemReq, Resources};
use purr_core::state::State;
use purr_core::time::{Span, Time};

fn conform_bin() -> Option<PathBuf> {
    if let Some(given) = std::env::var_os("PURR_CONFORM") {
        let path = PathBuf::from(given);
        if path.is_file() {
            return Some(path);
        }
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proof/.lake/build/bin/conform");
    path.is_file().then_some(path)
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Session {
    fn start(bin: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let mut child = Command::new(bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().ok_or("missing conform stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("missing conform stdout")?);
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    fn ask(&mut self, line: &str) -> Result<String, Box<dyn std::error::Error>> {
        writeln!(self.stdin, "{line}")?;
        self.stdin.flush()?;
        let mut out = String::new();
        self.stdout.read_line(&mut out)?;
        Ok(out.trim().to_owned())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn mem_res(cpus: u32, mem_mb: u64) -> Resources {
    Resources {
        min_nodes: 1,
        max_nodes: Some(1),
        ntasks: Some(1),
        cpus_per_task: Some(cpus),
        mem: Some(MemReq::PerNode(mem_mb)),
        ..Resources::default()
    }
}

fn run_sched(s: &mut Scheduler, now: i64) -> Vec<Start> {
    let mut starts = Vec::new();
    while s.is_stale() {
        s.refill(25);
        s.run(Time(now), usize::MAX, &mut starts, &mut Vec::new());
    }
    starts
}

fn make_sched(mem_mb: u64) -> Scheduler {
    let name = "n0".to_owned();
    let cfg = NodeConfig::simple(&name, 16, 2, mem_mb);
    let nodes = [NodeInput {
        cfg: Some(Arc::new(cfg)),
        caches: vec![(0..16).collect()],
        usable: true,
    }];
    let main = PartitionConfig::simple("main", vec![name.clone()]);
    let mut spare = PartitionConfig::simple("spare", vec![name]);
    spare.sharing = Sharing {
        spare: true,
        ..Sharing::default()
    };
    let parts = [
        Some((main, vec![NodeIdx(0)])),
        Some((spare, vec![NodeIdx(0)])),
    ];
    Scheduler::new(
        &nodes,
        &parts,
        SelectBy::Core,
        true,
        100,
        &|_| None,
        Time(0),
    )
}

#[test]
fn hospitality_eviction_and_capped_grant_conform_to_lean() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(bin) = conform_bin() else {
        eprintln!("SKIPPED: build proof/.lake/build/bin/conform first");
        return Ok(());
    };
    let mut ses = Session::start(&bin)?;

    // 1. Live Scheduler::send_away vs Lean hospitality-pick (exact evicted IDs + coverage).
    let scenarios: &[(&[u64], u64, u64)] = &[
        (&[30, 1, 1], 17, 48),
        (&[10, 10, 10], 15, 30),
        (&[2, 2, 2], 4, 6),
    ];
    for &(guest_gbs, owner_gb, total_gb) in scenarios {
        let mut s = make_sched(total_gb * 1000);
        let mut used = 0_u64;
        let mut started = Vec::new();
        for (idx, &gb) in guest_gbs.iter().enumerate() {
            let id = JobId(idx as u32 + 1);
            s.enqueue(
                id,
                1,
                &[PartIdx(1)],
                &mem_res(2, gb * 1000),
                Span::from_secs(100),
                false,
                None,
                Time(0),
                &|_| None,
                &|_| Some(NodeIdx(0)),
            );
            let out = run_sched(&mut s, 0);
            assert_eq!(out.iter().map(|st| st.job).collect::<Vec<_>>(), vec![id]);
            started.push(id);
            used += gb;
        }
        let owner = JobId(guest_gbs.len() as u32 + 1);
        s.enqueue(
            owner,
            1,
            &[PartIdx(0)],
            &mem_res(2, owner_gb * 1000),
            Span::from_secs(100),
            false,
            None,
            Time(0),
            &|_| None,
            &|_| Some(NodeIdx(0)),
        );
        assert!(
            run_sched(&mut s, 0).is_empty(),
            "owner must wait for guests"
        );
        let mut evicted: Vec<u32> = s.take_evicted().into_iter().map(|j| j.0).collect();
        evicted.sort_unstable();

        let short = owner_gb - (total_gb - used);
        // Lean expects guests ordered newest-to-oldest (descending arrival number).
        let mut cmd = format!("hospitality-pick {short} {}", guest_gbs.len());
        for (idx, &gb) in guest_gbs.iter().enumerate().rev() {
            let id = idx as u32 + 1;
            write!(cmd, " {id} {id} 0 {gb}")?;
        }
        let got = ses.ask(&cmd)?;
        let mut parts = got.split_whitespace();
        let chosen_sum: u64 = parts.next().ok_or("missing chosen_sum")?.parse()?;
        let pruned_sum: u64 = parts.next().ok_or("missing pruned_sum")?.parse()?;
        let lean_ids_raw = parts.next().ok_or("missing pruned_ids")?;
        let mut lean_ids: Vec<u32> = Vec::new();
        for tok in lean_ids_raw.trim_matches(['[', ']']).split(',') {
            if !tok.is_empty() {
                lean_ids.push(tok.parse()?);
            }
        }
        lean_ids.sort_unstable();
        assert!(chosen_sum >= short && pruned_sum >= short && pruned_sum <= chosen_sum);
        assert_eq!(evicted, lean_ids, "guests={guest_gbs:?} owner={owner_gb}");
        assert_eq!(started.len(), guest_gbs.len());
    }

    // 2. Live Core::handle/settle arrival with deadline + time_min vs Lean hospitality-cap.
    let grace = Span::from_secs(5);
    let mut cfg = ClusterConfig {
        name: "hosp".into(),
        nodes: vec![NodeConfig::simple("n0", 16, 2, 48_000)],
        partitions: vec![PartitionConfig::simple("main", vec!["n0".into()])],
        ..ClusterConfig::default()
    };
    cfg.params.requeue = true;
    cfg.params.kill_wait = grace;
    cfg.params.over_time = grace;
    let mut spare = PartitionConfig::simple("spare", vec!["n0".into()]);
    spare.sharing.spare = true;
    spare.sharing.grace = grace;
    cfg.partitions.push(spare);

    let mut core = Core::new(cfg, State::default(), Time(0));
    core.settle(Time(0));
    let _ = core.take();
    core.handle(
        Time(0),
        Input::Hello {
            conn: ConnId(100),
            hello: Box::new(NodeHello {
                name: "n0".into(),
                version: String::new(),
                epoch: [1; 16],
                hardware: Hardware {
                    sockets: 1,
                    cores_per_socket: 16,
                    threads_per_core: 2,
                    mem_mb: 48_000,
                    ..Hardware::default()
                },
                running: Vec::new(),
                finished: Vec::new(),
            }),
        },
    );
    core.settle(Time(0));
    let _ = core.take();

    let caller = Caller::from(Cred {
        uid: 1000,
        gid: 1000,
        groups: Vec::new(),
    });
    let mut guest = JobSpec {
        kind: JobKind::Batch,
        name: "guest".into(),
        cred: caller.cred.clone(),
        partitions: vec!["spare".into()],
        limit: Some(Span::from_secs(600)),
        res: mem_res(4, 30_000),
        ..JobSpec::default()
    };
    guest.res.min_nodes = 1;
    core.handle(
        Time(0),
        Input::Request {
            conn: ConnId(1),
            caller: caller.clone(),
            request: Request::Submit(Box::new(guest)),
        },
    );
    core.settle(Time(0));
    let out = core.take();
    let guest_id = out
        .effects
        .iter()
        .find_map(|e| match e {
            Effect::Reply(ConnId(1), Reply::Submitted { job, .. }) => Some(*job),
            _ => None,
        })
        .ok_or("guest not submitted")?;

    let wall = Span::from_secs(200);
    let minimum = Span::from_secs(60);
    let deadline = Time::from_secs(100);
    let mut owner = JobSpec {
        kind: JobKind::Batch,
        name: "owner".into(),
        cred: caller.cred.clone(),
        partitions: vec!["main".into()],
        limit: Some(wall),
        deadline: Some(deadline),
        res: mem_res(4, 30_000),
        ..JobSpec::default()
    };
    owner.res.set_extras(|e| e.time_min = Some(minimum));
    core.handle(
        Time(0),
        Input::Request {
            conn: ConnId(2),
            caller,
            request: Request::Submit(Box::new(owner)),
        },
    );
    core.settle(Time(0));
    let out = core.take();
    let owner_id = out
        .effects
        .iter()
        .find_map(|e| match e {
            Effect::Reply(ConnId(2), Reply::Submitted { job, .. }) => Some(*job),
            _ => None,
        })
        .ok_or("owner not submitted")?;
    assert!(
        out.effects.iter().any(|e| matches!(
            e,
            Effect::ToNode(NodeIdx(0), CtlMsg::End { run, cause: EndCause::Yield })
                if run.job == guest_id
        )),
        "guest must be told to yield"
    );

    // Guest finishes exiting at t = 10s so the arriving owner starts with a capped grant.
    let now = Time::from_secs(10);
    core.handle(
        now,
        Input::Node {
            conn: ConnId(100),
            node: NodeIdx(0),
            msg: NodeMsg::Report(Box::new(Report {
                run: Run {
                    job: guest_id,
                    attempt: 0,
                },
                end: NodeEnd::Yielded,
                exit: Exit::default(),
                ..Report::default()
            })),
        },
    );
    core.settle(now);
    let out = core.take();
    let launched = out
        .effects
        .iter()
        .find_map(|e| match e {
            Effect::Launch { info, .. } if info.run.job == owner_id => Some(info),
            _ => None,
        })
        .ok_or("owner must launch after guest leaves")?;
    let latest = deadline - minimum;
    let effective_wall = wall.0 - grace.0;
    let lean = ses.ask(&format!(
        "hospitality-cap {} {} {} {} {}",
        effective_wall, latest.0, minimum.0, grace.0, now.0
    ))?;
    let mut parts = lean.split_whitespace();
    let lean_grant: i64 = parts.next().ok_or("missing grant")?.parse()?;
    let lean_end: i64 = parts.next().ok_or("missing end")?.parse()?;
    assert_eq!(launched.alloc.grace, Span(0));
    let job_limit = core
        .state()
        .jobs
        .get(owner_id)
        .ok_or("missing owner job")?
        .limit;
    assert_eq!(job_limit.0, lean_grant);
    assert_eq!(now.0 + job_limit.0 + grace.0, lean_end);
    Ok(())
}
