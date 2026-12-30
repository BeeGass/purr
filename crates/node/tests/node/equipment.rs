//! Disposable-VM tests with a private site driver. Its only device is a text
//! file beside the executable. These tests do not open the host's controls.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use purr_core::cluster::DeviceConfig;
use purr_core::equipment::{Caps, Driver, Profile};
use purr_core::ids::GresIdx;
use purr_core::job::{DeviceAlloc, EndCause, NodeEnd};
use purr_core::msg::{CtlMsg, NodeMsg};

use crate::fixture::{Ctl, Job, Node, Setup, line_of, read};
use crate::root::{alices, root_with_users};

tests!(
    slices_and_memory_are_verified_before_the_script_and_restored_after_failure,
    a_cancel_after_daemon_restart_restores_the_original_caps,
    a_half_applied_layout_and_a_missing_instance_start_no_task,
    a_failed_restore_blocks_the_next_owner_and_retries_after_restart,
    an_older_cleanup_never_writes_over_a_newer_device_owner,
    a_lost_shepherd_rolls_back_after_its_cgroup_empties,
    a_driver_timeout_does_not_start_the_job,
    an_ordinary_allocation_blocks_all_reconfiguration,
    clearance_survives_confirmation_and_daemon_replacement,
    a_never_delivered_grant_is_sealed_before_acknowledgement,
    a_lost_intent_cannot_acknowledge_a_still_active_device,
    an_admitted_launch_that_fails_before_spawn_also_gets_a_clearance,
    half_enrolled_anchor_without_register_blocks_daemon_startup,
    withdrawn_and_undelivered_grants_survive_daemon_restart,
);

const ORIGINAL: &str = "- 140000011 230000037 full 0\n";
const PROGRAM: &str = r#"#!/bin/sh
set -eu
d=$(dirname "$0")
cd "$d"
case "$1" in
  inspect)
    if [ -f hang ]; then exec sleep 90; fi
    cat device
    ;;
  cas)
    shift
    test "$1 $2 $3 $4 $5" = "$(cat device)" || exit 9
    shift 5
    if [ "$1" = - ] && [ -f no-restore ]; then exit 13; fi
    echo "$*" > device
    if [ "$1" != - ] && [ -f half ]; then exit 12; fi
    ;;
  slices)
    read -r owner rest < device
    test "$2" = "$owner"
    if [ -f missing ]; then exit 0; fi
    echo "MIG-test1 $d/compute $d/board $d/instance"
    ;;
  *) exit 10;;
esac
"#;

fn host(ctl: &Ctl, slices: bool) -> Node {
    let program = ctl.path("driver");
    fs::write(&program, PROGRAM).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(ctl.path("device"), ORIGINAL).unwrap();
    for path in ["compute", "board", "instance"] {
        fs::write(ctl.path(path), "").unwrap();
    }
    let mut setup = Setup::default();
    setup.params.hardware.push(Profile {
        name: "managed".into(),
        partition: "main".into(),
        default: true,
        driver: Driver::Program(program.display().to_string()),
        layout: slices.then(|| ("one".into(), 1)),
        attach_mib: Some(4096),
        caps: Caps { cpu: 100, gpu: 180 },
        peak: None,
        timeout: 1,
    });
    ctl.start("n", setup)
}

fn with_slice(node: &Node, script: &str) -> Job {
    let mut job = alices(node, script);
    job.spec()
        .res
        .set_extras(|e| e.hardware_profile = Some("managed".into()));
    job.info.gres_names = vec!["gpu".into()];
    job.info.peers[0].devices = vec![DeviceConfig {
        kind: "gpu".into(),
        model: None,
        file: None,
        units: 1,
        shared_as: None,
    }];
    job.alloc()[0].devices = vec![DeviceAlloc {
        kind: GresIdx(0),
        device: 0,
        units: 1,
    }];
    job
}

fn restored(ctl: &Ctl, node: &Node) {
    assert_eq!(read(&ctl.path("device")), ORIGINAL);
    assert!(!node.dir.join("spool/hardware-intent-v1").exists());
}

fn slices_and_memory_are_verified_before_the_script_and_restored_after_failure() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, true);
    let job = with_slice(
        &node,
        "#!/bin/sh\necho $CUDA_VISIBLE_DEVICES $PURR_HARDWARE_PROFILE $PURR_HARDWARE_LAYOUT $PURR_ATTACHED_MIB $PURR_CPU_LIMIT_UW $PURR_GPU_LIMIT_UW\nexit 17\n",
    );
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.exit.code, 17, "{report:?}");
    assert_eq!(
        read(&job.out()),
        "MIG-test1 managed one 4096 100000000 180000000\n"
    );
    restored(&ctl, &node);
}

fn long_job(node: &mut Node) -> Job {
    let job = alices(node, "#!/bin/sh\necho ready > ready\nexec sleep 60\n");
    job.launch(node);
    assert_eq!(line_of(&job.work().join("ready")), "ready");
    job
}

fn a_cancel_after_daemon_restart_restores_the_original_caps() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    let job = long_job(&mut node);
    let run = job.run();
    let during = read(&ctl.path("device"));
    assert!(during.ends_with(" 100000000 180000000 full 4096\n"));
    node.stop_daemon(true);
    assert!(node.start_daemon().running.contains(&run));
    let mut other = Job::batch(&node, "#!/bin/sh\ntouch leaked\n");
    other.info.partition = "ordinary".into();
    let second = other.launch(&mut node);
    assert_eq!(node.report(second).end, NodeEnd::BadNode);
    assert_eq!(read(&ctl.path("device")), during);
    assert!(!other.work().join("leaked").exists());
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    node.report(run);
    restored(&ctl, &node);
}

fn a_half_applied_layout_and_a_missing_instance_start_no_task() {
    if !root_with_users() {
        return;
    }
    for fault in ["half", "missing"] {
        let ctl = Ctl::new();
        let mut node = host(&ctl, true);
        fs::write(ctl.path(fault), "").unwrap();
        let job = with_slice(&node, "#!/bin/sh\ntouch started\n");
        let run = job.launch(&mut node);
        let report = node.report(run);
        assert_eq!(report.end, NodeEnd::BadNode, "{report:?}");
        assert!(!job.work().join("started").exists());
        restored(&ctl, &node);
    }
}

fn a_failed_restore_blocks_the_next_owner_and_retries_after_restart() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    fs::write(ctl.path("no-restore"), "").unwrap();
    let job = alices(&node, "#!/bin/sh\necho finished\n");
    let run = job.launch(&mut node);
    assert!(matches!(node.next(), NodeMsg::Unfit(why) if why.contains("recovery required")));
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::CleanupFailed, "{report:?}");
    assert!(!report.exit.success());
    let other = Job::batch(&node, "#!/bin/sh\ntouch leaked\n");
    let second = other.launch(&mut node);
    assert_eq!(node.report(second).end, NodeEnd::BadNode);
    assert!(!other.work().join("leaked").exists());
    node.stop_daemon(false);
    fs::remove_file(ctl.path("no-restore")).unwrap();
    node.start_daemon();
    restored(&ctl, &node);
}

fn an_older_cleanup_never_writes_over_a_newer_device_owner() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    let job = long_job(&mut node);
    let changed = "different-owner 81000000 130000000 next 2048\n";
    fs::write(ctl.path("device"), changed).unwrap();
    node.send(&CtlMsg::End {
        run: job.run(),
        cause: EndCause::Cancelled(0),
    });
    assert!(matches!(node.next(), NodeMsg::Unfit(_)));
    node.report(job.run());
    assert_eq!(read(&ctl.path("device")), changed);
    assert!(node.dir.join("spool/hardware-intent-v1").exists());
}

fn a_lost_shepherd_rolls_back_after_its_cgroup_empties() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    let job = long_job(&mut node);
    let pid = node.shepherd(job.run());
    purr_sys::process::kill(pid as i32, libc::SIGKILL).unwrap();
    let report = node.report(job.run());
    assert_eq!(report.end, NodeEnd::Lost);
    restored(&ctl, &node);
}

fn a_driver_timeout_does_not_start_the_job() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    fs::write(ctl.path("hang"), "").unwrap();
    let job = alices(&node, "#!/bin/sh\ntouch timedout\n");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadNode);
    assert!(
        report
            .note
            .as_deref()
            .unwrap_or_default()
            .contains("timed out"),
        "{report:?}"
    );
    assert!(!job.work().join("timedout").exists());
    restored(&ctl, &node);
}

fn an_ordinary_allocation_blocks_all_reconfiguration() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    let mut running = alices(&node, "#!/bin/sh\necho ready > ready\nexec sleep 60\n");
    running.info.partition = "ordinary".into();
    let run = running.launch(&mut node);
    assert_eq!(line_of(&running.work().join("ready")), "ready");
    let other = Job::batch(&node, "#!/bin/sh\ntouch changed\n");
    let attempt = other.launch(&mut node);
    assert_eq!(node.report(attempt).end, NodeEnd::BadNode);
    assert!(!other.work().join("changed").exists());
    restored(&ctl, &node);
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    node.report(run);
}

fn clearance_survives_confirmation_and_daemon_replacement() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    let job = alices(&node, "#!/bin/sh\necho once >> ran\n");
    let run = job.launch(&mut node);
    assert!(node.report(run).exit.success());
    crate::fixture::wait_until("job directory removed", || !node.spool(run).exists());
    node.send(&CtlMsg::CheckMemory(run));
    assert!(matches!(node.next(), NodeMsg::MemoryReleased(r) if r == run));
    node.stop_daemon(true);
    node.start_daemon();
    node.send(&CtlMsg::CheckMemory(run));
    assert!(matches!(node.next(), NodeMsg::MemoryReleased(r) if r == run));
    assert_eq!(read(&job.work().join("ran")), "once\n");
    restored(&ctl, &node);
}

fn a_never_delivered_grant_is_sealed_before_acknowledgement() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    let job = alices(&node, "#!/bin/sh\ntouch late\n");
    let run = job.run();
    node.send(&CtlMsg::CheckMemory(run));
    assert!(matches!(node.next(), NodeMsg::MemoryReleased(r) if r == run));
    node.stop_daemon(true);
    node.start_daemon();
    job.launch(&mut node);
    assert_eq!(node.report(run).end, NodeEnd::BadNode);
    assert!(!job.work().join("late").exists());
    restored(&ctl, &node);
}

fn a_lost_intent_cannot_acknowledge_a_still_active_device() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    let job = long_job(&mut node);
    let run = job.run();
    let held = read(&ctl.path("device"));
    fs::remove_file(node.dir.join("spool/hardware-intent-v1")).unwrap();
    node.send(&CtlMsg::End {
        run,
        cause: EndCause::Cancelled(0),
    });
    assert!(matches!(node.next(), NodeMsg::Unfit(_)));
    assert_eq!(node.report(run).end, NodeEnd::CleanupFailed);
    node.send(&CtlMsg::CheckMemory(run));
    assert!(node.quiet(std::time::Duration::from_millis(250)));
    let mut other = alices(&node, "#!/bin/sh\ntouch escaped\n");
    other.info.partition = "ordinary".into();
    let next = other.launch(&mut node);
    assert_eq!(node.report(next).end, NodeEnd::BadNode);
    assert!(!other.work().join("escaped").exists());
    assert_eq!(read(&ctl.path("device")), held);
}

fn an_admitted_launch_that_fails_before_spawn_also_gets_a_clearance() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    let job = alices(&node, "#!/bin/sh\ntouch unexpected\n");
    let run = job.run();
    // Fail the launch between the synced offer and supervisor spawn.
    let dir = node.spool(run);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("sock"), "occupied").unwrap();
    job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::BadNode, "{report:?}");
    assert!(!job.work().join("unexpected").exists());
    node.send(&CtlMsg::CheckMemory(run));
    assert!(matches!(node.next(), NodeMsg::MemoryReleased(r) if r == run));
    let other = alices(&node, "#!/bin/sh\necho resumed\n");
    let next = other.launch(&mut node);
    assert!(node.report(next).exit.success());
    restored(&ctl, &node);
}

fn half_enrolled_anchor_without_register_blocks_daemon_startup() {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("spool");
    fs::create_dir_all(&spool).unwrap();
    fs::set_permissions(&spool, fs::Permissions::from_mode(0o700)).unwrap();
    let epoch = [0x11_u8; 16];
    let epoch_path = spool.join("epoch");
    fs::write(&epoch_path, epoch).unwrap();
    fs::set_permissions(&epoch_path, fs::Permissions::from_mode(0o644)).unwrap();
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&epoch_path)
        .unwrap();
    match rustix::fs::fsetxattr(
        &file,
        "user.purr.hardware-enrolled-v1",
        &epoch,
        rustix::fs::XattrFlags::CREATE,
    ) {
        Ok(()) => {}
        Err(rustix::io::Errno::OPNOTSUPP) => {
            println!("skipped: filesystem does not support user xattrs");
            return;
        }
        Err(e) => panic!("failed to set enrollment anchor: {e}"),
    }
    let stop = purr_net::poll::Waker::new().unwrap();
    let options = purr_node::NodeOptions {
        name: "n".into(),
        controller: dir.path().join("absent.sock"),
        run_dir: dir.path().join("run"),
        spool_dir: spool,
        link: None,
        ready: None,
    };
    assert!(purr_node::run(options, stop).is_err());
}

fn withdrawn_and_undelivered_grants_survive_daemon_restart() {
    if !root_with_users() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = host(&ctl, false);
    // 1. Undelivered grant sealed across restart.
    let undelivered = alices(&node, "#!/bin/sh\ntouch late\n");
    let u_run = undelivered.run();
    node.send(&CtlMsg::CheckMemory(u_run));
    assert!(matches!(node.next(), NodeMsg::MemoryReleased(r) if r == u_run));
    node.stop_daemon(true);
    node.start_daemon();
    undelivered.launch(&mut node);
    assert_eq!(node.report(u_run).end, NodeEnd::BadNode);
    assert!(!undelivered.work().join("late").exists());

    // 2. Offered grant withdrawn before spawn persists across restart.
    let withdrawn = alices(&node, "#!/bin/sh\ntouch unexpected\n");
    let w_run = withdrawn.run();
    let dir = node.spool(w_run);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("sock"), "occupied").unwrap();
    withdrawn.launch(&mut node);
    assert_eq!(node.report(w_run).end, NodeEnd::BadNode);
    node.stop_daemon(true);
    node.start_daemon();
    node.send(&CtlMsg::CheckMemory(w_run));
    assert!(matches!(node.next(), NodeMsg::MemoryReleased(r) if r == w_run));
    restored(&ctl, &node);
}
