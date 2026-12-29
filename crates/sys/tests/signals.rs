//! A signal sent to a process the moment it was started reaches its program.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Only what runs jobs starts processes this way.
#![cfg(target_os = "linux")]

use std::ffi::CString;
use std::io::Read;
use std::os::fd::AsFd;
use std::time::Duration;

use purr_sys::spawn::{self, Command, Stream};
use purr_sys::{process, signal};

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

/// What a shepherd does: it has handlers of its own, and signals what it has just started. The
/// signal then often comes before the child has run at all.
#[test]
fn a_signal_at_once_reaches_the_program() {
    let (mut woken, wake) = std::io::pipe().unwrap();
    signal::watch(&[libc::SIGUSR1], wake.as_fd()).unwrap();
    std::thread::spawn(move || {
        let mut eight = [0; 8];
        while woken.read_exact(&mut eight).is_ok() {}
    });
    let mut survived = 0;
    for _ in 0..200 {
        let child = spawn::spawn(&Command {
            program: vec![c("/bin/sleep")],
            args: vec![c("sleep"), c("0.2")],
            env: Vec::new(),
            dir: c("/"),
            stdio: [
                Stream::Read(c("/dev/null")),
                Stream::Write {
                    path: c("/dev/null"),
                    truncate: false,
                    dirs: Vec::new(),
                    through: None,
                },
                Stream::Stdout,
            ],
            user: None,
            umask: 0o22,
            limits: Vec::new(),
            cpus: Vec::new(),
            memory: None,
            niceness: None,
            cgroup: None,
            terminal: false,
            pid_entry: None,
            tmp_entry: None,
            no_dir_message: Vec::new(),
            exec_message: Vec::new(),
            read_back: false,
            view: None,
            prolog: None,
            user_prolog: None,
            announce: None,
            keep: None,
        })
        .unwrap();
        process::kill(child.pid as i32, libc::SIGUSR1).unwrap();
        let exit = loop {
            if let Some(exit) = process::reap(child.pid).unwrap() {
                break exit;
            }
            std::thread::sleep(Duration::from_micros(200));
        };
        survived += u32::from(exit.signal != libc::SIGUSR1 as u8);
        // Each one that is missed takes the program its whole time.
        if survived == 10 {
            break;
        }
    }
    assert_eq!(survived, 0, "programs that never got the signal");
}
