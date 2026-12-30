//! Integration tests for whole-device GPU clearance durability, enrollment
//! anchoring, symlink/FIFO rejection, and multi-card interruption recovery.
//! Full daemon+shepherd tests run as root in the test VM; fail-closed spool
//! checks also run unprivileged.

use std::fs::{self, File};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use purr_core::cluster::DeviceConfig;
use purr_core::gpu_scrub::Policy;
use purr_core::ids::GresIdx;
use purr_core::job::{DeviceAlloc, EndCause, NodeEnd};
use purr_core::msg::{CtlMsg, NodeMsg};
use purr_net::poll::Waker;
use sha2::{Digest, Sha256};

use crate::fixture::{Ctl, Job, Node, Setup, line_of, read, wait_until};
use crate::root::{alices, root_with_users};

const ANCHOR: &str = "user.purr.gpu-scrub-enrolled-v1";
const BINDING: &str = "gpu-scrub-binding-v1";
const INTENT: &str = "gpu-scrub-intent-v1";
const RECEIPT: &str = "gpu-scrub-receipt-v1";
const EPOCH: &str = "epoch";

fn scrub_controller() -> Ctl {
    // Root's clearance checks reject writable ancestors such as /tmp.
    // /run also lets the unprivileged job traverse its fixture directory.
    Ctl::in_dir(Path::new("/run"))
}

tests!(
    symlink_and_fifo_scrub_records_fail_daemon_startup,
    orphan_intent_or_receipt_without_binding_fails_daemon_startup,
    deleted_all_three_scrub_files_with_epoch_xattr_intact_fails_daemon_startup,
    end_to_end_multi_card_scrub_writes_verified_receipt_and_blocks_deleted_state,
    enter_erase_and_verify_failures_never_start_the_task,
    multi_card_partial_erase_on_leave_quarantines_and_recovers,
    binding_without_intent_and_receipt_before_intent_removal_recover_safely,
);

fn try_start_daemon(dir: &Path, spool: &Path) -> std::io::Result<()> {
    let stop = Waker::new()?;
    let options = purr_node::NodeOptions {
        name: "n1".into(),
        controller: dir.join("absent.sock"),
        run_dir: dir.join("run"),
        spool_dir: spool.to_owned(),
        link: None,
        ready: None,
    };
    purr_node::run(options, stop)
}

fn seed_epoch(spool: &Path) -> [u8; 16] {
    fs::create_dir_all(spool).unwrap();
    fs::set_permissions(spool, fs::Permissions::from_mode(0o700)).unwrap();
    let epoch = [0x42_u8; 16];
    let path = spool.join(EPOCH);
    fs::write(&path, epoch).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    epoch
}

fn symlink_and_fifo_scrub_records_fail_daemon_startup() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::write(&outside, b"decoy").unwrap();
    for name in [BINDING, INTENT, RECEIPT, EPOCH] {
        // Symlink case
        let sym_dir = dir.path().join(format!("sym-{name}"));
        let sym_spool = sym_dir.join("spool");
        seed_epoch(&sym_spool);
        let target = sym_spool.join(name);
        if target.exists() {
            fs::remove_file(&target).unwrap();
        }
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        assert!(
            try_start_daemon(&sym_dir, &sym_spool).is_err(),
            "symlink {name} must fail startup"
        );

        // FIFO case
        let fifo_dir = dir.path().join(format!("fifo-{name}"));
        let fifo_spool = fifo_dir.join("spool");
        seed_epoch(&fifo_spool);
        let target = fifo_spool.join(name);
        if target.exists() {
            fs::remove_file(&target).unwrap();
        }
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &target,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        assert!(
            try_start_daemon(&fifo_dir, &fifo_spool).is_err(),
            "fifo {name} must fail startup"
        );
    }
}

fn orphan_intent_or_receipt_without_binding_fails_daemon_startup() {
    for name in [INTENT, RECEIPT] {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("spool");
        seed_epoch(&spool);
        let path = spool.join(name);
        fs::write(&path, b"orphan").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            try_start_daemon(dir.path(), &spool).is_err(),
            "orphan {name} without binding must fail startup"
        );
    }
}

fn deleted_all_three_scrub_files_with_epoch_xattr_intact_fails_daemon_startup() {
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("spool");
    let epoch = seed_epoch(&spool);
    let identity = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(spool.join(EPOCH))
        .unwrap();
    match rustix::fs::fsetxattr(&identity, ANCHOR, &epoch, rustix::fs::XattrFlags::CREATE) {
        Ok(()) => {}
        Err(rustix::io::Errno::OPNOTSUPP) => {
            println!("skipped: filesystem does not support user xattrs");
            return;
        }
        Err(e) => panic!("failed to set enrollment xattr: {e}"),
    }
    assert!(!spool.join(BINDING).exists());
    assert!(!spool.join(INTENT).exists());
    assert!(!spool.join(RECEIPT).exists());
    let err = try_start_daemon(dir.path(), &spool).unwrap_err();
    assert!(
        err.to_string().contains("missing GPU enrollment record"),
        "{err}"
    );
}

struct DevGuard(Vec<PathBuf>);

impl Drop for DevGuard {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

const ERASE_SCRIPT: &str = r#"#!/bin/sh
set -eu
phase="$2"
dev="${10}"
state=$(dirname "$0")
printf '%s\n' "$*" >> "$state/trace"
if [ -f "$state/fail-erase-$phase" ]; then exit 11; fi
if [ "$dev" = "$state_second" ] && [ -f "$state/fail-second-$phase" ]; then exit 12; fi
printf '%s\n' "$*"
"#;

const VERIFY_SCRIPT: &str = r#"#!/bin/sh
set -eu
action="$1"
phase="$2"
dev="${10}"
state=$(dirname "$0")
printf '%s\n' "$*" >> "$state/trace"
if [ "$action" = identify ]; then
    case "$dev" in
      *scrub0) uuid=GPU-0 ;;
      *scrub1) uuid=GPU-1 ;;
      *) uuid=GPU-X ;;
    esac
    printf '%s %s 4096 whole 0 0\n' "$*" "$uuid"
    exit 0
fi
if [ -f "$state/dirty-$phase" ]; then
    printf '%s 4096 1 0 0\n' "$*"
    exit 0
fi
printf '%s 4096 0 0 0\n' "$*"
"#;

fn hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_str()
        .unwrap()
        .to_owned()
}

fn setup_scrub_node(ctl: &Ctl, cards: usize) -> (Node, DevGuard, Vec<PathBuf>, [u8; 32], [u8; 32]) {
    let prefix = ctl.dir.path().file_name().unwrap().to_str().unwrap();
    let mut devs = DevGuard(Vec::new());
    for i in 0..cards {
        let path = PathBuf::from(format!("/dev/{prefix}-scrub{i}"));
        let mode = rustix::fs::Mode::from_raw_mode(0o666);
        let dev = rustix::fs::makedev(195, i as u32);
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &path,
            rustix::fs::FileType::CharacterDevice,
            mode,
            dev,
        )
        .unwrap();
        devs.0.push(path.clone());
        fs::set_permissions(path, fs::Permissions::from_mode(0o666)).unwrap();
    }
    let files = devs.0.clone();
    let second = files
        .get(1)
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let erase_body = ERASE_SCRIPT.replace("$state_second", &second);
    let erase = ctl.path("erase");
    let verify = ctl.path("verify");
    fs::write(&erase, erase_body.as_bytes()).unwrap();
    fs::write(&verify, VERIFY_SCRIPT.as_bytes()).unwrap();
    fs::set_permissions(&erase, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&verify, fs::Permissions::from_mode(0o700)).unwrap();
    let prog_sha: [u8; 32] = Sha256::digest(erase_body.as_bytes()).into();
    let verify_sha: [u8; 32] = Sha256::digest(VERIFY_SCRIPT.as_bytes()).into();

    let mut setup = Setup::default();
    setup.params.constrain_devices = true;
    setup.params.gpu_scrub.insert(
        "n1".into(),
        Policy {
            partition: "main".into(),
            host: hostname(),
            files: files.iter().map(|p| p.display().to_string()).collect(),
            program: erase.display().to_string(),
            verify: verify.display().to_string(),
            seconds: 5,
        },
    );
    let node = ctl.start("n1", setup);
    (node, devs, files, prog_sha, verify_sha)
}

fn gpu_job(node: &Node, files: &[PathBuf], script: &str) -> Job {
    let mut job = alices(node, script);
    job.info.gres_names = vec!["gpu".into()];
    job.info.peers[0].devices = files
        .iter()
        .map(|f| DeviceConfig {
            kind: "gpu".into(),
            model: None,
            file: Some(f.display().to_string()),
            units: 1,
            shared_as: None,
        })
        .collect();
    job.alloc()[0].devices = (0..files.len())
        .map(|i| DeviceAlloc {
            kind: GresIdx(0),
            device: i as u16,
            units: 1,
        })
        .collect();
    job
}

fn end_to_end_multi_card_scrub_writes_verified_receipt_and_blocks_deleted_state() {
    if !root_with_users() {
        return;
    }
    let ctl = scrub_controller();
    let (mut node, _devs, files, prog_sha, verify_sha) = setup_scrub_node(&ctl, 2);
    let job = gpu_job(&node, &files, "#!/bin/sh\necho ok\n");
    let run = job.launch(&mut node);
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::Ended, "{report:?}");
    assert_eq!(read(&job.out()), "ok\n");

    let spool = node.dir.join("spool");
    assert!(!spool.join(INTENT).exists());
    let receipt = fs::read(spool.join(RECEIPT)).unwrap();
    assert!(
        receipt
            .windows(b"site_program_verified".len())
            .any(|w| w == b"site_program_verified")
    );
    assert!(receipt.windows(32).any(|w| w == prog_sha));
    assert!(receipt.windows(32).any(|w| w == verify_sha));

    let mut marker = [0_u8; 16];
    assert_eq!(
        rustix::fs::lgetxattr(spool.join(EPOCH), ANCHOR, &mut marker[..]).unwrap(),
        16
    );
    assert_eq!(
        marker.as_slice(),
        fs::read(spool.join(EPOCH)).unwrap().as_slice()
    );

    node.stop_daemon(true);
    for name in [BINDING, RECEIPT] {
        fs::remove_file(spool.join(name)).unwrap();
    }
    let err = try_start_daemon(&node.dir, &spool).unwrap_err();
    assert!(
        err.to_string().contains("missing GPU enrollment record"),
        "{err}"
    );
}

fn enter_erase_and_verify_failures_never_start_the_task() {
    if !root_with_users() {
        return;
    }
    for fault in ["fail-erase-enter", "dirty-enter"] {
        let ctl = scrub_controller();
        let (mut node, _devs, files, _, _) = setup_scrub_node(&ctl, 1);
        fs::write(ctl.path(fault), b"").unwrap();
        let job = gpu_job(&node, &files, "#!/bin/sh\ntouch started\n");
        let run = job.launch(&mut node);
        let report = node.report(run);
        assert_eq!(report.end, NodeEnd::BadNode, "{fault}: {report:?}");
        assert!(!job.work().join("started").exists(), "{fault}");
        assert!(node.dir.join("spool").join(INTENT).exists(), "{fault}");
    }
}

fn multi_card_partial_erase_on_leave_quarantines_and_recovers() {
    if !root_with_users() {
        return;
    }
    let ctl = scrub_controller();
    let (mut node, _devs, files, _, _) = setup_scrub_node(&ctl, 2);
    fs::write(ctl.path("fail-second-leave"), b"").unwrap();
    let job = gpu_job(&node, &files, "#!/bin/sh\necho ran\n");
    let run = job.launch(&mut node);
    assert!(matches!(node.next(), NodeMsg::Unfit(_)));
    let report = node.report(run);
    assert_eq!(report.end, NodeEnd::CleanupFailed, "{report:?}");
    let trace = read(&ctl.path("trace"));
    assert!(
        trace.contains("erase leave") && trace.contains("scrub0"),
        "{trace}"
    );
    let spool = node.dir.join("spool");
    assert!(spool.join(INTENT).exists());

    // Subsequent job stays blocked while quarantined.
    let next = gpu_job(&node, &files, "#!/bin/sh\ntouch escaped\n");
    let second = next.launch(&mut node);
    assert_eq!(node.report(second).end, NodeEnd::BadNode);
    assert!(!next.work().join("escaped").exists());

    node.stop_daemon(false);
    fs::remove_file(ctl.path("fail-second-leave")).unwrap();
    node.start_daemon();
    wait_until("intent cleared after recovery", || {
        !spool.join(INTENT).exists()
    });
    assert!(spool.join(RECEIPT).exists());
}

fn binding_without_intent_and_receipt_before_intent_removal_recover_safely() {
    if !root_with_users() {
        return;
    }
    let ctl = scrub_controller();
    let (mut node, _devs, files, _, _) = setup_scrub_node(&ctl, 1);
    let first = gpu_job(
        &node,
        &files,
        "#!/bin/sh\necho ready > ready\nexec sleep 60\n",
    );
    first.launch(&mut node);
    assert_eq!(line_of(&first.work().join("ready")), "ready");
    let spool = node.dir.join("spool");
    assert!(spool.join(BINDING).exists());
    assert!(spool.join(INTENT).exists());
    let saved_intent = fs::read(spool.join(INTENT)).unwrap();
    node.send(&CtlMsg::End {
        run: first.run(),
        cause: EndCause::Cancelled(0),
    });
    assert_eq!(node.report(first.run()).end, NodeEnd::Ended);
    assert!(!spool.join(INTENT).exists());
    assert!(spool.join(RECEIPT).exists());

    // Simulate a crash after persisting RECEIPT and before removing INTENT:
    // both files sit on disk when the daemon restarts, and recovery replays
    // clearance, writes a fresh receipt, and removes INTENT.
    node.stop_daemon(true);
    fs::write(spool.join(INTENT), saved_intent).unwrap();
    fs::set_permissions(spool.join(INTENT), fs::Permissions::from_mode(0o600)).unwrap();
    node.start_daemon();
    wait_until("stale intent removed after recovery", || {
        !spool.join(INTENT).exists()
    });
    assert!(spool.join(RECEIPT).exists());
    assert!(spool.join(BINDING).exists());
}
