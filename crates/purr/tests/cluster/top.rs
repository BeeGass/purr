//! `purr top` in a pseudo terminal, as a person has it.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize};

use crate::harness::{Cluster, can_run};

/// Two ends of a terminal of 80 by 24 characters, and everything written to it.
pub(crate) struct Terminal {
    master: File,
    slave: File,
    seen: Arc<Mutex<String>>,
}

impl Terminal {
    pub(crate) fn new() -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let name = ptsname(&master, Vec::new()).unwrap();
        let name = name.into_string().unwrap();
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(rustix::fs::OFlags::NOCTTY.bits() as i32)
            .open(name)
            .unwrap();
        let size = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&master, size).unwrap();
        let master = File::from(master);
        let seen = Arc::new(Mutex::new(String::new()));
        let mut reading = master.try_clone().unwrap();
        let into = Arc::clone(&seen);
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            // Reading fails once no program has the terminal any more.
            while let Ok(read @ 1..) = reading.read(&mut buffer) {
                into.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buffer[..read]));
            }
        });
        Self {
            master,
            slave,
            seen,
        }
    }

    /// Starts `purr top` on it.
    fn top(&self, c: &Cluster) -> Child {
        let mut command = c.command("purr", &["top", "--delay=1"]);
        let end = || Stdio::from(self.slave.try_clone().unwrap());
        command.stdin(end()).stdout(end()).stderr(end());
        command.env("TERM", "xterm").env_remove("NO_COLOR");
        command.spawn().unwrap()
    }

    /// Runs a command on it to its end, and gives all that it wrote there.
    #[track_caller]
    pub(crate) fn run(&self, mut command: Command) -> String {
        self.forget();
        let end = || Stdio::from(self.slave.try_clone().unwrap());
        command.stdin(end()).stdout(end()).stderr(end());
        assert_eq!(ends(command.spawn().unwrap()), 0, "{:?}", self.seen());
        // What came before this mark has been read once the mark is there.
        (&self.slave).write_all(b"@done").unwrap();
        self.shows("@done");
        self.seen()
    }

    /// Forgets what has been written, so that only what comes now counts.
    fn forget(&self) {
        self.seen.lock().unwrap().clear();
    }

    fn seen(&self) -> String {
        self.seen.lock().unwrap().clone()
    }

    #[track_caller]
    fn shows(&self, text: &str) {
        let started = Instant::now();
        while !self.seen().contains(text) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "no {text:?} in {:?}",
                self.seen()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn type_keys(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }

    /// True if the terminal waits for lines and shows what is typed, as it did before.
    fn is_as_before(&self) -> bool {
        let modes = tcgetattr(&self.slave).unwrap().local_modes;
        modes.contains(LocalModes::ICANON | LocalModes::ECHO)
    }
}

fn ends(mut child: Child) -> i32 {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code().unwrap_or(-1);
        }
        assert!(started.elapsed() < Duration::from_secs(10), "it stays");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn one_can_look_at_the_cluster_and_act_on_a_job() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let script = "echo hello from the job; sleep 60";
    let job = c.sbatch(&["-J", "watched", "-o", "out"], script);
    c.sbatch(&["-J", "waiting", "-H"], "true");
    c.wait_file("out", "hello");

    let mut terminal = Terminal::new();
    assert!(terminal.is_as_before());
    let child = terminal.top(&c);
    terminal.shows("watched");
    terminal.shows("waiting");
    terminal.shows("(JobHeldUser)");
    assert!(!terminal.is_as_before(), "keys are read one by one");

    // The job: why it is as it is, the end of its output, and what it uses.
    terminal.forget();
    terminal.type_keys("\r");
    terminal.shows("has been running on n0");
    terminal.shows("hello from the job");
    terminal.shows("cpus 0.0/");

    // Back to the queue, and cancel it after a yes.
    terminal.forget();
    terminal.type_keys("\x1b");
    terminal.shows("enter job");
    terminal.type_keys("c");
    terminal.shows(&format!("Cancel job {job} (watched)? [y/N]"));
    terminal.type_keys("y");
    terminal.shows(&format!("job {job} cancelled"));
    c.wait_state(job, &["CANCELLED"]);

    terminal.forget();
    terminal.type_keys("q");
    assert_eq!(ends(child), 0);
    terminal.shows("\x1b[?1049l");
    assert!(terminal.is_as_before());

    // A signal ends it, and the terminal is given back all the same.
    terminal.forget();
    let child = terminal.top(&c);
    terminal.shows("waiting");
    let pid = Pid::from_child(&child);
    rustix::process::kill_process(pid, Signal::TERM).unwrap();
    assert_eq!(ends(child), 0);
    terminal.shows("\x1b[?1049l");
    assert!(terminal.is_as_before());
}

/// Without a terminal it says so and changes nothing.
#[test]
fn top_wants_a_terminal() {
    if !can_run() {
        return;
    }
    let c = Cluster::single();
    let said = c.run("purr", &["top"]);
    assert_eq!((said.code, said.out.as_str()), (1, ""));
    assert!(said.err.contains("needs a terminal"), "{said:?}");
}
