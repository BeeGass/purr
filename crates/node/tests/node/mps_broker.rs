//! Full production broker and real shepherds, with synthetic management
//! programs and a CPU stand-in for a character device in the isolated VM.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use purr_core::job::NodeEnd;
use rustix::process::{Pid, Signal, kill_process};

use crate::fixture::{Ctl, Node, job_id, line_of, read, wait_until};
use crate::gpu_mode::{emulated, job, setup};

tests!(
    two_real_leases_share_a_device_and_a_third_cannot_overbook,
    absent_freshness_and_provisioning_fail_closed,
    stopping_the_broker_fences_the_job_before_releasing_the_slot,
    a_silent_shepherd_loses_its_cgroup_at_expiry,
    a_changed_limit_or_failed_namespace_deletion_fences_the_device
);

fn children(parent: &Path) -> Vec<String> {
    fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// Re-execution under either test-only filename implements the tiny,
/// deterministic command fixture. Nothing here invokes a device utility.
pub fn fixture_command(args: &[String]) -> bool {
    let binary = std::env::current_exe().unwrap();
    let name = binary.file_name().unwrap();
    if name != "fixture-smi" && name != "fixture-control" {
        return false;
    }
    let base = binary.parent().unwrap();
    assert!(base.join("private-fixture").exists());
    let uuid = read(&base.join("uuid"));
    let fault = fs::read_to_string(base.join("fault")).unwrap_or_default();
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(base.join("actions"))
        .unwrap();
    writeln!(log, "{}", args.join(" ")).unwrap();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if name == "fixture-smi" {
        assert_eq!(&args[args.len() - 2..], ["-i", uuid.as_str()]);
        match args[..args.len() - 2] {
            ["-q", "-x"] => {
                if fault == "silent" {
                    std::thread::sleep(Duration::from_secs(2));
                }
                let busy = if fault == "busy" { 90 } else { 15 };
                let driver = if fault == "old" { 590 } else { 620 };
                println!(
                    "<driver_version>{driver}.1</driver_version><uuid>{uuid}</uuid><minor_number>3</minor_number><compute_mode>Exclusive_Process</compute_mode><mig_mode><current_mig>Disabled</current_mig></mig_mode><fb_memory_usage><total>16384 MiB</total><free>16000 MiB</free></fb_memory_usage><utilization><gpu_util>{busy} %</gpu_util></utilization>"
                );
            }
            [
                "memory-limits",
                "--set",
                "--namespace",
                cgroup,
                "--soft-limit",
                "0",
                "--hard-limit",
                "4096",
            ] => {
                let id = Path::new(cgroup).file_name().unwrap();
                fs::write(base.join("limits").join(id), "4096 MiB").unwrap();
            }
            ["memory-limits", "--get", "-n", cgroup] => {
                let id = Path::new(cgroup).file_name().unwrap();
                let hard = fs::read_to_string(base.join("limits").join(id))
                    .unwrap_or_else(|_| "max".into());
                let limit = if fault == "wrong-limit" && hard != "max" {
                    "8192 MiB"
                } else {
                    &hard
                };
                println!("namespace: {cgroup}\nsoft limit: 0 MiB\nhard limit: {limit}");
            }
            _ => panic!("unknown meter command"),
        }
        return true;
    }
    let pipes = std::env::var("CUDA_MPS_PIPE_DIRECTORY").unwrap();
    assert_eq!(std::env::var("CUDA_MPS_PROTOCOL_VERSION").unwrap(), "3");
    let ns = base.join("namespaces");
    let describe = |id: &str| {
        let path = ns.join(id);
        let Some(group) = fs::read_to_string(path.join("cgroup")).ok() else {
            return;
        };
        let slot = fs::read_to_string(path.join("slot")).unwrap_or_else(|_| "-".into());
        let limit = fs::read_to_string(path.join("limit")).unwrap_or_else(|_| "-".into());
        println!(
            "{id},service,Ready,{limit},50,0,{group},unbounded,{pipes}/service/{id},{uuid},{slot}"
        );
    };
    match args[..] {
        ["server", "list", "service", "--format=csv,noheader"] => {
            println!("service,1001,202,Ready,{pipes}/service,{uuid},-,unset");
        }
        [
            "device",
            "list",
            "--server=service",
            "--format=csv,noheader",
        ] => println!("0,service,pci,{uuid},model,64,8,-"),
        [
            "sm-partition",
            "list",
            "--server=service",
            "--all",
            "--format=csv,noheader",
        ] => {
            let shared = if fault == "shared" { "true" } else { "false" };
            for slot in ["left", "right"] {
                println!("service,{uuid},{slot},4,32,false,{shared},0,created,visible_{slot}");
            }
        }
        [
            "client",
            "list",
            "--server=service",
            "--format=csv,noheader",
        ] => {
            if fault == "foreign" {
                println!("1,service,0,default,unexpected");
            }
        }
        [
            "namespace",
            "list",
            "--server=service",
            "--format=csv,noheader",
        ] => {
            println!("default,service,Ready,-,100,0,-,-,{pipes}/service,-,-");
            for entry in children(&ns) {
                describe(&entry);
            }
        }
        [
            "namespace",
            "list",
            id,
            "--server=service",
            "--format=csv,noheader",
        ] => describe(id),
        ["namespace", "create", id, "--server=service", path] => {
            let group = path.strip_prefix("--cgroup=").unwrap();
            assert!(group.starts_with("/sys/fs/cgroup/") && group.contains("/job_"));
            fs::create_dir(ns.join(id)).unwrap();
            fs::write(ns.join(id).join("cgroup"), group).unwrap();
        }
        [
            "namespace",
            "set",
            id,
            "--server=service",
            "--pinned-memory-limit=4096M",
            "--active-thread-percentage=50",
        ] => {
            fs::write(ns.join(id).join("limit"), "4096M").unwrap();
        }
        ["namespace", "set", id, "--server=service", device, name] => {
            assert_eq!(device, format!("--device={uuid}"));
            let slot = name.strip_prefix("--sm-partition=").unwrap();
            assert!(matches!(slot, "left" | "right"));
            fs::write(ns.join(id).join("slot"), slot).unwrap();
        }
        ["namespace", "delete", id, "--server=service"] => {
            if fault == "retained" {
                std::process::exit(1);
            }
            fs::remove_dir_all(ns.join(id)).unwrap();
        }
        _ => panic!("unknown MPS command"),
    }
    true
}

struct Site {
    node: Node,
    broker: Child,
    base: PathBuf,
    socket: PathBuf,
    latch: PathBuf,
    _control: UnixListener,
    _ctl: Ctl,
}

impl Site {
    fn start(fault: &str) -> Self {
        let ctl = Ctl::new();
        let params = setup(&ctl, false);
        let control = UnixListener::bind(ctl.path("pipes/1-3/control")).unwrap();
        let node = ctl.start("n1", params);
        let pid = node.daemon.as_ref().unwrap().id();
        let text = read(&PathBuf::from(format!("/proc/{pid}/cgroup")));
        let group = Path::new("/sys/fs/cgroup").join(text.trim().strip_prefix("0::/").unwrap());
        assert!(group.ends_with("daemon"));
        let root = group.parent().unwrap();
        let base = ctl.path("driver");
        fs::create_dir_all(base.join("namespaces")).unwrap();
        fs::create_dir_all(base.join("limits")).unwrap();
        fs::write(base.join("private-fixture"), "").unwrap();
        fs::write(base.join("fault"), fault).unwrap();
        let uuid = format!("GPU-00000000-0000-0000-0000-{:012x}", job_id());
        fs::write(base.join("uuid"), &uuid).unwrap();
        let exe = std::env::current_exe().unwrap();
        for name in ["fixture-smi", "fixture-control"] {
            let file = base.join(name);
            fs::copy(&exe, &file).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let socket = ctl.path("broker");
        let latch = PathBuf::from(format!("/run/purr-mps-{uuid}.lease"));
        let mut broker = Command::new(&exe)
            .arg("mps-broker")
            .arg("--socket")
            .arg(&socket)
            .arg("--pipes")
            .arg(ctl.path("pipes"))
            .arg("--cgroups")
            .arg(root)
            .arg("--control")
            .arg(base.join("fixture-control"))
            .arg("--smi")
            .arg(base.join("fixture-smi"))
            .args([
                "--uid",
                "1001",
                "--memory-mib",
                "4096",
                "--max-busy",
                "40",
                "--percent",
                "50",
                "--card",
            ])
            .arg(format!("/dev/nvidia0,{uuid},service,left,right"))
            .spawn()
            .unwrap();
        wait_until("broker readiness or refusal", || {
            socket.exists() || broker.try_wait().unwrap().is_some()
        });
        Self {
            node,
            broker,
            base,
            socket,
            latch,
            _control: control,
            _ctl: ctl,
        }
    }

    fn ready() -> Self {
        let site = Self::start("");
        assert!(
            site.socket.exists() && site.latch.exists(),
            "no site broker"
        );
        site
    }

    fn finish(&mut self) -> bool {
        if self.broker.try_wait().unwrap().is_none() {
            let pid = Pid::from_child(&self.broker);
            let _ = kill_process(pid, Signal::TERM);
        }
        wait_until("site broker shutdown", || {
            self.broker.try_wait().unwrap().is_some()
        });
        self.broker.wait().unwrap().success()
    }

    fn active(&self) -> Vec<String> {
        children(&self.base.join("namespaces"))
    }

    fn wait_empty(&self) {
        wait_until("the namespace to be removed", || self.active().is_empty());
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        if self.broker.try_wait().ok().flatten().is_none() {
            let _ = self.broker.kill();
            let _ = self.broker.wait();
        }
    }
}

fn two_real_leases_share_a_device_and_a_third_cannot_overbook() {
    if !emulated() {
        return;
    }
    let mut site = Site::ready();
    let mut jobs = Vec::new();
    for _ in 0..2 {
        let job = job(&site.node, false, "#!/bin/sh\necho running\nsleep 2\n");
        let run = job.launch(&mut site.node);
        assert_eq!(line_of(&job.out()), "running");
        jobs.push(run);
    }
    let mut slots: Vec<_> = site
        .active()
        .iter()
        .map(|name| read(&site.base.join("namespaces").join(name).join("slot")))
        .collect();
    slots.sort();
    assert_eq!(slots, ["left", "right"]);
    assert_eq!(children(&site.base.join("limits")).len(), 2);
    let other = job(&site.node, false, "#!/bin/sh\necho leaked\n");
    let run = other.launch(&mut site.node);
    assert_eq!(site.node.report(run).end, NodeEnd::BadNode);
    assert!(!other.out().exists());
    for run in jobs {
        let report = site.node.report(run);
        assert!(report.exit.success(), "{report:?}");
    }
    site.wait_empty();
    assert!(site.finish());
    assert!(!site.latch.exists() && !site.socket.exists());
}

fn absent_freshness_and_provisioning_fail_closed() {
    if !emulated() {
        return;
    }
    for fault in ["old", "shared", "foreign"] {
        let mut site = Site::start(fault);
        assert!(!site.socket.exists() && !site.finish());
    }
    for fault in ["busy", "silent", "wrong-limit"] {
        let mut site = Site::ready();
        fs::write(site.base.join("fault"), fault).unwrap();
        let denied = job(&site.node, false, "#!/bin/sh\necho leaked\n");
        let run = denied.launch(&mut site.node);
        let report = site.node.report(run);
        assert_eq!(report.end, NodeEnd::BadNode, "{report:?}");
        assert!(!denied.out().exists());
        site.wait_empty();
        let clean = site.finish();
        assert_eq!(clean, fault != "wrong-limit", "{fault}");
        assert_eq!(site.latch.exists(), !clean);
    }
}

fn stopping_the_broker_fences_the_job_before_releasing_the_slot() {
    if !emulated() {
        return;
    }
    let mut site = Site::ready();
    let task = job(
        &site.node,
        false,
        "#!/bin/sh\necho up\nsleep 8\necho escaped\n",
    );
    let run = task.launch(&mut site.node);
    assert_eq!(line_of(&task.out()), "up");
    let started = Instant::now();
    assert!(site.finish());
    let report = site.node.report(run);
    assert!(!report.exit.success(), "{report:?}");
    assert_eq!(read(&task.out()), "up\n");
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(site.active(), Vec::<String>::new());
}

fn a_silent_shepherd_loses_its_cgroup_at_expiry() {
    if !emulated() {
        return;
    }
    let mut site = Site::ready();
    let task = job(
        &site.node,
        false,
        "#!/bin/sh\necho up\nsleep 8\necho escaped\n",
    );
    let run = task.launch(&mut site.node);
    assert_eq!(line_of(&task.out()), "up");
    let pid = Pid::from_raw(site.node.shepherd(run) as i32).unwrap();
    kill_process(pid, Signal::STOP).unwrap();
    let started = Instant::now();
    site.wait_empty();
    let elapsed = started.elapsed();
    let _ = kill_process(pid, Signal::CONT);
    let report = site.node.report(run);
    assert!(!report.exit.success(), "{report:?}");
    assert!(elapsed < Duration::from_secs(4));
    assert_eq!(read(&task.out()), "up\n");
    assert!(site.finish());
}

fn a_changed_limit_or_failed_namespace_deletion_fences_the_device() {
    if !emulated() {
        return;
    }
    for fault in ["wrong-limit", "retained", "foreign"] {
        let mut site = Site::ready();
        // Even a root process outside the shepherds group cannot open a lease.
        let mut unauth = std::os::unix::net::UnixStream::connect(&site.socket).unwrap();
        unauth
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut one = [0u8; 1];
        assert_eq!(std::io::Read::read(&mut unauth, &mut one).unwrap(), 0);
        let script = if fault == "retained" {
            "#!/bin/sh\necho up\nsleep 0.2\n"
        } else {
            "#!/bin/sh\necho up\nsleep 7\necho escaped\n"
        };
        let task = job(&site.node, false, script);
        let run = task.launch(&mut site.node);
        assert_eq!(line_of(&task.out()), "up");
        fs::write(site.base.join("fault"), fault).unwrap();
        let started = Instant::now();
        let report = site.node.report(run);
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(read(&task.out()), "up\n");
        if fault == "retained" {
            assert!(!site.finish());
            assert!(site.latch.exists());
            assert_eq!(site.active().len(), 1);
        } else {
            assert!(!report.exit.success(), "{report:?}");
            site.wait_empty();
            assert!(site.finish());
        }
    }
}
