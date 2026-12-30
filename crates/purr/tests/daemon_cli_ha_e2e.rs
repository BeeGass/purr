//! End-to-end HA failover integration test spawning real `purr ctld` primary and standby
//! processes and invoking unmodified `purr` CLI commands (`sbatch`, `squeue`) across `SIGKILL`.
//!
//! Note: `purr` builds a single multi-call binary (`CARGO_BIN_EXE_purr`); controller daemons are
//! launched via `purr ctld`.

#![cfg(target_os = "linux")]

use std::collections::BTreeSet;
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

const PURR: &str = env!("CARGO_BIN_EXE_purr");
const PATIENCE: Duration = Duration::from_secs(15);

fn free_port() -> Result<u16, Box<dyn std::error::Error>> {
    static USED: std::sync::Mutex<BTreeSet<u16>> = std::sync::Mutex::new(BTreeSet::new());
    let mut used = USED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let base = 12_000u32;
    let span = 20_000u32;
    let seed = std::process::id().wrapping_mul(263);
    for step in 0..span {
        let candidate = u16::try_from(base + ((seed.wrapping_add(step)) % span)).unwrap_or(16_000);
        if used.contains(&candidate) {
            continue;
        }
        if TcpListener::bind(("127.0.0.1", candidate)).is_ok() {
            used.insert(candidate);
            return Ok(candidate);
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    used.insert(port);
    Ok(port)
}

fn until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> Result<T, String> {
    let end = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = probe() {
            return Ok(found);
        }
        if Instant::now() >= end {
            return Err(format!("timed out waiting for {what}"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct HaCluster {
    dir: tempfile::TempDir,
    children: Vec<(String, Child)>,
}

impl HaCluster {
    fn new(conf_extra: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().display();
        let conf = format!(
            "ClusterName=ha\n\
             StateSaveLocation={root}/shared_state\n\
             SlurmdSpoolDir={root}/spool\n\
             ReturnToService=2\n\
             {conf_extra}\n\
             NodeName=n1 CPUs=4 RealMemory=4000\n\
             PartitionName=main Nodes=ALL Default=YES MaxTime=INFINITE State=UP\n"
        );
        fs::write(dir.path().join("slurm.conf"), conf)?;
        Ok(Self {
            dir,
            children: Vec::new(),
        })
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn spawn_ctld(
        &mut self,
        name: &str,
        run_dir: &Path,
        state_dir: &Path,
        extra_env: &[(&str, String)],
    ) -> Result<usize, Box<dyn std::error::Error>> {
        fs::create_dir_all(run_dir)?;
        let log_path = self.path(&format!("{name}.log"));
        let log = fs::File::options()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let mut cmd = Command::new(PURR);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.path())
            .env("PURR_RUN_DIR", run_dir)
            .current_dir(self.dir.path())
            .arg("ctld")
            .arg("--config")
            .arg(self.path("slurm.conf"))
            .arg("--name")
            .arg(name)
            .arg("--run-dir")
            .arg(run_dir)
            .arg("--state-dir")
            .arg(state_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let child = cmd.spawn()?;
        self.children.push((name.to_owned(), child));
        Ok(self.children.len() - 1)
    }

    fn log_text(&self, name: &str) -> String {
        fs::read_to_string(self.path(&format!("{name}.log"))).unwrap_or_default()
    }

    fn wait_for_socket(&mut self, idx: usize, run_dir: &Path) -> Result<(), String> {
        let sock = run_dir.join("ctl.sock");
        let name = self.children[idx].0.clone();
        let child_log_path = self.path(&format!("{name}.log"));
        let end = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.children[idx].1.try_wait().map_err(|e| e.to_string())? {
                let log = fs::read_to_string(&child_log_path).unwrap_or_default();
                return Err(format!("{name} exited early with {status}: {log}"));
            }
            if UnixStream::connect(&sock).is_ok() {
                return Ok(());
            }
            if Instant::now() >= end {
                let log = fs::read_to_string(&child_log_path).unwrap_or_default();
                return Err(format!("timed out waiting for {}: {log}", sock.display()));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_state(&mut self, idx: usize, run_dir: &Path, expected: &str) -> Result<(), String> {
        let marker = run_dir.join("ha.state");
        let name = self.children[idx].0.clone();
        let child_log_path = self.path(&format!("{name}.log"));
        let end = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.children[idx].1.try_wait().map_err(|e| e.to_string())? {
                let log = fs::read_to_string(&child_log_path).unwrap_or_default();
                return Err(format!("{name} exited early with {status}: {log}"));
            }
            if fs::read_to_string(&marker).ok().as_deref() == Some(expected) {
                return Ok(());
            }
            if Instant::now() >= end {
                let log = fs::read_to_string(&child_log_path).unwrap_or_default();
                return Err(format!(
                    "timed out waiting for {name} ha.state={expected}: {log}"
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn sigkill_and_reap(&mut self, idx: usize) -> Result<(), Box<dyn std::error::Error>> {
        let pid = Pid::from_child(&self.children[idx].1);
        kill_process(pid, Signal::KILL)?;
        let _status = self.children[idx].1.wait()?;
        Ok(())
    }

    fn run_cli(
        &self,
        primary_run: &Path,
        standby_run: &Path,
        subcmd: &str,
        args: &[&str],
    ) -> Result<Output, Box<dyn std::error::Error>> {
        let ha_dirs = format!("{},{}", primary_run.display(), standby_run.display());
        let output = Command::new(PURR)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.path())
            .env("PURR_RUN_DIR", primary_run)
            .env("PURR_HA_RUN_DIRS", ha_dirs)
            .current_dir(self.dir.path())
            .arg(subcmd)
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        Ok(output)
    }

    fn submit_held(
        &self,
        primary_run: &Path,
        standby_run: &Path,
        job_name: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let out = self.run_cli(
            primary_run,
            standby_run,
            "sbatch",
            &[
                "--hold",
                &format!("--job-name={job_name}"),
                "--wrap=sleep 30",
            ],
        )?;
        if !out.status.success() {
            return Err(format!(
                "sbatch failed ({}): {}\nctl1:\n{}\nctl2:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr),
                self.log_text("ctl1"),
                self.log_text("ctl2"),
            )
            .into());
        }
        let stdout = String::from_utf8(out.stdout)?;
        let job_id = stdout
            .split_whitespace()
            .last()
            .ok_or("sbatch printed empty job id")?
            .to_owned();
        Ok(job_id)
    }

    fn queue_ids(
        &self,
        primary_run: &Path,
        standby_run: &Path,
    ) -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
        let out = self.run_cli(primary_run, standby_run, "squeue", &["-h", "-o", "%i"])?;
        if !out.status.success() {
            return Err(format!(
                "squeue failed ({}): {}\nctl1:\n{}\nctl2:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr),
                self.log_text("ctl1"),
                self.log_text("ctl2"),
            )
            .into());
        }
        let ids = String::from_utf8(out.stdout)?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        Ok(ids)
    }
}

impl Drop for HaCluster {
    fn drop(&mut self) {
        for (_, child) in &mut self.children {
            let _ = kill_process(Pid::from_child(child), Signal::TERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        for (_, child) in &mut self.children {
            while child.try_wait().ok().flatten().is_none() {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[test]
fn daemon_shared_state_sigkill_standby_promotes_with_transparent_cli_failover()
-> Result<(), Box<dyn std::error::Error>> {
    let p1 = free_port()?;
    let p2 = free_port()?;
    let extra = format!(
        "SlurmctldHost=ctl1(127.0.0.1:{p1})\n\
         SlurmctldHost=ctl2(127.0.0.1:{p2})\n\
         SlurmctldParameters=ha_lease_ms=1000,ha_heartbeat_ms=100"
    );
    let mut cluster = HaCluster::new(&extra)?;
    let shared_state = cluster.path("shared_state");
    let ctl1_run = cluster.path("ctl1/run");
    let ctl2_run = cluster.path("ctl2/run");

    let ctl1 = cluster.spawn_ctld(
        "ctl1",
        &ctl1_run,
        &shared_state,
        &[("PURR_HA_ROLE", "primary".to_owned())],
    )?;
    cluster.wait_for_socket(ctl1, &ctl1_run)?;
    cluster.wait_for_state(ctl1, &ctl1_run, "primary")?;

    let ctl2 = cluster.spawn_ctld(
        "ctl2",
        &ctl2_run,
        &shared_state,
        &[
            ("PURR_HA_ROLE", "standby".to_owned()),
            (
                "PURR_HA_STANDBY_PRIMARY_SOCKET",
                ctl1_run.join("ctl.sock").display().to_string(),
            ),
            ("PURR_HA_FAILOVER_GRACE_MS", "200".to_owned()),
        ],
    )?;
    cluster.wait_for_state(ctl2, &ctl2_run, "standby")?;
    assert!(
        !ctl2_run.join("ctl.sock").exists(),
        "standby must not bind ctl.sock while primary is alive"
    );

    let mut expected_ids = BTreeSet::new();
    for i in 0..5 {
        let id = cluster.submit_held(&ctl1_run, &ctl2_run, &format!("pre-{i}"))?;
        expected_ids.insert(id);
    }
    assert_eq!(cluster.queue_ids(&ctl1_run, &ctl2_run)?, expected_ids);

    // Kill primary abruptly; CLI still points at PURR_RUN_DIR=ctl1/run + PURR_HA_RUN_DIRS.
    cluster.sigkill_and_reap(ctl1)?;

    // Transparent CLI failover waits for standby promotion and returns all 5 pre-failover jobs.
    let survived_ids = cluster.queue_ids(&ctl1_run, &ctl2_run)?;
    assert_eq!(survived_ids, expected_ids);
    assert_eq!(
        fs::read_to_string(ctl2_run.join("ha.state"))
            .ok()
            .as_deref(),
        Some("primary")
    );
    assert!(ctl2_run.join("ctl.sock").exists());

    // Submit a post-failover job through unmodified CLI flags/env.
    let post_id = cluster.submit_held(&ctl1_run, &ctl2_run, "post-failover")?;
    assert!(!expected_ids.contains(&post_id));
    expected_ids.insert(post_id);
    assert_eq!(cluster.queue_ids(&ctl1_run, &ctl2_run)?, expected_ids);
    Ok(())
}

#[test]
fn daemon_replicated_separate_state_dirs_via_ha_bridge_failover()
-> Result<(), Box<dyn std::error::Error>> {
    let ha1 = free_port()?;
    let ha2 = free_port()?;
    let extra = format!(
        "SlurmctldHost=ctl1(127.0.0.1:{ha1})\n\
         SlurmctldHost=ctl2(127.0.0.1:{ha2})\n\
         SlurmctldParameters=ha_lease_ms=5000,ha_heartbeat_ms=100"
    );
    let mut cluster = HaCluster::new(&extra)?;
    let key_file = cluster.path("ha.key");
    fs::write(
        &key_file,
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    )?;
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600))?;

    let ctl1_run = cluster.path("ctl1/run");
    let ctl2_run = cluster.path("ctl2/run");
    let ctl1_state = cluster.path("ctl1/state");
    let ctl2_state = cluster.path("ctl2/state");

    let ctl1 = cluster.spawn_ctld(
        "ctl1",
        &ctl1_run,
        &ctl1_state,
        &[
            ("PURR_HA_ROLE", "primary".to_owned()),
            ("PURR_HA_BIND_ADDR", format!("127.0.0.1:{ha1}")),
            ("PURR_HA_PEERS", format!("ctl2=127.0.0.1:{ha2}")),
            ("PURR_HA_KEY_FILE", key_file.display().to_string()),
            ("PURR_HA_WAL_SYNC_MS", "20".to_owned()),
        ],
    )?;
    cluster.wait_for_socket(ctl1, &ctl1_run)?;

    let ctl2 = cluster.spawn_ctld(
        "ctl2",
        &ctl2_run,
        &ctl2_state,
        &[
            ("PURR_HA_ROLE", "standby".to_owned()),
            ("PURR_HA_BIND_ADDR", format!("127.0.0.1:{ha2}")),
            ("PURR_HA_PEERS", format!("ctl1=127.0.0.1:{ha1}")),
            ("PURR_HA_KEY_FILE", key_file.display().to_string()),
            (
                "PURR_HA_STANDBY_PRIMARY_SOCKET",
                ctl1_run.join("ctl.sock").display().to_string(),
            ),
            ("PURR_HA_FAILOVER_GRACE_MS", "200".to_owned()),
        ],
    )?;
    cluster.wait_for_state(ctl2, &ctl2_run, "standby")?;

    let mut expected_ids = BTreeSet::new();
    for i in 0..3 {
        let id = cluster.submit_held(&ctl1_run, &ctl2_run, &format!("rep-pre-{i}"))?;
        expected_ids.insert(id);
    }

    // Confirm authenticated PHAR/PHSF replication flushed key + WAL bytes to standby state_dir.
    until("replicated standby key and WAL to match primary", || {
        let k1 = fs::read(ctl1_state.join("key")).ok()?;
        let k2 = fs::read(ctl2_state.join("key")).ok()?;
        let w1 = fs::read(ctl1_state.join("wal-000000000001.log")).ok()?;
        let w2 = fs::read(ctl2_state.join("wal-000000000001.log")).ok()?;
        (k1 == k2 && w1 == w2).then_some(())
    })?;

    cluster.sigkill_and_reap(ctl1)?;

    // Standby promotes from its replicated state_dir with 0 lost jobs.
    let survived_ids = cluster.queue_ids(&ctl1_run, &ctl2_run)?;
    assert_eq!(survived_ids, expected_ids);
    assert_eq!(
        fs::read_to_string(ctl2_run.join("ha.state"))
            .ok()
            .as_deref(),
        Some("primary")
    );

    let post_id = cluster.submit_held(&ctl1_run, &ctl2_run, "rep-post")?;
    assert!(!expected_ids.contains(&post_id));
    expected_ids.insert(post_id);
    assert_eq!(cluster.queue_ids(&ctl1_run, &ctl2_run)?, expected_ids);
    Ok(())
}
