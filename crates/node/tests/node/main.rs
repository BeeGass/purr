//! The node daemon against a scripted controller, with clients that speak as `srun` does.
//!
//! This binary is also what the daemon executes for its shepherds (`shepherd ...`), a node
//! daemon of its own that a test can stop and start (`noded ...`), and two programs that
//! jobs run (`stamp` prints when it started, `hog MB` uses memory). `measure` prints how long
//! launches and reports take.
//!
//! `PURR_SLOW_TESTS=1` adds the tests that wait for a minute or so.

// There is no libtest here to tell clippy that all of this is test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Nor is anything here part of an interface.
#![allow(missing_docs, unreachable_pub)]

/// Lists the tests of a module.
macro_rules! tests {
    ($($name:ident),* $(,)?) => {
        pub const TESTS: &[crate::Test] =
            &[$((concat!(module_path!(), "::", stringify!($name)), $name)),*];
    };
}

mod batch;
mod cluster;
mod fixture;
mod hooks;
mod hostile;
mod interactive;
mod measure;
mod root;
mod spare;
mod steps;
mod system;
mod throwaway;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use purr_net::poll::Waker;

pub type Test = (&'static str, fn());

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("shepherd") => std::process::exit(purr_node::shepherd::main(args)),
        Some("noded") => noded(&args[1..]),
        // The daemon asks its meter about the GPUs; it must never start the tests again.
        Some("meter") => std::process::exit(purr_node::meter::main(args[1..].to_vec())),
        Some("stamp") => stamp(),
        Some("measure") => measure::main(),
        Some("hog") => hog(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(0)),
        _ => run(&args),
    }
}

/// `noded NAME CONTROLLER RUN_DIR SPOOL_DIR stop|forever`: with `stop`, the daemon stops when
/// its standard input ends.
fn noded(args: &[String]) {
    let stop = Waker::new().unwrap();
    if args[4] == "forever" {
        // As the real binary does: SIGTERM stops the daemon, and jobs go on.
        purr_sys::signal::watch(&[libc::SIGTERM], stop.as_fd()).unwrap();
    } else {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let _ = std::io::stdin().read_to_end(&mut Vec::new());
            stop.wake();
        });
    }
    let options = purr_node::NodeOptions {
        name: args[0].clone(),
        controller: PathBuf::from(&args[1]),
        run_dir: PathBuf::from(&args[2]),
        spool_dir: PathBuf::from(&args[3]),
        link: None,
    };
    if let Err(e) = purr_node::run(options, stop) {
        eprintln!("noded: {e}");
        std::process::exit(1);
    }
}

/// Nanoseconds on the monotonic clock, which all processes share.
pub fn monotonic_ns() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

fn stamp() {
    let at = monotonic_ns();
    println!("{at}");
}

fn hog(mb: usize) {
    let mut memory = vec![0_u8; mb << 20];
    for page in (0..memory.len()).step_by(4096) {
        memory[page] = 1;
    }
    std::io::stdout().flush().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::hint::black_box(&memory);
}

pub fn slow_tests() -> bool {
    std::env::var_os("PURR_SLOW_TESTS").is_some()
}

/// Runs the tests whose names contain one of the given words, several at a time.
fn run(args: &[String]) {
    let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let all = [
        batch::TESTS,
        interactive::TESTS,
        steps::TESTS,
        cluster::TESTS,
        system::TESTS,
        hostile::TESTS,
        spare::TESTS,
        root::TESTS,
        hooks::TESTS,
        throwaway::TESTS,
    ];
    let chosen: VecDeque<Test> = all
        .concat()
        .into_iter()
        .filter(|(name, _)| filters.is_empty() || filters.iter().any(|f| name.contains(f.as_str())))
        .collect();
    let count = chosen.len();
    let queue = Mutex::new(chosen);
    let failed = Mutex::new(Vec::new());
    let threads = std::env::var("PURR_TEST_THREADS")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(8_usize);
    std::thread::scope(|scope| {
        for _ in 0..threads.min(count.max(1)) {
            scope.spawn(|| {
                loop {
                    let Some((name, test)) = queue.lock().unwrap().pop_front() else {
                        return;
                    };
                    let start = Instant::now();
                    let passed = std::panic::catch_unwind(test).is_ok();
                    let took = start.elapsed().as_secs_f32();
                    let outcome = if passed { "ok" } else { "FAILED" };
                    println!("test {name} ... {outcome} ({took:.2}s)");
                    if !passed {
                        failed.lock().unwrap().push(name);
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    println!("\n{} passed, {} failed", count - failed.len(), failed.len());
    if !failed.is_empty() {
        println!("failures: {failed:#?}");
        std::process::exit(101);
    }
}
