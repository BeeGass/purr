//! No physical devices. Run only in the dedicated VM whose /dev/nvidia0
//! points at /dev/null. The mock meter and the broker live in this binary.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use purr_core::cluster::DeviceConfig;
use purr_core::gpu_mode::{Backend, Consent, Mps, Pool, Workload};
use purr_core::ids::GresIdx;
use purr_core::job::{DeviceAlloc, NodeEnd};
use purr_core::spec::{GresReq, Per};

use crate::fixture::{Ctl, Job, Node, Setup, read};
use crate::root::alices;

tests!(
    a_real_shepherd_only_starts_after_headroom_and_continues_while_renewed,
    lost_or_silent_broker_stops_a_running_attempt,
    missing_consent_and_pressure_or_a_stale_broker_fail_closed,
    discovered_mig_instances_are_required_and_other_instances_are_fenced,
);

pub fn emulated() -> bool {
    std::env::var_os("PURR_VM").is_some()
        && std::env::var_os("PURR_MANAGED_GPU_TEST").is_some()
        && fs::read_link("/dev/nvidia0").ok().as_deref() == Some(Path::new("/dev/null"))
}

pub fn meter(args: &[String]) {
    if args.first().is_some_and(|v| v == "--describe") {
        println!("gpu /dev/nvidia0 memory 16384");
        if std::env::var_os("PURR_EMULATE_MIG").is_some() {
            println!(
                "slice /dev/full card /dev/nvidia0 instance /dev/zero uuid MIG-test-1 memory 8192"
            );
            println!(
                "slice /dev/random card /dev/nvidia0 instance /dev/urandom uuid MIG-test-2 memory 8192"
            );
        }
        return;
    }
    loop {
        if writeln!(
            std::io::stdout(),
            "gpu /dev/nvidia0 memory 16384 used 0 busy 0 temp 40 clock 2100\nend"
        )
        .is_err()
        {
            // The restarted daemon discarded its old meter.
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub(super) fn setup(ctl: &Ctl, mig: bool) -> Setup {
    let mut setup = Setup::default();
    setup.params.constrain_devices = true;
    let pipes = ctl.path("pipes");
    fs::create_dir_all(pipes.join("1-3")).unwrap();
    let backend = if mig {
        Backend::Mig
    } else {
        Backend::Mps(Mps {
            uid: 1001,
            percent: 50,
            memory_mb: 4096,
            max_busy: 40,
            broker: ctl.path("broker").display().to_string(),
            pipes: pipes.display().to_string(),
        })
    };
    setup.params.gpu_pools.insert(
        "main".into(),
        Pool {
            nodes: std::collections::BTreeSet::from(["n1".to_owned()]),
            class: Workload::Eval,
            backend,
        },
    );
    setup
}

pub(super) fn job(node: &Node, mig: bool, script: &str) -> Job {
    let mut job = alices(node, script);
    let spec = job.spec();
    spec.res.gres = vec![GresReq {
        kind: "gpu".into(),
        model: None,
        count: 1,
        per: Per::Job,
    }];
    spec.res.set_extras(|e| {
        e.gpu_sharing = Some(Consent {
            class: Workload::Eval,
            uid: 1001,
        });
    });
    job.info.gres_names = vec!["gpu".into(), "mps".into()];
    let files = if mig {
        vec!["/dev/full", "/dev/random"]
    } else {
        vec!["/dev/nvidia0"]
    };
    job.info.peers[0].devices = files
        .into_iter()
        .map(|file| DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: Some(file.into()),
            units: if mig { 1 } else { 100 },
            shared_as: (!mig).then(|| "mps".to_owned()),
        })
        .collect();
    job.alloc()[0].devices = vec![DeviceAlloc {
        kind: GresIdx(0),
        device: 0,
        units: if mig { 1 } else { 50 },
    }];
    job.env.extend_from_slice(
        b"CUDA_MPS_PIPE_DIRECTORY=/fake\0CUDA_MPS_ACTIVE_THREAD_PERCENTAGE=100\0",
    );
    job
}

fn broker(
    path: PathBuf,
    admission: &'static str,
    stop: Option<bool>,
) -> std::thread::JoinHandle<usize> {
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(4);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("the shepherd never requested a lease: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut from = BufReader::new(stream);
        let mut requests = 0;
        let mut previous = String::new();
        loop {
            let mut request = String::new();
            if from.read_line(&mut request).unwrap() == 0 {
                break;
            }
            let fields: Vec<_> = request.split_ascii_whitespace().collect();
            assert_eq!(fields[0], "purr-mps-v1");
            assert_eq!(fields[1].len(), 32);
            assert_ne!(fields[1], previous);
            fields[1].clone_into(&mut previous);
            let answer = if requests == 0 {
                assert_eq!(fields[2], "open");
                assert_eq!(fields[5..11], ["1001", "1", "3", "50", "4096", "40"]);
                assert!(fields[11].parse::<u64>().unwrap() > 0);
                admission
            } else {
                assert_eq!(fields[2], "renew");
                if let Some(silent) = stop
                    && requests >= 2
                {
                    if silent {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    break;
                }
                "5 95 0 100 50 4096"
            };
            writeln!(from.get_mut(), "enforced {} {answer}", fields[1]).unwrap();
            requests += 1;
        }
        requests
    })
}

const FRESH: &str = "5 40 4096 50 50 4096";

fn a_real_shepherd_only_starts_after_headroom_and_continues_while_renewed() {
    if !emulated() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.start("n1", setup(&ctl, false));
    let watcher = broker(ctl.path("broker"), FRESH, None);
    let job = job(
        &node,
        false,
        "#!/bin/sh\necho $PURR_GPU_MODE $PURR_GPU_WORKLOAD ${CUDA_VISIBLE_DEVICES-unset} $CUDA_MPS_ACTIVE_THREAD_PERCENTAGE $CUDA_MPS_PIPE_DIRECTORY\nsleep 1.2\n",
    );
    let run = job.launch(&mut node);
    crate::fixture::line_of(&job.out());
    node.stop_daemon(true);
    assert_eq!(node.start_daemon().running, [run]);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    assert!(report.exit.success());
    assert_eq!(
        read(&job.out()),
        format!("mps eval unset 50 {}/1-3\n", ctl.path("pipes").display())
    );
    assert!(watcher.join().unwrap() >= 4);
}

fn lost_or_silent_broker_stops_a_running_attempt() {
    if !emulated() {
        return;
    }
    for silent in [false, true] {
        let ctl = Ctl::new();
        let mut node = ctl.start("n1", setup(&ctl, false));
        let watcher = broker(ctl.path("broker"), FRESH, Some(silent));
        let job = job(&node, false, "#!/bin/sh\necho begun\nsleep 5\necho leak\n");
        let started = Instant::now();
        let run = job.launch(&mut node);
        if silent {
            crate::fixture::line_of(&job.out());
            node.send(&purr_core::msg::CtlMsg::Freeze { run, on: true });
        }
        let report = node.report(run);
        assert_eq!(report.end, NodeEnd::BadNode, "{report:?}");
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(read(&job.out()), "begun\n");
        assert_eq!(watcher.join().unwrap(), 2);
    }
}

fn missing_consent_and_pressure_or_a_stale_broker_fail_closed() {
    if !emulated() {
        return;
    }
    for admission in [
        "",
        "1001 1 8192 0 50 4096",
        "10 41 8192 0 50 4096",
        "10 3 4095 0 50 4096",
        "10 0 4096 51 50 4096",
        "0 0 8192 0 90 4096",
        "0 0 8192 0 50 6000",
    ] {
        let ctl = Ctl::new();
        let mut node = ctl.start("n1", setup(&ctl, false));
        let gate = (!admission.is_empty()).then(|| broker(ctl.path("broker"), admission, None));
        let job = job(&node, false, "#!/bin/sh\necho leaked\n");
        let run = job.launch(&mut node);
        assert_eq!(node.report(run).end, NodeEnd::BadNode);
        assert!(!job.out().exists());
        if let Some(gate) = gate {
            assert_eq!(gate.join().unwrap(), 1);
        }
    }
    let ctl = Ctl::new();
    let mut node = ctl.start("n1", setup(&ctl, false));
    let mut job = job(&node, false, "#!/bin/sh\necho leaked\n");
    job.spec().res.set_extras(|e| e.gpu_sharing = None);
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert!(report.note.unwrap().contains("consent"));
    assert!(!job.out().exists());
    // Mislabeling a managed device as belonging to an ordinary partition
    // may not bypass the node's independent check.
    job.info.partition = "other".into();
    job.info.run.attempt += 1;
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert!(report.note.unwrap().contains("dedicated partition"));
    assert!(!job.out().exists());
}

fn discovered_mig_instances_are_required_and_other_instances_are_fenced() {
    if !emulated() {
        return;
    }
    let ctl = Ctl::new();
    let mut node = ctl.start("n1", setup(&ctl, true));
    let script = "#!/bin/sh\necho $PURR_GPU_MODE $CUDA_VISIBLE_DEVICES ${CUDA_MPS_PIPE_DIRECTORY-none}\nif head -c0 /dev/random >/dev/null 2>&1; then exit 9; fi\nhead -c0 /dev/full\n";
    let good = job(&node, true, script);
    let run = good.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    assert!(report.exit.success(), "{report:?}");
    assert_eq!(read(&good.out()), "mig MIG-test-1 none\n");
    let mut wrong = job(&node, true, script);
    wrong.info.peers[0].devices[0].file = Some("/dev/nvidia0".into());
    let run = wrong.launch(&mut node);
    assert_eq!(node.report(run).end, NodeEnd::BadNode);
    assert!(!wrong.out().exists());
}
