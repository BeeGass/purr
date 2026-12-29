//! The `faults` subcommand: many seeds in parallel, or one seed with its trace.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use purr_sim::world;

/// How many lines of the trace are shown unless all are asked for.
const TAIL: usize = 120;

thread_local! {
    static PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

struct Outcome {
    failure: Option<String>,
    counts: BTreeMap<&'static str, u64>,
}

/// Failures with the same words apart from their numbers.
struct Kind {
    seeds: u64,
    /// The seed with the fewest actions, which is the easiest to read.
    smallest: (u64, u64),
    example: String,
}

#[derive(Default)]
struct Total {
    counts: BTreeMap<&'static str, u64>,
    kinds: BTreeMap<String, Kind>,
    failed: u64,
}

pub(crate) fn run(args: &[String]) -> Result<bool, String> {
    let mut from = 0;
    let mut seeds = 1000;
    let mut one = None;
    let mut all_lines = false;
    let mut threads = std::thread::available_parallelism().map_or(1, usize::from);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut number = || {
            let v = args.next().ok_or(format!("{arg} needs a number"))?;
            v.parse::<u64>().map_err(|e| format!("{arg} {v}: {e}"))
        };
        match arg.as_str() {
            "--seed" => one = Some(number()?),
            "--from" => from = number()?,
            "--seeds" => seeds = number()?,
            "--threads" => threads = number()? as usize,
            "--trace" => all_lines = true,
            other => return Err(format!("unknown option {other}")),
        }
    }
    std::panic::set_hook(Box::new(|info| {
        let stack = std::backtrace::Backtrace::force_capture().to_string();
        let ours: Vec<&str> = stack
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("purr_core::"))
            .collect();
        let message = format!("{info}\n  {}", ours.join("\n  "));
        PANIC.with(|p| *p.borrow_mut() = Some(message));
    }));
    if let Some(seed) = one {
        return Ok(replay(seed, all_lines));
    }

    let next = AtomicU64::new(from);
    let poisoned = AtomicBool::new(false);
    let total = Mutex::new(Total::default());
    let begun = std::time::Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    if seed >= from + seeds {
                        break;
                    }
                    let outcome = play(seed, None);
                    let Ok(mut total) = total.lock() else {
                        poisoned.store(true, Ordering::Release);
                        break;
                    };
                    total.add(seed, outcome);
                }
            });
        }
    });
    if poisoned.load(Ordering::Acquire) {
        return Err("fault simulation accumulator lock poisoned".into());
    }
    let total = total.into_inner().map_err(|e| e.to_string())?;

    println!(
        "{seeds} histories from seed {from} in {:.1} s",
        begun.elapsed().as_secs_f64()
    );
    for (what, n) in &total.counts {
        println!("  {what:<24} {n:>12}");
    }
    if total.failed == 0 {
        println!("every promise held");
        return Ok(true);
    }
    println!(
        "\n{} histories broke a promise, in {} ways:",
        total.failed,
        total.kinds.len()
    );
    let mut kinds: Vec<&Kind> = total.kinds.values().collect();
    kinds.sort_by_key(|k| std::cmp::Reverse(k.seeds));
    for k in kinds.iter().take(20) {
        println!(
            "\n  {} seeds, smallest: purr-sim faults --seed {} ({} actions)\n    {}",
            k.seeds,
            k.smallest.1,
            k.smallest.0,
            shorten(&k.example, 600)
        );
    }
    Ok(false)
}

impl Total {
    fn add(&mut self, seed: u64, outcome: Outcome) {
        for (what, n) in &outcome.counts {
            *self.counts.entry(what).or_insert(0) += n;
        }
        let Some(failure) = outcome.failure else {
            return;
        };
        self.failed += 1;
        let actions = outcome.counts.get("actions").copied().unwrap_or(u64::MAX);
        let kind = self.kinds.entry(class(&failure)).or_insert_with(|| Kind {
            seeds: 0,
            smallest: (actions, seed),
            example: failure.clone(),
        });
        kind.seeds += 1;
        if (actions, seed) < kind.smallest {
            kind.smallest = (actions, seed);
            kind.example = failure;
        }
    }
}

/// The message with its numbers taken out, and only its beginning.
fn class(failure: &str) -> String {
    let mut out = String::new();
    let mut digits = false;
    for c in failure.chars().take(80) {
        if c.is_ascii_digit() {
            if !digits {
                out.push('#');
            }
            digits = true;
        } else {
            out.push(c);
            digits = false;
        }
    }
    out
}

fn shorten(text: &str, to: usize) -> String {
    let mut out: String = text.chars().take(to).collect();
    if out.len() < text.len() {
        out.push_str(" ...");
    }
    out
}

fn play(seed: u64, trace: Option<&mut Vec<String>>) -> Outcome {
    let result = catch_unwind(AssertUnwindSafe(|| world::play(seed, trace)));
    match result {
        Ok(report) => Outcome {
            failure: report.failure,
            counts: report.counts,
        },
        Err(_) => Outcome {
            failure: PANIC
                .with(|p| p.borrow_mut().take())
                .or(Some("panic".into())),
            counts: BTreeMap::new(),
        },
    }
}

fn replay(seed: u64, all_lines: bool) -> bool {
    let mut trace = Vec::new();
    let outcome = play(seed, Some(&mut trace));
    let skip = if all_lines {
        0
    } else if outcome.failure.is_some() {
        trace.len().saturating_sub(TAIL)
    } else {
        trace.len()
    };
    if skip > 0 {
        println!("... {skip} earlier lines, see them with --trace");
    }
    for line in &trace[skip.min(trace.len())..] {
        println!("{}", shorten(line, 400));
    }
    for (what, n) in &outcome.counts {
        println!("  {what:<24} {n:>12}");
    }
    match outcome.failure {
        None => {
            println!("seed {seed}: every promise held");
            true
        }
        Some(why) => {
            println!("seed {seed} broke a promise: {}", shorten(&why, 2000));
            false
        }
    }
}
