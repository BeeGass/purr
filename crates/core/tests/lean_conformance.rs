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
