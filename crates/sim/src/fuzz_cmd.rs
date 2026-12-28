//! Runs many fuzzed histories and reports what broke, by kind.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use purr_sim::fuzz;

/// A history that runs longer than this is taken to never end.
const HANGS: Duration = Duration::from_mins(5);

thread_local! {
    static PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

struct Kind {
    seeds: u64,
    first: u64,
    why: String,
}

#[derive(Default)]
struct Total {
    stats: fuzz::Stats,
    kinds: BTreeMap<String, Kind>,
    failed: u64,
}

pub(crate) fn run(args: &[String]) -> Result<bool, String> {
    let mut from = 0;
    let mut seeds = 200;
    let mut steps = 2000;
    let mut threads = std::thread::available_parallelism().map_or(1, usize::from);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let v = args.next().ok_or(format!("{arg} needs a number"))?;
        let v = v.parse::<u64>().map_err(|e| format!("{arg} {v}: {e}"))?;
        match arg.as_str() {
            "--seed" => (from, seeds) = (v, 1),
            "--from" => from = v,
            "--seeds" => seeds = v,
            "--steps" => steps = u32::try_from(v).map_err(|e| e.to_string())?,
            "--threads" => threads = v as usize,
            other => return Err(format!("unknown option {other}")),
        }
    }
    std::panic::set_hook(Box::new(|info| {
        let stack = std::backtrace::Backtrace::force_capture().to_string();
        let ours: Vec<&str> = stack
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("purr_core::") || l.starts_with("at ./crates"))
            .take(12)
            .collect();
        let message = format!("{info}\n  {}", ours.join("\n  "));
        PANIC.with(|p| *p.borrow_mut() = Some(message));
    }));

    let next = AtomicU64::new(from);
    let poisoned = AtomicBool::new(false);
    let total = Mutex::new(Total::default());
    let begun = Instant::now();
    let working: Vec<Mutex<Option<(u64, Instant)>>> =
        (0..threads.max(1)).map(|_| Mutex::new(None)).collect();
    let done = (Mutex::new(false), Condvar::new());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Bounded watchdog wait woken immediately on completion or after 200ms.
            let Ok(mut finished) = done.0.lock() else {
                poisoned.store(true, Ordering::Release);
                return;
            };
            while !*finished {
                let Ok((next_finished, _)) =
                    done.1.wait_timeout(finished, Duration::from_millis(200))
                else {
                    poisoned.store(true, Ordering::Release);
                    return;
                };
                finished = next_finished;
                if *finished {
                    break;
                }
                for w in &working {
                    let Ok(guard) = w.lock() else {
                        poisoned.store(true, Ordering::Release);
                        return;
                    };
                    let slot = *guard;
                    drop(guard);
                    if let Some((seed, since)) = slot
                        && since.elapsed() > HANGS
                    {
                        eprintln!("seed {seed} has not ended after {HANGS:?}");
                        std::process::exit(1);
                    }
                }
            }
        });
        let workers: Vec<_> = working
            .iter()
            .map(|w| {
                let (next, total, poisoned) = (&next, &total, &poisoned);
                scope.spawn(move || {
                    loop {
                        let seed = next.fetch_add(1, Ordering::Relaxed);
                        if seed >= from + seeds {
                            break;
                        }
                        let Ok(mut slot) = w.lock() else {
                            poisoned.store(true, Ordering::Release);
                            break;
                        };
                        *slot = Some((seed, Instant::now()));
                        drop(slot);
                        let outcome = play(seed, steps);
                        let Ok(mut slot) = w.lock() else {
                            poisoned.store(true, Ordering::Release);
                            break;
                        };
                        *slot = None;
                        drop(slot);
                        let Ok(mut total) = total.lock() else {
                            poisoned.store(true, Ordering::Release);
                            break;
                        };
                        total.add(seed, outcome);
                    }
                })
            })
            .collect();
        for w in workers {
            // A panic within a history is caught there.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=panics inside worker histories are caught by catch_unwind inside play
            let _ = w.join();
        }
        match done.0.lock() {
            Ok(mut finished) => {
                *finished = true;
                done.1.notify_all();
            }
            Err(_) => {
                poisoned.store(true, Ordering::Release);
            }
        }
    });
    if poisoned.load(Ordering::Acquire) {
        return Err("fuzz simulation lock poisoned".into());
    }
    let total = total.into_inner().map_err(|e| e.to_string())?;
    let s = &total.stats;
    println!(
        "{seeds} histories of {steps} steps from seed {from} in {:.1} s",
        begun.elapsed().as_secs_f64()
    );
    println!(
        "  requests {}, jobs accepted {}, launches {}, restarts {}, slowest step {} ms",
        s.requests, s.accepted, s.launches, s.restarts, s.slowest_ms
    );
    println!("  slowest: {}", s.slowest);
    if total.failed == 0 {
        println!("nothing broke");
        return Ok(true);
    }
    println!(
        "\n{} histories broke, in {} ways:",
        total.failed,
        total.kinds.len()
    );
    let mut kinds: Vec<&Kind> = total.kinds.values().collect();
    kinds.sort_by_key(|k| std::cmp::Reverse(k.seeds));
    for k in kinds.iter().take(20) {
        let why: String = k.why.chars().take(1500).collect();
        println!(
            "\n  {} seeds, first: purr-sim fuzz --seed {} --steps {steps}\n    {why}",
            k.seeds, k.first
        );
    }
    Ok(false)
}

fn play(seed: u64, steps: u32) -> Result<fuzz::Stats, String> {
    catch_unwind(AssertUnwindSafe(|| fuzz::run(seed, steps))).unwrap_or_else(|_| {
        let message = PANIC.with(|p| p.borrow_mut().take());
        Err(message.unwrap_or_else(|| "panicked".into()))
    })
}

impl Total {
    fn add(&mut self, seed: u64, outcome: Result<fuzz::Stats, String>) {
        match outcome {
            Ok(s) => {
                self.stats.requests += s.requests;
                self.stats.accepted += s.accepted;
                self.stats.launches += s.launches;
                self.stats.restarts += s.restarts;
                if s.slowest_ms > self.stats.slowest_ms {
                    self.stats.slowest_ms = s.slowest_ms;
                    self.stats.slowest = format!("seed {seed}: {}", s.slowest);
                }
            }
            Err(why) => {
                self.failed += 1;
                // Failures that differ only in numbers are one kind.
                let mut class: String = why.chars().take(160).collect();
                class.retain(|c| !c.is_ascii_digit());
                let kind = self.kinds.entry(class).or_insert_with(|| Kind {
                    seeds: 0,
                    first: seed,
                    why: why.clone(),
                });
                kind.seeds += 1;
                if seed < kind.first {
                    (kind.first, kind.why) = (seed, why);
                }
            }
        }
    }
}
