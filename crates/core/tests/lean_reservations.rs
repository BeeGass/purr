//! Conformance tests comparing `Purr.Reservations` in Lean (`proof/Conform/Main.lean`)
//! against `purr_core::reserve::{Period, Stay}` and block-max `openings` semantics.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use purr_core::reserve::{Period, Stay};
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

#[test]
fn reservations_stay_openings_and_period_conformance() -> Result<(), Box<dyn std::error::Error>> {
    let Some(bin) = conform_bin() else {
        eprintln!("SKIPPED: build proof/.lake/build/bin/conform first");
        return Ok(());
    };
    let mut ses = Session::start(&bin)?;

    // 1. Stay::until matches Lean stayUntil across bounded/unbounded reservations.
    for at in [0_i64, 10, 50] {
        for limit in [5_i64, 30, 100] {
            let unb = Stay {
                limit: Span(limit),
                ..Stay::default()
            };
            let got = ses.ask(&format!("reservations-stay {at} {limit} 0"))?;
            assert_eq!(got, unb.until(Time(at)).0.to_string());

            let resv = Period {
                from: Time(0),
                until: Time(60),
                every: None,
            };
            let bounded = Stay {
                limit: Span(limit),
                within: Some(resv),
                ..Stay::default()
            };
            let got = ses.ask(&format!("reservations-stay {at} {limit} 1 0 60"))?;
            assert_eq!(got, bounded.until(Time(at)).0.to_string());
        }
    }

    // 2. Periodic occurrences never overlap when every >= stop - start (matches Period::meets).
    for (start, stop, every) in [(0_i64, 10_i64, 10_i64), (0, 10, 24), (5, 20, 15)] {
        for k in [0_i64, 1, 5] {
            let got = ses.ask(&format!("reservations-periodic {start} {stop} {every} {k}"))?;
            assert_eq!(
                got, "0",
                "unexpected overlap for {start}..{stop} every {every} k={k}"
            );
        }
        let a = Period {
            from: Time(start),
            until: Time(stop),
            every: None,
        };
        let b = Period {
            from: Time(start + every),
            until: Time(stop + every),
            every: None,
        };
        assert!(!a.meets(&b));
    }

    // 3. Block-maximum opening summary matches brute-force scan.
    let entries: &[Option<i64>] = &[None, Some(10), None, Some(50), Some(30)];
    for target in [-5_i64, 0, 10, 30, 50, 51] {
        let mut cmd = format!("reservations-open {target} {}", entries.len());
        for e in entries {
            match e {
                None => cmd.push_str(" -"),
                Some(v) => write!(cmd, " {v}")?,
            }
        }
        let got = ses.ask(&cmd)?;
        let expected_open = entries.iter().any(|e| e.is_some_and(|v| v >= target));
        let expected_cnt = entries
            .iter()
            .filter(|e| e.is_some_and(|v| v >= target))
            .count();
        assert_eq!(got, format!("{} {expected_cnt}", i32::from(expected_open)));
    }
    Ok(())
}
