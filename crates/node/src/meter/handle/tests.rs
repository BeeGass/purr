//! Tests of a meter as a program: one that dies, hangs, writes without end or is not there,
//! and one that is asked for a description.

use super::*;
use crate::meter::LINE;

fn shell(script: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(script);
    command
}

/// What a meter delivers until it fails, has delivered `most` samples, or time is up.
fn drain(meter: &mut Meter, most: usize) -> (Vec<MeterSample>, Option<io::ErrorKind>) {
    let poller = Poller::new().unwrap();
    poller.add(meter.as_fd(), 0, false).unwrap();
    let (mut ready, mut samples) = (Vec::new(), Vec::new());
    let start = Instant::now();
    while samples.len() < most && start.elapsed() < Duration::from_secs(10) {
        poller
            .wait(Some(Duration::from_millis(100)), &mut ready)
            .unwrap();
        match meter.read() {
            Ok(new) => samples.extend(new),
            Err(e) => return (samples, Some(e.kind())),
        }
    }
    (samples, None)
}

/// True once the process is gone or only waits to be collected.
fn over(pid: &str) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        if stat
            .rsplit_once(") ")
            .is_none_or(|(_, rest)| rest.starts_with('Z'))
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn a_meter_that_dies_in_the_middle_of_a_sample_gives_the_whole_ones() {
    let script = "printf 'gpu /dev/nvidia0 memory 5\\nend\\nuse /dev/nvidia0 pid 1\\n'";
    let mut meter = Meter::run(shell(script)).unwrap();
    let (samples, end) = drain(&mut meter, usize::MAX);
    assert_eq!(samples.len(), 1);
    assert_eq!((samples[0].cards[0].mem_mb, samples[0].uses.len()), (5, 0));
    assert_eq!(end, Some(io::ErrorKind::UnexpectedEof));

    // Also when the end is there together with the sample: the sample comes first.
    let mut meter = Meter::run(shell("echo end")).unwrap();
    assert!(over(&meter.child.as_ref().unwrap().id().to_string()));
    assert_eq!(meter.read().unwrap().len(), 1);
    let end = meter.read().unwrap_err();
    assert_eq!(end.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn a_meter_that_hangs_is_ended_with_all_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().join("pids");
    let script = format!("sleep 60 & echo $$ $! > {}; echo end; wait", pids.display());
    let started = Instant::now();
    let mut meter = Meter::run(shell(&script)).unwrap();
    // Until it has said something, it has the longer time of a driver that loads.
    assert!(meter.deadline() >= started + STARTING);
    assert_eq!(drain(&mut meter, 1).0.len(), 1);
    let left = meter.deadline().saturating_duration_since(Instant::now());
    assert!(left <= HUNG && left > HUNG / 2, "{left:?}");
    // Nothing more comes, and reading does not wait for it.
    let before = Instant::now();
    assert_eq!(meter.read().unwrap(), []);
    assert!(before.elapsed() < Duration::from_secs(1));
    let pids = std::fs::read_to_string(pids).unwrap();
    let before = Instant::now();
    drop(meter);
    assert!(before.elapsed() < Duration::from_secs(1));
    for pid in pids.split_whitespace() {
        assert!(over(pid), "{pid} is still there");
    }
}

#[test]
fn a_meter_that_never_stops_writing_is_given_up() {
    for script in ["exec yes end", "exec cat /dev/zero"] {
        let mut meter = Meter::run(shell(script)).unwrap();
        let start = Instant::now();
        let end = loop {
            // However much is waiting, one call takes a bounded part of it.
            match meter.read() {
                Ok(samples) => assert!(samples.len() <= BACKLOG),
                Err(e) => break e,
            }
            assert!(start.elapsed() < Duration::from_secs(10), "{script}");
            assert!(meter.parser.line.len() <= LINE);
        };
        assert_eq!(end.kind(), io::ErrorKind::Other, "{script}");
    }
}

#[test]
fn a_program_that_is_not_there_is_an_error() {
    assert!(Meter::start(Some("/nonexistent/meter")).is_err());
}

#[test]
fn asking_for_a_description_takes_no_longer_than_allowed() {
    let all = "echo 'model /dev/nvidia0 A'";
    let text = answer(shell(all), Duration::from_secs(10)).unwrap();
    assert_eq!(descriptions(&text)[0].model, "A");
    // One line arrives, a second never ends.
    let hangs = "echo 'model /dev/nvidia0 B'; printf 'model /dev/nvidia1 C'; sleep 60";
    let start = Instant::now();
    let text = answer(shell(hangs), Duration::from_millis(500)).unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    let found = descriptions(&text);
    assert_eq!((found.len(), found[0].model.as_str()), (1, "B"));
}
