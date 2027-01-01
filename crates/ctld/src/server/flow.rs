//! Admission to the reader completion queue and the durable release gate.
//! A frame is never split. Its full size counts before taking another.

use purr_core::msg::{JobEvent, Reply};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    /// Wait for the writer to advance a pending ticket.
    Wait,
    /// A fresh turn can continue without waiting for another worker.
    Wake,
    /// Try one nonblocking receive.
    Take,
}

pub(super) const fn ready(ticket: u64, durable: u64) -> bool {
    ticket <= durable
}

/// True if an answer waits for the disk in every `CommitMode`, or for the launch it is about, so
/// that nobody looks for a job where it is not yet.
pub(super) fn waits(reply: &Reply, launches: bool) -> bool {
    match reply {
        // Another cluster acts on it.
        Reply::Dispatch(_) => true,
        Reply::Event(JobEvent::Started(info)) => !launches || info.run.attempt > 0,
        _ => false, // exhaustive-ok: what is told to people
    }
}

pub(super) const fn next(pending: usize, held: usize, count: usize, bytes: usize) -> Action {
    const BYTES: usize = 1 << 20;
    if pending >= 8 || held >= BYTES {
        Action::Wait
    } else if count >= 32 || bytes >= BYTES {
        Action::Wake
    } else {
        Action::Take
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn admission_and_publication_match_the_lean_model_at_every_boundary() {
        let mut inputs = String::new();
        let mut outputs = String::new();
        let sizes = [0, (1 << 20) - 1, 1 << 20, (1 << 20) + 1];
        for pending in [0, 7, 8, 9] {
            for held in sizes {
                for count in [0, 31, 32, 33] {
                    for bytes in sizes {
                        let action = next(pending, held, count, bytes);
                        let blocked = pending >= 8 || held >= 1 << 20;
                        let spent = count >= 32 || bytes >= 1 << 20;
                        assert_eq!(action == Action::Wait, blocked);
                        assert_eq!(action == Action::Wake, !blocked && spent);
                        assert_eq!(action == Action::Take, !blocked && !spent);
                        let name = match action {
                            Action::Wait => "wait",
                            Action::Wake => "wake",
                            Action::Take => "take",
                        };
                        writeln!(inputs, "read-window {pending} {held} {count} {bytes}").unwrap();
                        writeln!(outputs, "{name}").unwrap();
                    }
                }
            }
        }
        for ticket in [0, 1, 2, u64::MAX] {
            for durable in [0, 1, 2, u64::MAX] {
                assert_eq!(ready(ticket, durable), ticket <= durable);
                writeln!(inputs, "read-ready {ticket} {durable}").unwrap();
                writeln!(outputs, "{}", u8::from(ready(ticket, durable))).unwrap();
            }
        }
        if let Some(program) = std::env::var_os("PURR_CONFORM") {
            let mut process = Command::new(program)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            process
                .stdin
                .take()
                .unwrap()
                .write_all(inputs.as_bytes())
                .unwrap();
            let output = process.wait_with_output().unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout).unwrap(), outputs);
        }
    }
}
