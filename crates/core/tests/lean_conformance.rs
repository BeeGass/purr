//! The scheduler and its Lean model, given the same commands, must decide the same: the
//! same jobs started on the same nodes with the same amounts, the same planned starts,
//! the same reasons and the same free resources.
//!
//! The model is the program `conform` in `proof/`. It is built with `lake` when the
//! tests run; without Lean they are skipped. `proof/README.md` says what the model
//! covers.
//!
//! `PURR_CONFORM_CASES` sets the number of random problems of each test,
//! `PURR_CONFORM` names a program built beforehand.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::env;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, OnceLock};

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::{Index, select};
use proptest::test_runner::TestRunner;

use purr_core::bits::BitSet;
use purr_core::cluster::{
    CountConfig, DeviceConfig, NodeConfig, PartitionConfig, PartitionState, SelectBy,
};
use purr_core::ids::{GresIdx, JobId, NodeIdx, PartIdx};
use purr_core::job::{Alloc, Reason};
use purr_core::sched::{Impossible, NodeInput, Scheduler, Skyline, Start, Waiting};
use purr_core::spec::{GresReq, MemReq, Per, Resources};
use purr_core::time::{Span, Time};

#[path = "lean_conformance/problems.rs"]
mod problems;
#[path = "lean_conformance/skylines.rs"]
mod skylines;
#[path = "lean_conformance/words.rs"]
mod words;
#[path = "lean_conformance/world.rs"]
mod world;

use problems::problem;
use skylines::{compare_skylines, sky_problem};
use world::compare;

/// The resource names of every problem. "zz" is requested now and then and is not one.
const GRES: [&str; 6] = ["gpu", "shard", "mps", "lic", "fpga", "bb"];

// --- the model program ---------------------------------------------------------------

/// The program, built once, or `None` with a message if Lean is not installed.
fn program() -> Option<&'static Path> {
    static PROGRAM: OnceLock<Option<PathBuf>> = OnceLock::new();
    PROGRAM.get_or_init(build).as_deref()
}

fn build() -> Option<PathBuf> {
    if let Some(given) = env::var_os("PURR_CONFORM") {
        return Some(given.into());
    }
    let in_path = env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .map(|dir| dir.join("lake"))
            .find(|lake| lake.is_file())
    });
    let elan = env::var_os("HOME").map(|home| Path::new(&home).join(".elan/bin/lake"));
    let Some(lake) = in_path.or(elan.filter(|lake| lake.is_file())) else {
        // Written directly, because the test harness swallows what `eprintln!` says.
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: the comparison with the Lean model needs `lake`, which is not installed"
        );
        return None;
    };
    let proof = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proof");
    let built = Command::new(lake)
        .args(["build", "conform"])
        .current_dir(&proof)
        .output();
    let complaint = match &built {
        Ok(out) if out.status.success() => None,
        Ok(out) => Some(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )),
        Err(e) => Some(e.to_string()),
    };
    assert!(
        complaint.is_none(),
        "the Lean model does not build:\n{complaint:?}"
    );
    Some(proof.join(".lake/build/bin/conform"))
}

/// A running model. It ends when its input is closed, so none is left behind even if
/// the tests are killed.
struct Model {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Model {
    fn start(program: &Path) -> io::Result<Self> {
        let mut child = Command::new(program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take();
        let output = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        Ok(Self {
            child,
            input,
            output: BufReader::new(output),
        })
    }

    fn ask(&mut self, line: &str) -> io::Result<String> {
        let input = self.input.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        writeln!(input, "{line}")?;
        input.flush()?;
        let mut answer = String::new();
        if self.output.read_line(&mut answer)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        answer.truncate(answer.trim_end().len());
        Ok(answer)
    }

    /// Fails unless the model answers `line` with `expected`.
    fn agree(&mut self, line: &str, expected: &str) -> Result<(), TestCaseError> {
        let answer = self
            .ask(line)
            .map_err(|e| TestCaseError::fail(format!("the model is gone at `{line}`: {e}")))?;
        prop_assert!(
            answer == expected,
            "after `{line}`\n  model: {answer}\n  code:  {expected}"
        );
        Ok(())
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.child.wait();
    }
}

fn cases(default: u32) -> u32 {
    let given = env::var("PURR_CONFORM_CASES").ok();
    given.and_then(|n| n.parse().ok()).unwrap_or(default)
}

/// Runs a property against one model process.
fn against_model<S: Strategy>(
    default_cases: u32,
    strategy: &S,
    test: impl Fn(&mut Model, S::Value) -> Result<(), TestCaseError>,
) -> Result<(), String> {
    let Some(program) = program() else {
        return Ok(());
    };
    let model = RefCell::new(Model::start(program).map_err(|e| e.to_string())?);
    let config = ProptestConfig {
        cases: cases(default_cases),
        source_file: Some(file!()),
        ..ProptestConfig::default()
    };
    let result = TestRunner::new(config).run(strategy, |case| test(&mut model.borrow_mut(), case));
    result.map_err(|failure| failure.to_string())
}

#[test]
fn every_batch_certificate_has_a_tight_bound_and_the_same_split() {
    use purr_core::{ids::Run, service::balance::distribute};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let rates = [1u64, 90, 1000, 49_999_999, 1u64 << 32, u64::MAX];
    for a in rates {
        for b in rates {
            for c in rates {
                for n in [3, 7, 101, 65536, u32::MAX] {
                    let workers = [a, b, c]
                        .into_iter()
                        .enumerate()
                        .map(|(i, r)| {
                            (
                                Run {
                                    job: JobId(i as u32 + 1),
                                    attempt: 0,
                                },
                                r,
                            )
                        })
                        .collect();
                    let plan = distribute(workers, n).unwrap();
                    let input = plan
                        .shares
                        .iter()
                        .map(|v| v.rate.to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let output = plan
                        .shares
                        .iter()
                        .map(|v| v.items.to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    model
                        .agree(&format!("balance {n} {} 3 {input}", plan.ms), &output)
                        .unwrap();
                    model
                        .agree(&format!("balance {n} {} 3 {input}", plan.ms + 1), "invalid")
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn idle_report_freshness_agrees_with_the_model() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for age in [i64::MIN, -1, 0, 1, 14999, 15000, 15001, i64::MAX] {
        for interval in [i64::MIN, -1, 0, 1, 1000, i64::MAX] {
            for busy in [0u8, 1, 99, 100, 255] {
                for frozen in [false, true] {
                    let observed =
                        purr_core::work::idle_sample(Span(age), Span(interval), busy, frozen);
                    model
                        .agree(
                            &format!("idle {age} {interval} {busy} {}", u8::from(frozen)),
                            &observed.map_or_else(|| "-".to_owned(), |v| v.0.to_string()),
                        )
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn warning_thresholds_and_low_clock_intervals_agree() {
    use purr_core::job::StepId;
    use purr_core::work::{Symptom, Thresholds, clock_sample};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for limit in [0, 1, 300, u32::MAX] {
        let policy = Thresholds {
            launch_ms: limit,
            fence_ms: limit,
            clock_mhz: limit,
        };
        for value in [0, 1, 299, 300, 301, u32::MAX] {
            for symptom in [
                Symptom::Clock(0, value),
                Symptom::Launch(StepId::Batch, value.into()),
                Symptom::Fence(StepId::Num(1), value.into()),
            ] {
                let kind = u8::from(matches!(symptom, Symptom::Clock(..)));
                for now in [1, 2, 1001, 1002, 15002, 15003, i64::MAX] {
                    for n in [1u8, 2, 3, 254, 255] {
                        let (at, count) = clock_sample(Time(now), Some((Time(2), n)));
                        model
                            .agree(
                                &format!("slow {kind} {limit} {value} {now} 2 {n}"),
                                &format!("{} {} {count}", symptom.exceeds(policy), at.0),
                            )
                            .unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn domain_width_agrees_with_the_model() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for groups in (0..=32).chain([4096, 65536, 1_000_000]) {
        for maximum in (0..=32).chain([4096, 65536, u32::MAX]) {
            let n = purr_core::domains::width(groups, maximum);
            model
                .agree(&format!("domains {groups} {maximum}"), &n.to_string())
                .unwrap();
        }
    }
}

#[test]
fn verified_rows_and_frame_order_agree_with_the_model() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for n in 0..=10 {
        for bits in 0..(1u32 << n) {
            let mut line = format!("rows {n}");
            let bytes = (0..n)
                .map(|i| {
                    if bits & (1 << i) == 0 {
                        line.push_str(" 0");
                        b'x'
                    } else {
                        line.push_str(" 1");
                        b'\n'
                    }
                })
                .collect::<Vec<_>>();
            model
                .agree(&line, &purr_core::artifact::rows(&bytes).to_string())
                .unwrap();
        }
    }
    let edges = [0, 1, 2, 3, 100, u64::MAX - 1, u64::MAX];
    for expected in edges {
        for first in edges {
            for last in edges {
                let answer = purr_core::news::next_ticket(expected, first, last)
                    .map_or_else(|| "-".to_owned(), |n| n.to_string());
                model
                    .agree(&format!("frame {expected} {first} {last}"), &answer)
                    .unwrap();
            }
        }
    }
}

#[test]
fn pressure_rank_agrees_with_the_model() {
    use purr_core::pressure::{Sample, cost, per_mille};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let amounts = [0, 1, 999, 1000, 10_000, 1_000_000, u64::MAX];
    for reserved in amounts {
        for measured in amounts {
            for capacity in [0, 1, 1000, u32::MAX] {
                let load = per_mille(reserved, measured, capacity);
                for miss in [true, false] {
                    for local in [0, 1, 140, 150, 99_999, 100_000, u32::MAX] {
                        let sample = Sample {
                            inlet: local,
                            gpu: local,
                            queue_us: local,
                            ..Sample::default()
                        };
                        let score = cost(miss, load, measured, Some(&sample));
                        let line = format!(
                            "pressure {reserved} {measured} {capacity} {} {measured} {local} {local} {local}",
                            u8::from(miss)
                        );
                        model.agree(&line, &format!("{load} {score}")).unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn cancellation_relay_admission_agrees_with_the_model() {
    use purr_core::ids::Run;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let runs = || {
        [1, 2].into_iter().flat_map(|job| {
            [0, 1, u32::MAX].map(|attempt| Run {
                job: JobId(job),
                attempt,
            })
        })
    };
    for bound in runs() {
        for offered in runs() {
            for rank in [0, 1, 16, 65535] {
                for flags in 0..16 {
                    let [present, ctl, verified, live] = [1, 2, 4, 8].map(|b| flags & b != 0);
                    let ok = purr_core::fanout::admit_cancel(
                        present.then_some((bound, rank)),
                        offered,
                        ctl,
                        verified,
                        live,
                    );
                    let command = format!(
                        "cancel-relay {} {} {rank} {} {} {} {} {} {}",
                        bound.job,
                        bound.attempt,
                        u8::from(present),
                        offered.job,
                        offered.attempt,
                        u8::from(ctl),
                        u8::from(verified),
                        u8::from(live)
                    );
                    model
                        .agree(&command, if ok { "yes" } else { "no" })
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn queue_reorder_agrees_with_the_model() {
    use purr_core::machine::top::{adjust, ceiling};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let ids = [1, 2, 3, u32::MAX];
    let scores = [1, 2, 3, 1_000_000, u32::MAX - 1];
    for id in ids {
        for other in ids {
            for score in scores {
                for prev in [
                    None,
                    Some((1, 1)),
                    Some((2, 2)),
                    Some((3, 1_000_000)),
                    Some((u32::MAX, u32::MAX - 1)),
                ] {
                    let result = ceiling(
                        JobId(id),
                        (JobId(other), score),
                        prev.map(|(p, s)| (JobId(p), s)),
                    );
                    let before = prev.map_or_else(|| "-".to_owned(), |(p, s)| format!("{p} {s}"));
                    let expected = result.map_or_else(|| "-".to_owned(), |v| v.to_string());
                    model
                        .agree(
                            &format!("reorder-slot {id} {other} {score} {before}"),
                            &expected,
                        )
                        .unwrap();
                }
            }
        }
    }
    for nice in [-2_147_483_645, -10, 0, 10, 2_147_483_645] {
        for priority in scores {
            for base in [0, 1, 1_000_000, 4_294_967_295, 2 * i128::from(i64::MAX)] {
                for cap in [0, 1, 2, 1_000_000, u32::MAX - 1, u32::MAX] {
                    let result = adjust(nice, priority, base, cap);
                    let expected =
                        result.map_or_else(|| "-".to_owned(), |(n, p)| format!("{n} {p}"));
                    model
                        .agree(
                            &format!("reorder-nice {nice} {priority} {base} {cap}"),
                            &expected,
                        )
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn relay_tree_and_image_gate_agree_with_the_model() {
    use purr_core::fanout::{parent, verified};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for width in 0..=17 {
        for rank in [0, 1, 2, 3, 7, 16, 65535, 65536] {
            for mask in 0..16 {
                let count = (rank + width + mask) % 6;
                let hits = [1, 2, 4, 8].map(|bit| mask & bit != 0);
                let mut line = format!("relay {width} {rank} {count} 4");
                for hit in hits {
                    line.push_str(if hit { " 1" } else { " 0" });
                }
                let from = parent(width, rank).map_or_else(|| "-".to_owned(), |n| n.to_string());
                let ok = if verified(count, &hits) { "yes" } else { "no" };
                model.agree(&line, &format!("{from} {ok}")).unwrap();
            }
        }
    }
}

#[test]
fn relocation_cutoff_agrees_with_the_model() {
    use purr_core::work::Relocation;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for previous in [0, 1, 2, u32::MAX - 1, u32::MAX] {
        for current in [0, 1, 2, 3, u32::MAX] {
            for now in [0, 1, 1000, 1001, Time::FAR.0] {
                for limit in [0, 1, 1000, 1001, Time::FAR.0] {
                    let m = Relocation {
                        attempt: previous,
                        target: purr_core::ids::Run::default(),
                        source: NodeIdx(0),
                        destination: NodeIdx(1),
                        until: Time(limit),
                    };
                    let ok = m.applies(current, Time(now));
                    model
                        .agree(
                            &format!("relocate {previous} {current} {now} {limit}"),
                            if ok { "yes" } else { "no" },
                        )
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn membership_fence_agrees_with_the_model() {
    use purr_core::ids::Run;
    use purr_core::service::{Membership, Plan};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let runs = [
        Run {
            job: JobId(1),
            attempt: 0,
        },
        Run {
            job: JobId(1),
            attempt: 1,
        },
        Run {
            job: JobId(2),
            attempt: u32::MAX,
        },
    ];
    let packed = |r: Run| (u64::from(r.job.0) << 32) + u64::from(r.attempt);
    let list = |xs: &[Run]| {
        let mut line = xs.len().to_string();
        for run in xs {
            line.push(' ');
            line.push_str(&packed(*run).to_string());
        }
        line
    };
    for elastic in [true, false] {
        for desired in 0..=3 {
            for mask in 0..8 {
                let m = Membership {
                    base: JobId(1),
                    plan: Plan {
                        replicas: 1,
                        spares: 0,
                        capacity: 3,
                        elastic,
                    },
                    desired,
                    generation: 20,
                    enabled: vec![JobId(1), JobId(2)],
                    ready: vec![runs[1], runs[2]],
                    joined: runs
                        .into_iter()
                        .enumerate()
                        .filter_map(|(i, r)| (mask & (1 << i) != 0).then_some(r))
                        .collect(),
                    saved: None,
                    baselines: Vec::new(),
                    confirmed: None,
                    balance: None,
                };
                for requested in [0, 19, 20, 21, u64::MAX] {
                    for run in runs {
                        let line = format!(
                            "member {} 20 {requested} {} {desired} {} {}",
                            u8::from(elastic),
                            packed(run),
                            list(m.active()),
                            list(&m.joined)
                        );
                        model
                            .agree(
                                &line,
                                if m.permits(run, requested) {
                                    "yes"
                                } else {
                                    "no"
                                },
                            )
                            .unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn group_commit_agrees_with_the_model() {
    use purr_core::spec::Group;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let mut check = |group: Group, ids: &[JobId]| {
        let mut line = format!("group {} {} {}", group.first.0, group.count, ids.len());
        for job in ids {
            line.push(' ');
            line.push_str(&job.0.to_string());
        }
        let ok = group.complete(ids.iter().copied());
        model.agree(&line, if ok { "yes" } else { "no" }).unwrap();
    };
    // Every length-0..4 list drawn from a five-ID window, including
    // duplicates, two out-of-range IDs and all permutations.
    for n in 0..=4 {
        for mut k in 0..5u32.pow(n) {
            let ids: Vec<_> = (0..n)
                .map(|_| {
                    let id = JobId(20 + k % 5);
                    k /= 5;
                    id
                })
                .collect();
            check(
                Group {
                    first: JobId(21),
                    count: 3,
                },
                &ids,
            );
        }
    }
    for first in [0, 3, u32::MAX - 32, u32::MAX - 31, u32::MAX] {
        for count in 0..=33 {
            let group = Group {
                first: JobId(first),
                count,
            };
            let mut ids: Vec<_> = group.jobs().collect();
            ids.reverse();
            check(group, &ids);
            ids.push(JobId(first));
            check(group, &ids);
        }
    }
}

#[test]
fn credit_debits_and_uncommitted_balances_agree_with_the_model() {
    use purr_core::credits::{Balance, Price};
    use purr_core::time::{Span, Time};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let amounts = [0, 1, 2, 37, 1_000_000, u64::MAX];
    for rate in amounts {
        for reserve in amounts {
            let price = Price {
                rate,
                reserve,
                eligible: Time(0),
                percent: 100,
            };
            for ms in [0, 1, 999, 1000, 1001, 60_000, i64::MAX] {
                let due = price.debit(Span(ms));
                for total in amounts {
                    let balance = Balance {
                        spent: rate,
                        reserved: reserve,
                    };
                    let free = balance.available(total);
                    let cmd = format!("credits {rate} {reserve} {ms} {total} {rate}");
                    model.agree(&cmd, &format!("{due} {free}")).unwrap();
                }
            }
        }
    }
}

#[test]
fn six_counter_overlap_agrees_with_the_model() {
    use purr_core::pairing::Load;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let fields = [None, Some(0), Some(17), Some(50), Some(100)];
    let mut seen = 0;
    for x in fields {
        for y in fields {
            for a in fields {
                for b in fields {
                    let ask = Load {
                        compute: 85,
                        resident: 40,
                        memory: x,
                        tensor: y,
                        pcie: a,
                        nvlink: b,
                    };
                    let live = Load {
                        compute: 20,
                        resident: 30,
                        memory: a,
                        tensor: b,
                        pcie: y,
                        nvlink: x,
                    };
                    for pressure in [Some(live), None] {
                        let expected = ask.interference(pressure);
                        let desired = [
                            85,
                            40,
                            x.unwrap_or(0),
                            y.unwrap_or(0),
                            a.unwrap_or(0),
                            b.unwrap_or(0),
                        ];
                        let actual = if pressure.is_some() {
                            [
                                20,
                                30,
                                a.unwrap_or(50),
                                b.unwrap_or(50),
                                y.unwrap_or(50),
                                x.unwrap_or(50),
                            ]
                        } else {
                            [50; 6]
                        };
                        let text = |v: [u8; 6]| v.map(|n| n.to_string()).join(" ");
                        model
                            .agree(
                                &format!("pairing 6 {} 6 {}", text(desired), text(actual)),
                                &expected.to_string(),
                            )
                            .unwrap();
                        seen += 1;
                    }
                }
            }
        }
    }
    assert_eq!(seen, 1250);
}

#[test]
fn uniform_static_fit_agrees_with_the_model() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let values = [1, 2, 3, 16, 31, 32, 33, 10_000, u32::MAX];
    for minimum in values {
        for tasks in values {
            assert_eq!(purr_core::sched::uniform_nodes(minimum, tasks, 0), None);
            for rate in values {
                let count = purr_core::sched::uniform_nodes(minimum, tasks, rate).unwrap();
                model
                    .agree(
                        &format!("uniform {minimum} {tasks} {rate}"),
                        &count.to_string(),
                    )
                    .unwrap();
            }
        }
    }
}

#[test]
fn soak_quorum_agrees_with_the_model() {
    use purr_core::soak::unanimous;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for peers in 0..=6 {
        for mask in 0_u16..128 {
            let votes: Vec<u16> = (0..7).filter(|r| mask & (1 << r) != 0).collect();
            let passed = votes.iter().copied().collect();
            // Include duplicate and out-of-range claims in the list model.
            let words: Vec<_> = votes.iter().chain(&votes).map(u16::to_string).collect();
            let cmd = format!("soak-quorum {peers} {} {}", words.len(), words.join(" "));
            let result = unanimous(peers, &passed);
            model
                .agree(cmd.trim_end(), if result { "yes" } else { "no" })
                .unwrap();
        }
    }
}

#[test]
fn each_node_uses_a_whole_attachment_with_checked_integer_width() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let values = [
        0,
        1,
        2,
        3,
        4095,
        4096,
        65_535,
        65_536,
        1_000_000_000,
        u32::MAX,
    ];
    for each in values {
        for nodes in values {
            for free in values {
                let wanted = purr_core::equipment::attachment(each, nodes, free)
                    .map_or_else(|| "-".to_owned(), |n| n.to_string());
                model
                    .agree(&format!("memory-attachment {each} {nodes} {free}"), &wanted)
                    .unwrap();
            }
        }
    }
}

#[test]
fn equipment_windows_and_caps_agree_with_the_model() {
    use purr_core::equipment::{Window, cap};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let minutes = [0, 1, 40, 720, 1438, 1439, 1440];
    for start in minutes {
        for end in minutes {
            for t in minutes {
                let open = Window { start, end }.contains(t);
                let request = format!("equipment-window {start} {end} {t}");
                model
                    .agree(&request, if open { "yes" } else { "no" })
                    .unwrap();
            }
        }
    }
    for baseline in [0, 1, 100_000_000, 134_500_100, u64::MAX] {
        for base in [0, 1, 100, 160, u32::MAX] {
            for peak in [0, 1, 85, 100, u32::MAX] {
                let request = format!("equipment-cap {baseline} {base} {peak}");
                model
                    .agree(&request, &cap(baseline, base, peak).to_string())
                    .unwrap();
            }
        }
    }
}

#[test]
fn reboot_boot_evidence_receipts_and_fences_match_the_model() {
    use purr_core::reboot::{After, Order, Phase, Record, changed, fresh_ticket};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let mut compare = |line: String, accepted: bool| {
        model
            .agree(&line, if accepted { "yes" } else { "no" })
            .unwrap();
    };
    let boots = ["", "a", "b", "a-longer"];
    for (i, old) in boots.iter().enumerate() {
        for (j, current) in boots.iter().enumerate() {
            for now in [i64::MIN, -1, 0, 1, i64::MAX] {
                for end in [i64::MIN, -1, 0, 1, i64::MAX] {
                    compare(
                        format!("reboot-changed {i} {j} {now} {end}"),
                        changed(old, current, Time(now), Time(end)),
                    );
                }
            }
        }
    }
    for saved in [0, 1, 2, u64::MAX - 1, u64::MAX] {
        for incoming in [0, 1, 2, u64::MAX - 1, u64::MAX] {
            compare(
                format!("reboot-ticket {saved} {incoming}"),
                fresh_ticket(saved, incoming),
            );
        }
    }
    for asap in [false, true] {
        for force in [false, true] {
            for phase in [
                Phase::Waiting,
                Phase::Issued("a".into(), Time(1)),
                Phase::Checking("b".into(), Time(1)),
                Phase::Blocked,
            ] {
                let waiting = phase == Phase::Waiting;
                let r = Record {
                    ticket: 1,
                    uid: 0,
                    order: Order {
                        asap,
                        force,
                        after: After::Resume,
                        reason: String::new(),
                    },
                    phase,
                    program: String::new(),
                };
                compare(
                    format!(
                        "reboot-blocks {} {} {}",
                        u8::from(asap),
                        u8::from(force),
                        u8::from(waiting)
                    ),
                    r.blocks(),
                );
            }
        }
    }
}

#[test]
fn tenant_endpoint_ranges_and_expiration_agree_with_the_model() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for base in [0u32, 65_535, 65_536, 210_000, u32::MAX - 10, u32::MAX] {
        for count in [0u32, 1, 2, 4096, 4097, u32::MAX] {
            for uid in [
                base.saturating_sub(1),
                base,
                base.saturating_add(1),
                base.saturating_add(count).saturating_sub(1),
                base.saturating_add(count),
                u32::MAX,
            ] {
                let result = purr_core::tenant::network_slot(base, count, uid);
                model
                    .agree(
                        &format!("tenant-slot {base} {count} {uid}"),
                        &result.map_or_else(|| "-".into(), |v| v.to_string()),
                    )
                    .unwrap();
            }
        }
    }
    for end in [0u64, 1, 6, 86_400, 100_000, u64::MAX] {
        let when = u128::from(end) * 1000;
        for now in [
            0,
            when.saturating_sub(86_400_001),
            when.saturating_sub(86_400_000),
            when.saturating_sub(5001),
            when.saturating_sub(5000),
            when,
            when + 1,
            u128::MAX,
        ] {
            let result = purr_core::tenant::network_ttl(now, end);
            model
                .agree(
                    &format!("tenant-ttl {now} {end}"),
                    &result.map_or_else(|| "-".into(), |v| v.to_string()),
                )
                .unwrap();
        }
    }
}

#[test]
fn tenant_lease_matches_the_model() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for required in [false, true] {
        for tagged in [false, true] {
            for owner in [0, 1, 999, 65536, u32::MAX] {
                for caller in [0, 1, 999, 65536, u32::MAX] {
                    let ok = purr_core::tenant::visible(required, tagged, owner, caller);
                    model
                        .agree(
                            &format!(
                                "tenant-view {} {} {owner} {caller}",
                                u8::from(required),
                                u8::from(tagged)
                            ),
                            if ok { "yes" } else { "no" },
                        )
                        .unwrap();
                }
            }
        }
    }
    let ids = [0_u128, 1, 1 << 64, (1 << 64) + 1, u128::MAX];
    for expected in ids {
        for presented in ids {
            for now in [0, 1, 9, 10, 11, u64::MAX] {
                for end in [0, 10, u64::MAX] {
                    for revoked in [false, true] {
                        let request = format!(
                            "tenant-live {expected} {presented} {now} {end} {}",
                            u8::from(revoked)
                        );
                        let live = purr_core::tenant::live(expected, presented, now, end, revoked);
                        model
                            .agree(&request, if live { "yes" } else { "no" })
                            .unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn phase_bounds_and_nanoseconds_agree_with_the_model() {
    use purr_core::trace::{Interval, Kind, PER_ATTEMPT, PER_NODE, Trace};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let top = u64::MAX;
    for cap in [0, 1, PER_NODE, PER_ATTEMPT] {
        for before in [0, cap.saturating_sub(1), cap] {
            for offered in [0, 1, 2, PER_NODE, PER_ATTEMPT + 1] {
                for ms in [
                    0,
                    1,
                    1_798_360_000_123,
                    (top / 1_000_000) as i64,
                    Time::FAR.0 - 1,
                ] {
                    for us in [0, 1, 999, 1000, top / 1000, top] {
                        let interval = Interval {
                            kind: Kind::Step,
                            rank: None,
                            step: None,
                            at: Time(ms),
                            us,
                            ok: true,
                        };
                        let (start, end) = interval.nanos();
                        let mut trace = Trace {
                            intervals: vec![interval; before],
                            ..Trace::default()
                        };
                        for _ in 0..offered {
                            trace.record(interval, cap);
                        }
                        let line = format!("phases {cap} {before} {offered} {top} {ms} {us}");
                        let actual =
                            format!("{} {} {start} {end}", trace.intervals.len(), trace.omitted);
                        model.agree(&line, &actual).unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn replay_release_agrees_on_observed_unmeasured_and_saturating_durations() {
    use purr_core::machine::Historical;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let top = Time::FAR.0;
    for start in [0, 1, 1000, top - 1, top] {
        for limit in [0, 1, 2, 999, 1000, 1001, top - 1, top] {
            for ran in [
                None,
                Some(0),
                Some(1),
                Some(2),
                Some(999),
                Some(1000),
                Some(1001),
                Some(top - 1),
                Some(top),
            ] {
                let (at, timeout) = Historical::release(Time(start), ran.map(Span), Span(limit));
                let observed = ran.map_or_else(|| "-".to_owned(), |n| n.to_string());
                model
                    .agree(
                        &format!("timeline-release {top} {start} {observed} {limit}"),
                        &format!("{} {timeout}", at.0),
                    )
                    .unwrap();
            }
        }
    }
}

#[test]
fn specialization_order_and_charges_agree_with_the_model() {
    use purr_core::specialization::{Request, core_at, counts};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for sockets in 0..=4 {
        for width in 0..=8 {
            for rank in 0..=33 {
                for first in [false, true] {
                    let got = core_at(sockets, width, first, rank)
                        .map_or_else(|| "-".to_owned(), |n| n.to_string());
                    model
                        .agree(
                            &format!("spec-order {sockets} {width} {} {rank}", u8::from(first)),
                            &got,
                        )
                        .unwrap();
                }
            }
        }
    }
    for total in [0, 1, 2, 4, 8, 31, 32, u32::MAX] {
        for threads in [0, 1, 2, 3, 4] {
            for site in [0, 1, 2, 15, u32::MAX] {
                for n in [0, 1, 2, 3, 4, 8, 16, 31, 32, u32::MAX] {
                    for whole in [false, true] {
                        let request = if whole {
                            Request::Cores(n)
                        } else {
                            Request::Threads(n)
                        };
                        let got = counts(total, threads, site, request)
                            .map_or_else(|| "-".to_owned(), |(a, b)| format!("{a} {b}"));
                        model
                            .agree(
                                &format!(
                                    "spec-counts {total} {threads} {site} {n} {}",
                                    u8::from(whole)
                                ),
                                &got,
                            )
                            .unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn socket_capacity_agrees_with_minimal_assigned_positions() {
    use purr_core::sockets::Slots;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for free in [0, 1, 2, 7, 16, u32::MAX] {
        for threads in [0, 1, 2, 4] {
            for per_rank in [0, 1, 2, 3, 15, u32::MAX] {
                for cap in [0, 1, 3, u32::MAX] {
                    for tasks in [0, 1, 2, 3, 4, 32, u32::MAX] {
                        let slots = Slots {
                            threads,
                            per_rank,
                            cap,
                        };
                        let n = slots
                            .need(tasks)
                            .map_or_else(|| "-".to_owned(), |n| n.to_string());
                        model
                            .agree(
                                &format!(
                                    "socket-capacity {free} {threads} {per_rank} {cap} {tasks}"
                                ),
                                &format!("{} {n}", slots.capacity(free)),
                            )
                            .unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn managed_gpu_consent_and_headroom_agree_with_the_model() {
    use purr_core::gpu_mode::{Backend, Consent, Mps, Pool, Rule, Workload};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let mut m = Mps {
        uid: 1001,
        percent: 50,
        memory_mb: 4096,
        max_busy: 40,
        broker: "/run/site/socket".into(),
        pipes: "/run/site/pipes".into(),
    };
    let pool = |backend| {
        Rule::Packed(Box::new(Pool {
            nodes: std::collections::BTreeSet::new(),
            class: Workload::Eval,
            backend,
        }))
    };
    let modes = [
        Rule::Legacy,
        Rule::Whole,
        pool(Backend::Mig),
        pool(Backend::Mps(m.clone())),
    ];
    for (mode, rule) in modes.into_iter().enumerate() {
        for (wanted, class) in [
            None,
            Some(Workload::Inference),
            Some(Workload::Dev),
            Some(Workload::Eval),
            Some(Workload::Backfill),
        ]
        .into_iter()
        .enumerate()
        {
            for uid in [1001, 1002] {
                let result = rule.permits(class.map(|class| Consent { class, uid }));
                model
                    .agree(
                        &format!("gpu-consent {mode} {wanted} 3 1001 {uid}"),
                        &result.to_string(),
                    )
                    .unwrap();
            }
        }
    }
    for age in [0, 999, 1000, 1001, u64::MAX] {
        for busy in [0, 39, 40, 41, 100] {
            for free in [0, 4095, 4096, 4097, u64::MAX] {
                for reserved in [0, 49, 50, 51, 100, 101, u64::MAX] {
                    for percent in [1, 50, 99] {
                        m.percent = percent;
                        let result = m.admits(age, busy, free, reserved);
                        let query = format!(
                            "gpu-pressure {age} {busy} {free} {reserved} {percent} 4096 40"
                        );
                        model.agree(&query, &result.to_string()).unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn isolated_policy_node_masks_agree_with_the_model() {
    use purr_core::plugin::{Permit, Profile, eligible};
    use std::fmt::Write as _;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let profile = |node: u32, change: usize| {
        let mut p = Profile {
            cpus: 8,
            memory: 16000,
            gpus: 1,
            weight: node + 1,
        };
        match change {
            1 => p.cpus += 1,
            2 => p.memory += 1,
            3 => p.gpus += 1,
            4 => p.weight += 1,
            _ => {}
        }
        p
    };
    for mask in 0u32..=64 {
        let permits: Vec<_> = (0..6)
            .filter(|&i| mask & (1 << i) != 0)
            .map(|i| Permit {
                node: NodeIdx(i),
                profile: profile(i, 0),
            })
            .collect();
        let mut items = permits.len().to_string();
        for permit in &permits {
            write!(items, " {} {}", permit.node.0, permit.profile.weight).unwrap();
        }
        if mask == 64 {
            items = "-".into();
        }
        for id in 0..=6 {
            for change in 0..=4 {
                let p = profile(id, change);
                // The matching static profile has the unique code id + 1.
                let code = if change == 0 { id + 1 } else { 99 };
                let allowed = eligible((mask != 64).then_some(&permits[..]), NodeIdx(id), p);
                model
                    .agree(
                        &format!("policy-node {id} {code} {items}"),
                        &allowed.to_string(),
                    )
                    .unwrap();
            }
        }
    }
}

#[test]
fn isolated_policy_queue_and_reply_agree_with_the_model() {
    use purr_core::plugin::{QUEUE, QUEUE_BYTES, policy_decision, queue_fits};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let bounds = |n: usize| [0, 1, n - 1, n, n + 1, usize::MAX];
    for count in bounds(QUEUE) {
        for used in bounds(QUEUE_BYTES) {
            for more in bounds(QUEUE_BYTES) {
                for word in [i32::MIN, -1, 0, 1, 2, i32::MAX] {
                    let reply = match policy_decision(word) {
                        Some(true) => "accept",
                        Some(false) => "refuse",
                        None => "invalid",
                    };
                    let sign = u8::from(word < 0);
                    let line = format!(
                        "policy {QUEUE} {QUEUE_BYTES} {count} {used} {more} {sign} {}",
                        word.unsigned_abs()
                    );
                    let expected = format!("{} {reply}", queue_fits(count, used, more));
                    model.agree(&line, &expected).unwrap();
                }
            }
        }
    }
}

#[test]
fn undo_windows_agree_with_the_model() {
    use purr_core::time::{Span, Time};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let far = Time::FAR.0;
    let values = [0, 1, 999, 1000, 1001, 15_000, far - 1, far];
    for now in values {
        for at in std::iter::once(None).chain(values.map(Some)) {
            for width in values {
                let allowed = Time(now).permits_undo(at.map(Time), Span(width));
                let stamp = at.map_or("-".into(), |n| n.to_string());
                let cmd = format!("undo-window {far} {now} {stamp} {width}");
                model
                    .agree(&cmd, if allowed { "yes" } else { "no" })
                    .unwrap();
            }
        }
    }
}

#[test]
fn flexible_grants_agree_with_the_model() {
    use purr_core::time::Span;
    let values = [0, 1, 2, 3, 10, 1_000, 60_001, 3_600_000, i64::MAX];
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for minimum in values {
        for cap in values {
            for room in values {
                let result = purr_core::sched::longest_grant(Span(minimum), Span(cap), |n| {
                    (n.0 <= room).then_some(n)
                });
                let line = result.map_or("-".into(), |(n, actual)| {
                    assert_eq!(n, actual);
                    n.0.to_string()
                });
                model
                    .agree(&format!("grant {minimum} {cap} {room}"), &line)
                    .unwrap();
            }
        }
    }
}

#[test]
fn configuration_bounds() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let sizes = [0_u16, 1, 2, 32, 65535];
    for s in sizes {
        for c in sizes {
            for t in sizes {
                let product = u32::from(s) * u32::from(c);
                for declared in [None, Some(1), Some(u32::MAX), product.checked_mul(t.into())] {
                    for (memory, reserve) in [
                        (0, 0),
                        (1, 0),
                        (512, 512),
                        (511, 512),
                        (u64::MAX, 1),
                        (u64::MAX, u64::MAX - 1),
                    ] {
                        let answer =
                            purr_core::cluster::node_capacity([s, c, t], declared, memory, reserve);
                        let expected = answer.map_or("-".into(), |n| n.to_string());
                        let d = declared.map_or("-".into(), |n| n.to_string());
                        model
                            .agree(
                                &format!("capacity {s} {c} {t} {d} {memory} {reserve}"),
                                &expected,
                            )
                            .unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn federated_delivery_agrees_with_the_model() {
    use purr_core::federation::{Admission, delivery};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let times = [0, 1, 299_999, 300_000, 300_001, i64::MAX];
    for target in ["1", "2"] {
        for site in ["1", "2"] {
            for now in times {
                for until in times {
                    for cancelled in [false, true] {
                        for id in [None, Some(JobId(1)), Some(JobId(u32::MAX))] {
                            let decision =
                                delivery(target, site, Time(now), Time(until), cancelled, id);
                            let line = match decision {
                                Admission::Refuse => "refuse".to_owned(),
                                Admission::Admit => "admit".to_owned(),
                                Admission::Known(j) => format!("known {j}"),
                            };
                            let flag = u8::from(cancelled);
                            let row = id.map_or_else(|| "-".to_owned(), |j| j.to_string());
                            model
                                .agree(
                                    &format!(
                                        "federation {target} {site} {now} {until} {flag} {row}"
                                    ),
                                    &line,
                                )
                                .unwrap();
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn provenance_limits_and_verification_agree_with_the_model() {
    use purr_core::bundle::{fits, may_decode};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let answer = |ok| if ok { "yes" } else { "no" };
    for count in [0, 1, 511, 512, 513, usize::MAX] {
        for bytes in [0, 1, 4_194_303, 4_194_304, 4_194_305, usize::MAX] {
            for depth in [0, 1, 15, 16, 17, usize::MAX] {
                model
                    .agree(
                        &format!("bundle-fits {count} {bytes} {depth}"),
                        answer(fits(count, bytes, depth)),
                    )
                    .unwrap();
            }
        }
    }
    for verify in [false, true] {
        for checksum in [false, true] {
            for (matched, part) in [(None, "-"), (Some(false), "0"), (Some(true), "1")] {
                let v = u8::from(verify);
                let c = u8::from(checksum);
                model
                    .agree(
                        &format!("bundle-decode {v} {c} {part}"),
                        answer(may_decode(verify, checksum, matched)),
                    )
                    .unwrap();
            }
        }
    }
}

#[test]
fn pcie_paths_and_allowed_ports() {
    use purr_core::affinity::{Endpoint, Hca, IoTopology, Transport, tree_distance};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let lengths = [0, 1, 2, 7, 16, 32, 65535, 65536, usize::MAX];
    for a in lengths {
        for b in lengths {
            for common in lengths {
                for switches in [false, true] {
                    let input = format!("pci_path {a} {b} {common} {}", u8::from(switches));
                    let result = tree_distance(a, b, common, switches);
                    let expected = result.map_or("-".into(), |n| n.to_string());
                    model.agree(&input, &expected).unwrap();
                }
            }
        }
    }
    // Each HCA lies below the same switch as the GPU, with optional
    // extra switches. NUMA, CPU overlap and the host path are identical.
    let endpoint = |id: &str, n: usize| {
        let mut branches = vec!["common".to_owned()];
        branches.extend((1..n).map(|k| format!("{id}{k}")));
        let mut path = branches.clone();
        path.push(id.into());
        Endpoint {
            numa: Some(0),
            root: Some("host".into()),
            path,
            switches: Some(branches),
        }
    };
    let port = |name: &str, n| Hca {
        name: name.into(),
        port: 1,
        transport: Transport::InfiniBand,
        endpoint: endpoint(name, n),
        cores: BitSet::first(4),
    };
    for a in 1..=5 {
        for b in 1..=5 {
            let io = IoTopology {
                gpus: [("card".into(), endpoint("gpu", 1))].into(),
                ports: vec![port("b", b), port("a", a)],
            };
            for x in [false, true] {
                for y in [false, true] {
                    let input = format!("hca_choice {a} {b} {} {}", u8::from(x), u8::from(y));
                    let got = io.nearest(&["card"], &BitSet::first(1), |p| {
                        if p.name == "a" { x } else { y }
                    });
                    let expected = got.map_or("-", |p| if p.name == "a" { "0" } else { "1" });
                    model.agree(&input, expected).unwrap();
                }
            }
        }
    }
}

#[test]
fn rank_debug_policy() {
    use purr_core::step::debug_policy;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for uid in [0, 1, 1001, u32::MAX - 1, u32::MAX] {
        for bits in 0u8..16 {
            let [owner, system, isolated, hooks] = [1, 2, 4, 8].map(|mask| bits & mask != 0);
            let data = format!(
                "rank_debug {} {uid} {} {} {}",
                u8::from(owner),
                u8::from(system),
                u8::from(isolated),
                u8::from(hooks)
            );
            let answer = if debug_policy(owner.then_some(uid), system, isolated, hooks).is_ok() {
                "yes"
            } else {
                "no"
            };
            model.agree(&data, answer).unwrap();
        }
    }
}

#[test]
fn rank_shell_identity_and_liveness() {
    use purr_core::ids::Run;
    use purr_core::job::StepId;
    use purr_core::step::RankSlot;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let slot = |bits: u32| {
        let bit = |n: u32| (bits >> n) & 1;
        RankSlot {
            run: Run {
                job: JobId(5 + bit(0)),
                attempt: bit(1),
            },
            node: bit(2),
            step: if bit(3) == 0 {
                StepId::Batch
            } else {
                StepId::Num(0)
            },
            serial: 1 + bit(4),
            started: Time(1000 + i64::from(bit(5))),
            rank: bit(6),
            pid: 100 + bit(7),
        }
    };
    let words = |s: RankSlot| {
        let tag = match s.step {
            StepId::Batch => 0,
            StepId::Num(n) => u64::from(n) + 1,
        };
        format!(
            "{} {} {} {} {} {} {} {}",
            s.run.job.0, s.run.attempt, s.node, tag, s.serial, s.started.0, s.rank, s.pid
        )
    };
    for alternate in 0..256 {
        let (before, after) = (slot(0), slot(alternate));
        for owner in [false, true] {
            for live in [false, true] {
                let input = format!(
                    "rank_shell {} {} {} {}",
                    words(before),
                    words(after),
                    u8::from(owner),
                    u8::from(live)
                );
                let expected = if before.accepts(after, owner, live) {
                    "yes"
                } else {
                    "no"
                };
                model.agree(&input, expected).unwrap();
            }
        }
    }
}

#[test]
fn measurement_intervals_and_peak_samples() {
    use purr_core::job::{Energy, MemorySamples};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let edge = [0, 1, 1024, u64::MAX - 1, u64::MAX];
    for a in edge {
        for b in edge {
            for elapsed in [0, 1, 1_000_000, 5_000_000, 5_000_001, u64::MAX] {
                let answer = Energy::between(a, b, elapsed);
                let expected = answer.map_or("-".into(), |n| n.mj.to_string());
                model
                    .agree(&format!("energy {a} {b} {elapsed}"), &expected)
                    .unwrap();
            }
            for x in edge {
                for y in edge {
                    let mut pair = MemorySamples::default();
                    pair.observe(a, b);
                    pair.observe(x, y);
                    let expected = format!("{} {}", pair.peak_anon_kb, pair.peak_file_kb);
                    model
                        .agree(&format!("sample_peak {a} {b} {x} {y}"), &expected)
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn per_node_processor_minima_round_the_joint_requirement_once() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let values = [0, 1, 2, 3, 5, 16, u32::MAX - 1, u32::MAX];
    for a in values {
        for b in values {
            for m in values {
                for t in [0, 1, 2, 4, 8, u32::MAX] {
                    let needed = purr_core::sched::processor_cores(a, b, m, t);
                    model
                        .agree(
                            &format!("processor-floor {a} {b} {m} {t}"),
                            &needed.map_or_else(|| "-".to_owned(), |v| v.to_string()),
                        )
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn finite_selectors_agree_with_the_model() {
    use purr_core::hostlist;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let masks = [
        "n0", "n1", "n?", "n0*", "n?2", "*", "β", "?", "?0", "n0?", "*0?", "n**", "*2*", "n??",
        "n*1", "n*n",
    ];
    for include in 0_u32..16 {
        let names: Vec<_> = ["n0", "n1", "n02", "β"]
            .into_iter()
            .enumerate()
            .filter(|(i, _)| include & (1 << i) != 0)
            .map(|(_, name)| name)
            .collect();
        let mut compare = |patterns: &[String]| {
            let command = format!(
                "selectors {} {} {} {}",
                names.len(),
                names.join(" "),
                patterns.len(),
                patterns.join(" ")
            );
            let answer = hostlist::resolve("name", patterns, &names);
            let expected = match answer {
                Ok(found) => {
                    let ordered: Vec<_> = names
                        .iter()
                        .filter(|n| found.iter().any(|s| s == **n))
                        .copied()
                        .collect();
                    assert_ne!(ordered, [] as [&str; 0]);
                    assert_eq!(ordered.len(), found.len());
                    ordered.join(" ")
                }
                Err(_) => "-".into(),
            };
            model.agree(&command, &expected).unwrap();
        };
        compare(&[]);
        for a in masks {
            for b in masks {
                compare(&[a.into(), b.into()]);
            }
        }
    }
}

#[test]
fn accrual_clocks_agree_with_the_model() {
    use purr_core::accrual::{Clock, room};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let times = [i64::MIN, -1, 0, 1, 200, i64::MAX];
    for submitted in times {
        for previous in times {
            for now in times {
                let answer =
                    purr_core::accrual::eligible_since(Time(submitted), Time(previous), Time(now));
                model
                    .agree(
                        &format!("eligible-since {submitted} {previous} {now}"),
                        &answer.0.to_string(),
                    )
                    .unwrap();
            }
        }
    }
    let word = |t: Option<Time>| t.map_or_else(|| "-".into(), |v| v.0.to_string());
    let groups = [
        (0, None),
        (0, Some(0)),
        (0, Some(1)),
        (1, Some(1)),
        (1, Some(2)),
        (u64::MAX, Some(u64::MAX)),
    ];
    let group = |(n, maximum): (u64, Option<u64>)| {
        format!(
            "{n} {}",
            maximum.map_or_else(|| "-".into(), |v| v.to_string())
        )
    };
    for bank in [0, 1, 70_003] {
        for start in [None, Some(Time(0)), Some(Time(27)), Some(Time(100))] {
            for pending in [None, Some(Time(0)), Some(Time(56))] {
                for now in [0, 99, 100, 200] {
                    for eligible in [false, true] {
                        for first in groups {
                            for second in groups {
                                let old = Clock {
                                    banked: Span(bank),
                                    since: start,
                                    waiting: pending,
                                };
                                let allowed = room([first, second]);
                                let next = old.decide(Time(now), eligible, allowed);
                                let line = format!(
                                    "age-clock {bank} {} {} {now} {} 2 {} {}",
                                    word(start),
                                    word(pending),
                                    u8::from(eligible),
                                    group(first),
                                    group(second)
                                );
                                let expected = format!(
                                    "{} {} {} {} {}",
                                    if allowed { "yes" } else { "no" },
                                    next.banked.0,
                                    word(next.since),
                                    word(next.waiting),
                                    next.earned(Time(now + 1000)).0
                                );
                                model.agree(&line, &expected).unwrap();
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn batch_node_minima_agree_with_the_model() {
    use purr_core::spec::NodeMinimum;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let mut shapes = Vec::new();
    for sockets in [0, 1, u16::MAX] {
        for cores in [0, 1, u16::MAX] {
            for threads in [0, 1, u16::MAX] {
                for tmp_mb in [0, 1, u64::MAX] {
                    shapes.push(NodeMinimum {
                        sockets,
                        cores,
                        threads,
                        tmp_mb,
                    });
                }
            }
        }
    }
    let words = |n: NodeMinimum| format!("{} {} {} {}", n.sockets, n.cores, n.threads, n.tmp_mb);
    for &minimum in &shapes {
        for &capacity in &shapes {
            let command = format!("node-minimum {} {}", words(minimum), words(capacity));
            model
                .agree(&command, if minimum.fits(capacity) { "yes" } else { "no" })
                .unwrap();
        }
    }
}

#[test]
fn sizing_limits_agree_with_the_model() {
    use purr_core::sizing::reduction;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let amounts = [0, 1, 127, 128, 129, 256, 511, 1024, u64::MAX / 2, u64::MAX];
    for asked in amounts {
        for floor in amounts {
            for peak in amounts {
                for runs in [0, 4, 5, 20] {
                    for blocked in [false, true] {
                        let result = reduction(asked, floor, peak, runs, blocked);
                        let line = result.map_or_else(|| "-".into(), |m| m.to_string());
                        let flag = u8::from(blocked);
                        model
                            .agree(
                                &format!("sizing {asked} {floor} {peak} {runs} {flag}"),
                                &line,
                            )
                            .unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn budget_floors_agree_with_the_model() {
    let values = [0, 1, 2, 3, 9, 10, 100, 1_000_000_000, u32::MAX];
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for limit in values {
        for floor in values {
            for asked in values {
                let amount = purr_core::budget::charge(limit, floor, asked);
                let line = amount.map_or("-".into(), |n| n.to_string());
                model
                    .agree(&format!("budget {limit} {floor} {asked}"), &line)
                    .unwrap();
            }
        }
    }
}

#[test]
fn sweep_receipt_fences_agree_with_the_model() {
    use purr_core::sweep::Ticket;
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let held = Ticket {
        task: u32::MAX,
        generation: 5,
        worker: [255; 16],
        sequence: 10,
    };
    let words = |t: Ticket| {
        format!(
            "{} {} {} {}",
            t.task,
            t.generation,
            u128::from_le_bytes(t.worker),
            t.sequence
        )
    };
    for sent in [
        held,
        Ticket { task: 0, ..held },
        Ticket {
            generation: 4,
            ..held
        },
        Ticket {
            worker: [254; 16],
            ..held
        },
        Ticket {
            sequence: 9,
            ..held
        },
    ] {
        for due in [0, 1, 10, i64::MAX] {
            for now in [0, 1, 9, 10, 11, i64::MAX] {
                let answer = if held.accepts(sent, Time(now), Time(due)) {
                    "yes"
                } else {
                    "no"
                };
                let cmd = format!("sweep {} {} {now} {due}", words(held), words(sent));
                model.agree(&cmd, answer).unwrap();
            }
        }
    }
}

#[test]
fn gpu_scrub_complete_readback() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let edge = [0, 1, 4096, u64::MAX - 1, u64::MAX];
    for capacity in edge {
        for seen in edge {
            for dirty in edge {
                for clients in edge {
                    for mappings in edge {
                        let data =
                            format!("gpu_scrub {capacity} {seen} {dirty} {clients} {mappings}");
                        let ok =
                            purr_core::gpu_scrub::cleared(capacity, seen, dirty, clients, mappings);
                        model.agree(&data, if ok { "yes" } else { "no" }).unwrap();
                    }
                }
            }
        }
    }
}

#[test]
fn warm_pool_fences_agree_with_the_model() {
    use purr_core::ids::Run;
    use purr_core::pool::{Fence, Tenant};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let expected = Fence {
        tenant: Tenant {
            uid: 1000,
            scope: Some("trusted".into()),
            account: Some("lab".into()),
        },
        run: Run {
            job: JobId(15),
            attempt: 1,
        },
        request: 10,
        challenge: u128::MAX,
    };
    let fields = |f: &Fence| {
        format!(
            "{} {} {} {} {} {} {}",
            f.tenant.uid,
            f.tenant.scope.as_deref().unwrap_or("-"),
            f.tenant.account.as_deref().unwrap_or("-"),
            f.run.job,
            f.run.attempt,
            f.request,
            f.challenge
        )
    };
    for mask in 0..256 {
        let mut actual = expected.clone();
        if mask & 1 != 0 {
            actual.tenant.uid += 1;
        }
        if mask & 2 != 0 {
            actual.tenant.scope = None;
        }
        if mask & 4 != 0 {
            actual.tenant.account = Some("other".into());
        }
        if mask & 8 != 0 {
            actual.run.job = JobId(14);
        }
        if mask & 16 != 0 {
            actual.run.attempt = 0;
        }
        if mask & 32 != 0 {
            actual.request = 11;
        }
        if mask & 64 != 0 {
            actual.challenge -= 1;
        }
        let clean = mask & 128 == 0;
        let result = if expected.permits(&actual, clean) {
            "yes"
        } else {
            "no"
        };
        let cmd = format!(
            "warm {} {} {}",
            fields(&expected),
            fields(&actual),
            u8::from(clean)
        );
        model.agree(&cmd, result).unwrap();
    }
}

#[test]
fn event_cursors_agree_with_the_model() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let boundaries = [0, 1, 2, 16_383, 16_384, 16_385, u64::MAX - 1, u64::MAX];
    for oldest in boundaries {
        for latest in boundaries.into_iter().filter(|&n| n >= oldest) {
            for seen in boundaries {
                let keep = purr_core::news::resume(oldest, latest, seen);
                model
                    .agree(
                        &format!("cursor {oldest} {latest} {seen}"),
                        &keep.to_string(),
                    )
                    .unwrap();
            }
        }
    }
}

#[test]
fn minimum_victim_sets_agree_with_the_model() {
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    let mask = |set: &[usize]| set.iter().fold(0_usize, |m, &i| m | (1 << i));
    for n in 1..=7 {
        let size = 1_usize << n;
        // Every possible placement predicate through three jobs, including
        // non-monotone predicates. Larger cases include ties and infeasibility.
        let cases = if n <= 3 { 1_usize << size } else { 256 };
        for seed in 0..cases {
            let fits = |m: usize| {
                if n <= 3 {
                    seed & (1 << m) != 0
                } else {
                    m > 0 && (m * 173 + seed * 109) % 257 < seed % 17
                }
            };
            let selected = purr_core::preemption::select(n, |s| fits(mask(s)));
            let mut cmd = format!("preempt {n} {size}");
            for m in 0..size {
                cmd.push_str(if fits(m) { " 1" } else { " 0" });
            }
            model.agree(&cmd, &mask(&selected).to_string()).unwrap();
        }
    }
}

#[test]
fn checkpoint_decisions_agree_with_the_model() {
    use purr_core::work::{Decision, decide};
    let Some(binary) = program() else { return };
    let mut model = Model::start(binary).unwrap();
    for attempt in [0, 1, 2, 3, u32::MAX] {
        for saved in [None, Some(0), Some(1), Some(2), Some(3), Some(u32::MAX)] {
            for (cancel, retry) in [(true, true), (true, false), (false, true), (false, false)] {
                let expected = match decide(attempt, saved, cancel, retry) {
                    Decision::Hold => "hold",
                    Decision::Resume => "resume",
                    Decision::Stop => "stop",
                };
                let s = saved.map_or("-".to_owned(), |n| n.to_string());
                let cmd = format!(
                    "yield {attempt} {s} {} {}",
                    u8::from(cancel),
                    u8::from(retry)
                );
                model.agree(&cmd, expected).unwrap();
            }
        }
    }
}

#[test]
fn gpu_offers_and_enforced_limits_agree_with_the_model() {
    let cases = (1..=u64::MAX, 1..=u32::MAX, any::<u64>(), any::<u32>());
    let result = against_model(2000, &cases, |model, (total, parts, free, count)| {
        let total = total.max(u64::from(parts));
        let free = free.min(total);
        let count = count.min(parts);
        let offered = purr_core::shares::offer(total, parts, free);
        let allowed = purr_core::shares::allowance(total, parts, count);
        model.agree(
            &format!("gpu-offer {total} {parts} {free} {count}"),
            &format!("{offered} {allowed}"),
        )
    });
    assert_eq!(result, Ok(()));
}

#[test]
fn the_scheduler_decides_like_the_model() {
    let outcome = against_model(10_000, &problem(), |model, problem| {
        compare(model, &problem)
    });
    assert_eq!(outcome, Ok(()));
}

#[test]
fn the_skyline_answers_like_the_model() {
    let outcome = against_model(5000, &sky_problem(), |model, (origin, free, ops)| {
        compare_skylines(model, origin, &free, &ops)
    });
    assert_eq!(outcome, Ok(()));
}

/// The reader of both sides' text is the model itself, so it must refuse what it does
/// not understand rather than guess.
#[test]
fn the_model_refuses_what_it_cannot_read() {
    let Some(program) = program() else {
        return;
    };
    let mut model = Model::start(program).unwrap();
    let lines = [
        "sky-new 0 1 5",
        "sky-take 1 2 1 1 junk",
        "nonsense",
        "sky-dump",
    ];
    let answers: Vec<String> = lines.iter().map(|l| model.ask(l).unwrap()).collect();
    assert_eq!(
        answers,
        [
            "1 [5]",
            "error: 1 tokens left over",
            "error: unknown command: nonsense",
            "[(0 [5])]"
        ]
    );
}
