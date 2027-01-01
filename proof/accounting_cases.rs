//! Compare the answers from a Rust test with the executable Lean model built by proof/check.sh.

use std::io::{self, BufRead, BufReader, Write};
use std::process::{Command, Stdio};

pub(super) fn compare(cases: &[(String, String)]) -> io::Result<()> {
    assert_ne!(cases.len(), 0);
    let Some(program) = std::env::var_os("PURR_CONFORM") else {
        return Ok(());
    };
    let mut child = Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let output = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut lines = BufReader::new(output).lines();
    for (question, actual) in cases {
        writeln!(input, "{question}")?;
        let expected = lines.next().ok_or(io::ErrorKind::UnexpectedEof)??;
        assert_eq!(actual, &expected, "Lean disagrees on {question}");
    }
    drop(input);
    assert!(lines.next().is_none(), "extra response from the Lean model");
    assert!(child.wait()?.success());
    Ok(())
}
