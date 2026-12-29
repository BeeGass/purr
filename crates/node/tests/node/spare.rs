//! Guests and idle GPUs, with a shell script in the place of the meter: it prints what a file
//! next to it says, so that the test decides what the GPU does.

use std::fmt::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::cluster::{DeviceConfig, NodeParams, Sharing};
use purr_core::ids::GresIdx;
use purr_core::job::{DeviceAlloc, EndCause, Exit, JobState, NodeEnd};
use purr_core::msg::CtlMsg;
use purr_core::spec::{JobKind, WarnSignal};
use purr_core::step::{FromStep, Knock};
use purr_core::time::Span;

use crate::fixture::{Client, Ctl, Job, Node, Setup, line_of, read, sh, wait_until};

tests!(
    pairing_reports_the_current_process_and_its_observed_activity,
    a_guest_stops_while_an_owner_computes_and_goes_on,
    a_guest_leaves_when_the_memory_it_borrowed_is_needed,
    a_guest_told_to_leave_is_killed_after_the_grace_time,
    a_job_that_uses_more_than_its_share_is_ended,
    an_idle_job_is_warned,
    a_stopped_guest_does_not_stay_stopped_after_a_restart,
    a_guest_gets_only_idle_cores,
    an_interactive_guest_is_sent_away_like_a_script,
    a_real_gpu_is_found_and_measured,
    a_meter_that_hangs_is_replaced,
);

/// KillWait for the tests that do not wait for it.
const SHORT: Span = Span::from_secs(1);
/// The units of the only GPU: ten shards of a GPU of 1000 MB.
const UNITS: u32 = 10;
const MEMORY: u64 = 1000;

struct FakeMeter(PathBuf);

impl FakeMeter {
    fn new(ctl: &Ctl) -> Self {
        let program = ctl.path("meter");
        let script = "#!/bin/sh\n\
                      while :; do\n\
                      [ -e \"$0.hang\" ] && exec sleep 600\n\
                      cat \"$0.state\" 2>/dev/null; echo end; sleep 0.1\n\
                      done\n";
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let meter = Self(program);
        meter.says(0, &[]);
        meter
    }

    /// The GPU holds `used` MB, and these processes on it use this much memory and compute
    /// this much of the time.
    fn says(&self, used: u64, processes: &[(u32, u64, u8)]) {
        self.says_of_the_card("clock 2100", used, processes);
    }

    /// The same, with these words about the card itself.
    fn says_of_the_card(&self, card: &str, used: u64, processes: &[(u32, u64, u8)]) {
        let mut text = format!("gpu /dev/null memory {MEMORY} used {used} busy 0 temp 40 {card}\n");
        for (pid, memory, busy) in processes {
            // Writing into a string cannot fail.
            let _ = writeln!(text, "use /dev/null pid {pid} used {memory} busy {busy}");
        }
        let state = self.0.with_extension("state");
        let next = self.0.with_extension("next");
        std::fs::write(&next, text).unwrap();
        std::fs::rename(next, state).unwrap();
    }

    /// A daemon that runs this meter.
    fn node(&self, ctl: &Ctl, kill_wait: Span) -> Node {
        let params = NodeParams {
            gpu_meter: Some(self.0.to_str().unwrap().to_owned()),
            kill_wait,
            spare_margin_mb: 100,
            ..NodeParams::default()
        };
        ctl.start(
            "n1",
            Setup {
                params,
                ..Setup::default()
            },
        )
    }
}

/// A batch job that holds shards of the GPU, or all of it.
fn holding(node: &Node, script: &str, units: u32, guest: bool) -> Job {
    let mut job = Job::batch(node, script);
    job.info.gres_names = vec!["gpu".into(), "shard".into()];
    job.info.peers[0].devices = vec![DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: Some("/dev/null".into()),
        units: UNITS,
        shared_as: Some("shard".into()),
    }];
    let whole = units == UNITS;
    job.alloc()[0].devices = vec![DeviceAlloc {
        kind: GresIdx(u8::from(!whole)),
        device: 0,
        units,
    }];
    Arc::make_mut(&mut job.info.alloc).guest = guest;
    job.info.sharing = Sharing {
        spare: guest,
        grace: Span::from_secs(1),
        ..Sharing::default()
    };
    job
}

fn pairing_reports_the_current_process_and_its_observed_activity() {
    use purr_core::msg::NodeMsg;
    use purr_core::pairing::Load;
    let ctl = Ctl::new();
    let meter = FakeMeter::new(&ctl);
    let params = NodeParams {
        gpu_meter: Some(meter.0.to_str().unwrap().to_owned()),
        gpu_pairing: true,
        kill_wait: SHORT,
        ..NodeParams::default()
    };
    let mut node = ctl.start(
        "n1",
        Setup {
            params,
            ..Setup::default()
        },
    );
    let job = holding(
        &node,
        "#!/bin/sh\necho $$ > active\nexec sleep 15\n",
        6,
        false,
    );
    let run = job.launch(&mut node);
    let pid = line_of(&job.work().join("active"));
    let rows = format!(
        "gpu /dev/null memory 1000 used 400 busy 40\nuse /dev/null pid {pid} used 400 busy 40 sm 77 hbm 19 tensor 92 pcie 64 nvlink 50\n"
    );
    std::fs::write(meter.0.with_extension("state"), rows).unwrap();
    let start = Instant::now();
    let sample = loop {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no valid profile"
        );
        if let NodeMsg::GpuProfiles(list) = node.next()
            && let [sample] = list.as_slice()
        {
            break *sample;
        }
    };
    assert_eq!((sample.run, sample.device), (run, 0));
    assert_eq!(
        sample.load,
        Load {
            compute: 77,
            resident: 40,
            memory: Some(19),
            tensor: Some(92),
            pcie: Some(64),
            nvlink: Some(50)
        }
    );
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    assert_eq!(node.report(run).end, NodeEnd::Ended);
}

/// The length of a file a job appends to, once it has stood still for a while.
fn standing(path: &std::path::Path) -> usize {
    let mut length = 0;
    wait_until("the job to stand still", || {
        length = read(path).len();
        std::thread::sleep(Duration::from_millis(500));
        read(path).len() == length
    });
    length
}

fn a_guest_stops_while_an_owner_computes_and_goes_on() {
    let ctl = Ctl::new();
    let meter = FakeMeter::new(&ctl);
    let mut node = meter.node(&ctl, SHORT);
    // The guest first: with nobody else on the GPU it may compute at once.
    let mut guest = holding(
        &node,
        "#!/bin/sh\necho $$ > guest\nwhile :; do echo >> ticks; sleep 0.05; done\n",
        4,
        true,
    );
    // Less than it is stopped for: that time does not count.
    guest.info.limit = Span::from_secs(8);
    let guest_run = guest.launch(&mut node);
    let ticks = guest.work().join("ticks");
    wait_until("the guest to run", || ticks.exists());
    // An owner that is there before the first measurement is waited out.
    node.gpu_report(|r| r.devices[0].is_some());
    let owner = holding(
        &node,
        "#!/bin/sh\necho $$ > owner\nexec sleep 30\n",
        5,
        false,
    );
    let owner_run = owner.launch(&mut node);
    let pid: u32 = line_of(&owner.work().join("owner")).parse().unwrap();
    // The guest's own computing is in nobody's way.
    let own: u32 = line_of(&guest.work().join("guest")).parse().unwrap();
    meter.says(100, &[(own, 100, 90)]);
    node.gpu_report(|r| r.devices[0].is_some_and(|g| g.guests > 0 && g.quiet));
    let length = read(&ticks).len();
    wait_until("the guest to go on computing", || {
        read(&ticks).len() > length
    });
    meter.says(100, &[(pid, 100, 90), (own, 100, 90)]);
    let stopped = standing(&ticks);
    let report = node.gpu_report(|r| r.runs.iter().any(|u| u.run == guest_run && u.frozen));
    let gpu = report.devices[0].unwrap();
    assert!(!gpu.quiet && gpu.owners > 0, "{gpu:?}");
    // With a group of its own the kernel holds it; without one it is signalled.
    let shepherd = read(&node.spool(guest_run).join("shepherd"));
    if let Some(group) = shepherd.lines().find_map(|l| l.strip_prefix("group /")) {
        let events = read(&PathBuf::from("/").join(group).join("cgroup.events"));
        assert!(events.contains("frozen 1"), "{events}");
    }

    meter.says(100, &[(pid, 100, 0)]);
    let start = Instant::now();
    wait_until("the guest to go on", || read(&ticks).len() > stopped);
    assert!(
        start.elapsed() > Duration::from_secs(8),
        "after a calm spell"
    );
    node.gpu_report(|r| r.devices[0].is_some_and(|g| g.quiet));
    for run in [guest_run, owner_run] {
        node.send(&CtlMsg::End {
            run,
            cause: EndCause::Cancelled(0),
        });
        assert_eq!(node.report(run).end, NodeEnd::Ended, "no time limit");
    }
}

fn a_guest_gets_only_idle_cores() {
    let script = "#!/bin/sh\n\
                  group=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/..\n\
                  echo $(nice) $(cat $group/cpu.idle 2>/dev/null)\n";
    // Ours may not be zero.
    let own = rustix::process::getpriority_process(None).unwrap();
    let idle_group = format!("{own} 1\n");
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    for guest in [true, false] {
        let job = holding(&node, script, 4, guest);
        let run = job.launch(&mut node);
        node.report(run);
        let said = read(&job.out());
        let allowed = if !guest {
            vec![format!("{own} 0\n"), format!("{own}\n")]
        } else if node.hello.hardware.enforcement.cpu_time {
            // The group is idle, and niceness stays as it was.
            vec![idle_group.clone()]
        } else {
            // Without the cpu controller it is nice.
            vec!["19 0\n".to_owned(), "19\n".to_owned()]
        };
        assert!(allowed.contains(&said), "guest {guest}: {said:?}");
        std::fs::remove_file(job.out()).unwrap();
    }
    if !crate::system::systemd() {
        println!("skipped: no user systemd here to delegate a cgroup");
        return;
    }
    let ctl = Ctl::new();
    let setup = Setup {
        scope: true,
        ..Setup::default()
    };
    let mut node = ctl.start("n1", setup);
    let job = holding(&node, script, 4, true);
    let run = job.launch(&mut node);
    node.report(run);
    assert_eq!(
        read(&job.out()),
        idle_group,
        "an idle group instead of niceness"
    );
}

fn a_meter_that_hangs_is_replaced() {
    let ctl = Ctl::new();
    let meter = FakeMeter::new(&ctl);
    let mut node = meter.node(&ctl, SHORT);
    let job = holding(&node, "#!/bin/sh\nexec sleep 60\n", UNITS, false);
    let run = job.launch(&mut node);
    node.gpu_report(|r| r.devices[0].is_some());
    std::fs::write(meter.0.with_extension("hang"), "").unwrap();
    let start = Instant::now();
    node.gpu_report(|r| r.devices[0].is_none());
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    std::fs::remove_file(meter.0.with_extension("hang")).unwrap();
    node.gpu_report(|r| r.devices[0].is_some());
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    node.report(run);
}

/// Only where asked for: it takes an NVIDIA GPU and its driver.
fn a_real_gpu_is_found_and_measured() {
    if std::env::var_os("PURR_GPU_TESTS").is_none() {
        println!("skipped: set PURR_GPU_TESTS=1 on a machine with an NVIDIA GPU");
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let found = node.hello.hardware.gpus.clone();
    assert!(found.first().is_some_and(|g| g.mem_mb > 0), "{found:?}");
    let mut job = holding(&node, "#!/bin/sh\nexec sleep 30\n", UNITS, false);
    job.info.peers[0].devices[0].file = Some(found[0].file.clone());
    let run = job.launch(&mut node);
    let report = node.gpu_report(|r| r.devices[0].is_some() && !r.runs.is_empty());
    println!("{found:?}\n{report:?}");
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    node.report(run);
}

fn an_interactive_guest_is_sent_away_like_a_script() {
    let ctl = Ctl::new();
    let mut node = ctl.node("n1");
    let mut job = holding(&node, "", 4, true);
    job.script = None;
    job.spec().kind = JobKind::Run;
    job.spec().argv = sh("echo ready; exec sleep 30");
    let run = job.launch(&mut node);
    let mut client = Client::knock(&node, &Knock::Attach(run), &[]);
    client.wait_for(|m| matches!(m, FromStep::Output { .. }));
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Yield,
    });
    let outcome = client.finish();
    let end = outcome.ended.map(|e| (e.0.signal, e.1));
    assert_eq!(end, Some((libc::SIGTERM as u8, NodeEnd::Yielded)));
    assert!(
        outcome.text(true).contains("DUE TO PREEMPTION"),
        "{outcome:?}"
    );
    assert_eq!(node.report(run).end, NodeEnd::Yielded);
}

fn a_guest_leaves_when_the_memory_it_borrowed_is_needed() {
    let ctl = Ctl::new();
    let meter = FakeMeter::new(&ctl);
    let mut node = meter.node(&ctl, SHORT);
    // One leaves on SIGTERM with a failure, the next with success: both were made to leave.
    for code in [3, 0] {
        meter.says(0, &[]);
        let script = format!(
            "#!/bin/sh\ntrap 'echo bye; exit {code}' TERM\necho ready > ready\n\
             while :; do sleep 0.05; done\n"
        );
        let guest = holding(&node, &script, 4, true);
        let guest_run = guest.launch(&mut node);
        wait_until("the guest", || guest.work().join("ready").exists());
        let owner = holding(&node, "#!/bin/sh\nexec sleep 30\n", UNITS, false);
        let owner_run = owner.launch(&mut node);
        // More is given out than there is, and the card is full.
        meter.says(MEMORY - 10, &[]);
        let report = node.report(guest_run);
        let said = (report.end, report.exit.code);
        assert_eq!(said, (NodeEnd::Yielded, code), "{report:?}");
        assert_eq!(report.steps[0].state, JobState::Preempted, "{report:?}");
        let out = read(&guest.out());
        assert!(
            out.contains("DUE TO PREEMPTION") && out.contains("bye"),
            "{out}"
        );
        meter.says(0, &[]);
        std::fs::remove_file(guest.work().join("ready")).unwrap();
        node.send(&CtlMsg::End {
            run: owner_run,
            cause: EndCause::Cancelled(0),
        });
        node.report(owner_run);
    }
}

fn a_guest_told_to_leave_is_killed_after_the_grace_time() {
    let ctl = Ctl::new();
    let meter = FakeMeter::new(&ctl);
    // KillWait would give it half a minute.
    let mut node = meter.node(&ctl, Span::from_secs(30));
    let mut guest = holding(
        &node,
        "#!/bin/sh\ntrap 'echo warned >> warned' USR1\ntrap '' TERM\necho ready > ready\n\
         while :; do sleep 0.05; done\n",
        4,
        true,
    );
    guest.spec().warn = Some(WarnSignal {
        signal: libc::SIGUSR1,
        before: Span::from_secs(60),
        batch_only: true,
    });
    let run = guest.launch(&mut node);
    wait_until("the guest", || guest.work().join("ready").exists());
    let start = Instant::now();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Yield,
    });
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Yielded, "{report:?}");
    assert_eq!(report.exit.signal, libc::SIGKILL as u8);
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_secs(10),
        "{took:?}"
    );
    assert_eq!(read(&guest.work().join("warned")), "warned\n");
}

fn a_job_that_uses_more_than_its_share_is_ended() {
    let ctl = Ctl::new();
    let meter = FakeMeter::new(&ctl);
    let mut node = meter.node(&ctl, SHORT);
    // An owner may, unless shards are enforced: only guests are bound by their share alone.
    for guest in [false, true] {
        meter.says(0, &[]);
        let job = holding(
            &node,
            "#!/bin/sh\necho $$ > pid\nsleep 1.5\necho done\n",
            4,
            guest,
        );
        let run = job.launch(&mut node);
        let pid: u32 = line_of(&job.work().join("pid")).parse().unwrap();
        meter.says_of_the_card("clock 1900 slowed", 500, &[(pid, 500, 50)]);
        let report = node.report(run);
        let out = read(&job.out());
        if guest {
            assert_eq!(report.end, NodeEnd::ShardLimit, "{report:?}");
            let why = "used 500 MB of memory on GPU 0, but 4 of its 10 shards allow 400 MB";
            assert_eq!(report.note.as_deref(), Some(why));
            assert!(out.contains(why), "{out}");
        } else {
            assert_eq!((report.end, report.exit), (NodeEnd::Ended, Exit::default()));
            assert_eq!(out, "done\n");
            assert_eq!(report.usage.gpu_mem_mb, 500);
            assert!(report.usage.gpu_us > 0, "{:?}", report.usage);
            // Kernels ran while the meter gave this clock, and the card was slowed down.
            assert_eq!(report.usage.gpu_mhz, 1900);
            assert!(report.usage.gpu_slowed_us > 500_000, "{:?}", report.usage);
        }
        std::fs::remove_file(job.work().join("pid")).unwrap();
    }
}

fn an_idle_job_is_warned() {
    let ctl = Ctl::new();
    let meter = FakeMeter::new(&ctl);
    let mut node = meter.node(&ctl, SHORT);
    let mut job = holding(&node, "#!/bin/sh\nexec sleep 30\n", UNITS, false);
    job.info.sharing.idle_warn = Some(Span::from_secs(1));
    job.info.sharing.idle_end = Some(Span::from_mins(120));
    let run = job.launch(&mut node);
    let report = node.gpu_report(|r| r.runs.iter().any(|u| u.idle >= Span::from_secs(2)));
    assert_eq!(report.runs[0].run, run);
    let out = read(&job.out());
    let warning = format!(
        "slurmstepd: warning: job {} has not used its GPUs for 0:00:01; it is cancelled when \
         that reaches 2:00:00\n",
        run.job
    );
    assert_eq!(out, warning, "said once");
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::GpuIdle,
    });
    node.report(run);
    assert!(read(&job.out()).contains("DUE TO IDLE GPUS"));
}

fn a_stopped_guest_does_not_stay_stopped_after_a_restart() {
    let ctl = Ctl::new();
    let meter = FakeMeter::new(&ctl);
    let mut node = meter.node(&ctl, SHORT);
    let guest = holding(
        &node,
        "#!/bin/sh\nwhile :; do echo >> ticks; sleep 0.05; done\n",
        4,
        true,
    );
    let guest_run = guest.launch(&mut node);
    let ticks = guest.work().join("ticks");
    wait_until("the guest to run", || ticks.exists());
    let owner = holding(
        &node,
        "#!/bin/sh\necho $$ > owner\nwhile [ ! -e stop ]; do sleep 0.05; done\n",
        5,
        false,
    );
    let owner_run = owner.launch(&mut node);
    let pid: u32 = line_of(&owner.work().join("owner")).parse().unwrap();
    meter.says(100, &[(pid, 100, 90)]);
    let stopped = standing(&ticks);
    node.stop_daemon(true);
    // The owner is over before anybody looks again.
    std::fs::write(guest.work().join("stop"), "").unwrap();
    wait_until("the owner to end", || {
        node.spool(owner_run).join("report").exists()
    });
    meter.says(0, &[]);
    node.start_daemon();
    wait_until("the guest to go on", || read(&ticks).len() > stopped);
    node.send(&CtlMsg::End {
        run: guest_run,
        cause: EndCause::Cancelled(0),
    });
    node.report(guest_run);
}
