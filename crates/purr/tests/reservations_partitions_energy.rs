//! End-to-end verification for T17.5.4:
//! - Deterministic RAPL package energy accounting (`PURR_RAPL_SYSFS` -> `sacct -o ConsumedEnergy,ConsumedEnergyRaw`)
//! - Sub-node `CoreCnt` reservations, `Accounts` enforcement, and `--reservation=a,b` comma-list fallback
//! - Live `scontrol update PartitionName=...` persistence across `ctld` WAL restart
//! - `PriorityWeightTRES=CPU=1000,license/eda=4000` license weights reflected in `sprio`

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

const PURR: &str = env!("CARGO_BIN_EXE_purr");
const PATIENCE: Duration = Duration::from_secs(30);

fn hostname() -> String {
    let uname = rustix::system::uname();
    let full = uname.nodename().to_string_lossy().into_owned();
    full.split('.').next().unwrap_or_default().to_owned()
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
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct TestSite {
    dir: tempfile::TempDir,
    host: String,
    daemons: Vec<(String, Child)>,
}

impl TestSite {
    fn new(extra_conf: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let host = hostname();
        let root = dir.path().display();
        let conf = format!(
            "ClusterName=e2e\n\
             SlurmctldHost={host}\n\
             StateSaveLocation={root}/a/state\n\
             SlurmdSpoolDir={root}/a/spool\n\
             ReturnToService=2\n\
             JobAcctGatherFrequency=1\n\
             {extra_conf}\n\
             NodeName={host} CPUs=4 RealMemory=4000\n\
             PartitionName=main Nodes=ALL Default=YES MaxTime=INFINITE State=UP\n"
        );
        fs::write(dir.path().join("slurm.conf"), conf)?;
        Ok(Self {
            dir,
            host,
            daemons: Vec::new(),
        })
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn start_daemon(
        &mut self,
        role: &str,
        extra_env: &[(&str, String)],
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let base = self.path("a");
        fs::create_dir_all(&base)?;
        let run_dir = base.join("run");
        let log_path = base.join(format!("{role}.log"));
        let log = fs::File::options()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let mut cmd = Command::new(PURR);
        cmd.env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", run_dir.join("bin").display()),
            )
            .env("HOME", self.dir.path())
            .env("PURR_RUN_DIR", &run_dir)
            .current_dir(self.dir.path())
            .arg(role)
            .arg("--config")
            .arg(self.path("slurm.conf"))
            .arg("--run-dir")
            .arg(&run_dir)
            .arg("--state-dir")
            .arg(base.join("state"))
            .arg("--spool-dir")
            .arg(base.join("spool"))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let child = cmd.spawn()?;
        let idx = self.daemons.len();
        self.daemons.push((role.to_owned(), child));
        let sock_name = if role == "noded" {
            "node.sock"
        } else {
            "ctl.sock"
        };
        let sock = run_dir.join(sock_name);
        let end = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.daemons[idx].1.try_wait()? {
                let log_text = fs::read_to_string(&log_path).unwrap_or_default();
                return Err(format!("{role} exited early ({status}): {log_text}").into());
            }
            if UnixStream::connect(&sock).is_ok() {
                return Ok(idx);
            }
            if Instant::now() >= end {
                let log_text = fs::read_to_string(&log_path).unwrap_or_default();
                return Err(format!("timed out waiting for {role}: {log_text}").into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop_daemon(&mut self, idx: usize) -> Result<(), Box<dyn std::error::Error>> {
        let pid = Pid::from_child(&self.daemons[idx].1);
        kill_process(pid, Signal::TERM)?;
        let end = Instant::now() + PATIENCE;
        loop {
            if self.daemons[idx].1.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() >= end {
                let _ = self.daemons[idx].1.kill();
                let _ = self.daemons[idx].1.wait();
                return Err(format!("timed out stopping {}", self.daemons[idx].0).into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn run_cli(&self, name: &str, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
        let run_dir = self.path("a/run");
        let link = run_dir.join("bin").join(name);
        let mut cmd = if link.exists() {
            Command::new(&link)
        } else {
            let mut c = Command::new(PURR);
            c.arg(name);
            c
        };
        let out = cmd
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", run_dir.join("bin").display()),
            )
            .env("HOME", self.dir.path())
            .env("PURR_RUN_DIR", &run_dir)
            .current_dir(self.dir.path())
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        Ok(out)
    }

    fn text(&self, name: &str, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
        let out = self.run_cli(name, args)?;
        if !out.status.success() {
            return Err(format!(
                "{name} {args:?} failed ({}): {}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout),
            )
            .into());
        }
        Ok(String::from_utf8(out.stdout)?)
    }

    fn submit(&self, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
        let out = self.text("sbatch", args)?;
        out.split_whitespace()
            .last()
            .map(str::to_owned)
            .ok_or_else(|| format!("empty sbatch output: {out}").into())
    }

    fn wait_state(&self, job_id: &str, want: &str) -> Result<String, String> {
        until(&format!("job {job_id} to reach {want}"), || {
            let out = self
                .run_cli("squeue", &["-h", "-j", job_id, "-o", "%T|%R"])
                .ok()?;
            let line = String::from_utf8(out.stdout).ok()?;
            let trimmed = line.trim();
            (!trimmed.is_empty() && trimmed.starts_with(want)).then(|| trimmed.to_owned())
        })
    }

    fn wait_done(&self, job_id: &str) -> Result<(), String> {
        until(&format!("job {job_id} to finish"), || {
            let out = self
                .run_cli("squeue", &["-h", "-j", job_id, "-o", "%T"])
                .ok()?;
            out.stdout.is_empty().then_some(())
        })
    }

    fn wait_node_idle(&self) -> Result<(), String> {
        until("node to register idle", || {
            let out = self.run_cli("sinfo", &["-h", "-o", "%T"]).ok()?;
            let text = String::from_utf8(out.stdout).ok()?;
            text.trim().starts_with("idle").then_some(())
        })
    }
}

impl Drop for TestSite {
    fn drop(&mut self) {
        if self.path("a/run/bin/scancel").exists() {
            let _ = self.run_cli(
                "scancel",
                &["--user", &rustix::process::getuid().to_string()],
            );
        }
        for (_, child) in &mut self.daemons {
            let _ = kill_process(Pid::from_child(child), Signal::TERM);
        }
        let end = Instant::now() + Duration::from_secs(5);
        for (_, child) in &mut self.daemons {
            while child.try_wait().ok().flatten().is_none() {
                if Instant::now() >= end {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn setup_fake_rapl(dir: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let pkg = dir.join("intel-rapl:0");
    fs::create_dir_all(&pkg)?;
    fs::write(pkg.join("name"), "package-0\n")?;
    fs::write(pkg.join("energy_uj"), "1000000\n")?;
    fs::write(pkg.join("max_energy_range_uj"), "262143328850\n")?;
    Ok(pkg.join("energy_uj"))
}

fn parse_tres_value(tres: &str, key: &str) -> Option<i64> {
    let prefix = format!("{key}=");
    tres.split(',')
        .find_map(|part| part.trim().strip_prefix(&prefix)?.parse::<i64>().ok())
}

#[test]
fn reservations_partitions_tres_licenses_and_rapl_energy_e2e()
-> Result<(), Box<dyn std::error::Error>> {
    let extra = "Licenses=eda:4\nPriorityWeightTRES=CPU=1000,license/eda=4000";
    let mut site = TestSite::new(extra)?;
    let fake_rapl_dir = site.path("fake_rapl");
    let energy_file = setup_fake_rapl(&fake_rapl_dir)?;

    let ctld = site.start_daemon("ctld", &[])?;
    let _noded = site.start_daemon(
        "noded",
        &[("PURR_RAPL_SYSFS", fake_rapl_dir.display().to_string())],
    )?;
    site.wait_node_idle()?;

    // 1. Deterministic RAPL energy accounting via PURR_RAPL_SYSFS.
    let rapl_wrap = format!("printf '51000000\\n' > {}", energy_file.display());
    let rapl_job = site.submit(&[
        "--exclusive",
        "-t",
        "00:02:00",
        &format!("--wrap={rapl_wrap}"),
    ])?;
    site.wait_done(&rapl_job)?;

    let energy_raw = until("sacct ConsumedEnergyRaw >= 50", || {
        let out = site
            .run_cli(
                "sacct",
                &["-XnP", "-j", &rapl_job, "-o", "ConsumedEnergyRaw"],
            )
            .ok()?;
        let raw = String::from_utf8(out.stdout).ok()?;
        let trimmed = raw.trim();
        let joules = trimmed.parse::<u64>().ok()?;
        (joules >= 50).then_some(joules)
    })?;
    assert!(energy_raw >= 50, "expected >= 50 J, got {energy_raw}");
    let energy_fmt = site.text("sacct", &["-XnP", "-j", &rapl_job, "-o", "ConsumedEnergy"])?;
    let energy_val = energy_fmt.trim().parse::<f64>()?;
    assert!(
        energy_val >= 50.0,
        "expected ConsumedEnergy >= 50.0, got {energy_fmt:?}"
    );

    // 2. Sub-node CoreCnt=2 reservations + --reservation=r_later,r_sub fallback.
    let host = site.host.clone();
    site.text(
        "scontrol",
        &[
            "create",
            "reservation",
            "ReservationName=r_later",
            &format!("Nodes={host}"),
            "CoreCnt=2",
            "StartTime=now+30minutes",
            "Duration=60",
            "Accounts=ml",
        ],
    )?;
    site.text(
        "scontrol",
        &[
            "create",
            "reservation",
            "ReservationName=r_sub",
            &format!("Nodes={host}"),
            "CoreCnt=2",
            "StartTime=now",
            "Duration=60",
            "Accounts=ml",
        ],
    )?;
    let resv_show = site.text("scontrol", &["show", "reservation", "r_sub"])?;
    assert!(
        resv_show.contains("CoreCnt=2"),
        "expected CoreCnt=2 in {resv_show}"
    );
    assert!(
        resv_show.contains("Accounts=ml"),
        "expected Accounts=ml in {resv_show}"
    );

    let big_non_resv = site.submit(&["-c", "3", "-t", "00:05:00", "--wrap=sleep 5"])?;
    let big_state = site.wait_state(&big_non_resv, "PENDING")?;
    assert!(
        big_state.contains("NodesReserved") || big_state.contains("May be reserved for other job"),
        "expected NodesReserved / reserved reason, got {big_state}"
    );

    let small_non_resv = site.submit(&["-c", "2", "-t", "00:05:00", "--wrap=sleep 3"])?;
    let small_state = site.wait_state(&small_non_resv, "RUNNING")?;
    assert!(small_state.starts_with("RUNNING"));

    let fallback_job = site.submit(&[
        "-A",
        "ml",
        "-c",
        "2",
        "-t",
        "00:05:00",
        "--reservation=r_later,r_sub",
        "--wrap=sleep 1",
    ])?;
    site.wait_done(&fallback_job)?;
    site.wait_done(&small_non_resv)?;
    site.text("scancel", &[&big_non_resv])?;
    site.text("scontrol", &["delete", "ReservationName=r_sub"])?;
    site.text("scontrol", &["delete", "ReservationName=r_later"])?;

    // 3. Live scontrol update PartitionName=main persists across ctld WAL restart.
    site.text(
        "scontrol",
        &[
            "update",
            "PartitionName=main",
            "MaxTime=00:30:00",
            "PriorityJobFactor=500",
            "MaxNodes=1",
        ],
    )?;
    let part_before = site.text("scontrol", &["show", "partition", "main"])?;
    for expected in ["MaxTime=00:30:00", "PriorityJobFactor=500", "MaxNodes=1"] {
        assert!(
            part_before.contains(expected),
            "missing {expected} before restart:\n{part_before}"
        );
    }

    site.stop_daemon(ctld)?;
    let _ctld_restarted = site.start_daemon("ctld", &[])?;
    site.wait_node_idle()?;

    let part_after = site.text("scontrol", &["show", "partition", "main"])?;
    for expected in ["MaxTime=00:30:00", "PriorityJobFactor=500", "MaxNodes=1"] {
        assert!(
            part_after.contains(expected),
            "missing {expected} after WAL restart:\n{part_after}"
        );
    }

    // 4. PriorityWeightTRES=CPU=1000,license/eda=4000 weights in sprio.
    site.text("scontrol", &["update", "PartitionName=main", "State=DOWN"])?;
    let j_high = site.submit(&["-c", "1", "-t", "00:05:00", "-L", "eda:3", "--wrap=true"])?;
    let j_low = site.submit(&["-c", "1", "-t", "00:05:00", "-L", "eda:1", "--wrap=true"])?;
    let sprio_out = site.text(
        "sprio",
        &["-h", "-o", "%i|%Y|%T", "-j", &format!("{j_high},{j_low}")],
    )?;
    let mut high_prio = None;
    let mut low_prio = None;
    let mut high_lic = None;
    let mut low_lic = None;
    for line in sprio_out.lines() {
        let mut cols = line.trim().split('|');
        let (Some(id), Some(prio), Some(tres)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        let prio_val = prio.trim().parse::<u64>()?;
        let lic_val = parse_tres_value(tres.trim(), "license/eda");
        if id.trim() == j_high {
            high_prio = Some(prio_val);
            high_lic = lic_val;
        } else if id.trim() == j_low {
            low_prio = Some(prio_val);
            low_lic = lic_val;
        }
    }
    assert!(
        high_prio > low_prio && low_prio.is_some(),
        "expected eda:3 priority ({high_prio:?}) > eda:1 ({low_prio:?}) in:\n{sprio_out}"
    );
    assert!(
        high_lic > low_lic && low_lic.is_some(),
        "expected license/eda weight eda:3 ({high_lic:?}) > eda:1 ({low_lic:?}) in:\n{sprio_out}"
    );
    Ok(())
}
