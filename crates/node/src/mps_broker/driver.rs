//! The MPS v3/NVIDIA management interfaces. Fixed verbs and argv only.
//! Nonzero exit, unexpected fields, unknown state or a timeout all close
//! the gate. Never start a service or change devices or compute modes.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{Card, Group, err};

const MAX_OUTPUT: usize = 128 << 10;

fn invoke(mut command: Command, end: Instant) -> io::Result<String> {
    if Instant::now() >= end {
        return Err(err("management deadline passed"));
    }
    let mut child = command
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let answer = (|| {
        let mut output = child
            .stdout
            .take()
            .ok_or_else(|| err("no management stdout"))?;
        rustix::fs::fcntl_setfl(&output, rustix::fs::OFlags::NONBLOCK)?;
        let mut text = Vec::new();
        let mut buffer = [0; 8192];
        while Instant::now() < end {
            match output.read(&mut buffer) {
                Ok(0) => {
                    if let Some(status) = child.try_wait()? {
                        if !status.success() {
                            return Err(err("management command failed"));
                        }
                        return String::from_utf8(text)
                            .map_err(|_| err("invalid management output"));
                    }
                }
                Ok(n) => {
                    if text.len() + n > MAX_OUTPUT {
                        return Err(err("excess management output"));
                    }
                    text.extend_from_slice(&buffer[..n]);
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(err("management command timed out"))
    })();
    if answer.is_err() && !matches!(child.try_wait(), Ok(Some(_))) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of timed-out management command process group
        let _ = rustix::process::kill_process_group(
            rustix::process::Pid::from_child(&child),
            rustix::process::Signal::KILL,
        );
        // Do not hold lease cleanup behind an uninterruptible driver.
        std::thread::spawn(move || {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort wait in detached management command reaper thread
            let _ = child.wait();
        });
    }
    answer
}

fn xml<'a>(body: &'a str, key: &str) -> io::Result<&'a str> {
    let (_, rest) = body
        .split_once(&format!("<{key}>"))
        .ok_or_else(|| err("missing hardware field"))?;
    let (value, tail) = rest
        .split_once(&format!("</{key}>"))
        .ok_or_else(|| err("incomplete hardware report"))?;
    if tail.contains(&format!("<{key}>")) {
        return Err(err("ambiguous hardware report"));
    }
    Ok(value.trim())
}
fn number(s: &str) -> io::Result<u64> {
    s.trim().parse().map_err(|_| err("invalid hardware number"))
}
fn mib(s: &str) -> io::Result<u64> {
    let s = s.trim();
    if let Some(n) = s.strip_suffix(" MiB").or_else(|| s.strip_suffix('M')) {
        return number(n);
    }
    if let Some(n) = s.strip_suffix('G') {
        return number(n)?
            .checked_mul(1024)
            .ok_or_else(|| err("invalid memory limit"));
    }
    Err(err("unsupported memory units"))
}
fn single(line: &str, n: usize) -> io::Result<Vec<&str>> {
    if line.lines().count() != 1 {
        return Err(err("expected one management row"));
    }
    let fields: Vec<_> = line.split(',').map(str::trim).collect();
    if fields.len() != n {
        return Err(err("unexpected management layout"));
    }
    Ok(fields)
}
fn limit_field<'a>(text: &'a str, key: &str) -> io::Result<&'a str> {
    let mut matching = text
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim());
    let value = matching
        .next()
        .ok_or_else(|| err("missing memory controller field"))?;
    if matching.next().is_some() {
        return Err(err("ambiguous memory controller field"));
    }
    Ok(value)
}

#[derive(Clone, Copy)]
pub(super) struct Sample {
    pub at: Instant,
    pub busy: u64,
    pub free: u64,
}

fn sample(xml_text: &str, uuid: &str, minor: u32, at: Instant) -> io::Result<Sample> {
    let major = xml(xml_text, "driver_version")?
        .split('.')
        .next()
        .ok_or_else(|| err("missing driver version"))?;
    if number(major)? < 620
        || xml(xml_text, "uuid")? != uuid
        || number(xml(xml_text, "minor_number")?)? != u64::from(minor)
        || !xml(xml_text, "compute_mode")?.eq_ignore_ascii_case("Exclusive_Process")
        || !matches!(
            xml(xml(xml_text, "mig_mode")?, "current_mig")?,
            "Disabled" | "N/A"
        )
    {
        return Err(err(
            "expected the configured R620+ non-MIG GPU in exclusive process mode",
        ));
    }
    let memory = xml(xml_text, "fb_memory_usage")?;
    let total = mib(xml(memory, "total")?)?;
    let free = mib(xml(memory, "free")?)?;
    let util = xml(xml_text, "utilization")?;
    let busy = number(
        xml(util, "gpu_util")?
            .strip_suffix('%')
            .ok_or_else(|| err("invalid utilization"))?,
    )?;
    if total == 0 || free > total || busy > 100 {
        return Err(err("invalid device headroom"));
    }
    Ok(Sample { at, busy, free })
}

impl Card {
    fn smi(&self, args: &[&str], end: Instant) -> io::Result<String> {
        let mut command = Command::new(&self.site.smi);
        command
            .env_clear()
            .env("LC_ALL", "C")
            .args(args)
            .args(["-i", &self.device.uuid]);
        invoke(command, end)
    }

    fn ctl(&self, args: &[&str], end: Instant) -> io::Result<String> {
        let mut command = Command::new(&self.site.control);
        command
            .env_clear()
            .env("LC_ALL", "C")
            .env("CUDA_MPS_PROTOCOL_VERSION", "3")
            .env("CUDA_MPS_PIPE_DIRECTORY", &self.pipes)
            .args(args);
        invoke(command, end)
    }

    pub(super) fn sample(&self, end: Instant) -> io::Result<Sample> {
        let at = Instant::now();
        let text = self.smi(&["-q", "-x"], end)?;
        sample(&text, &self.device.uuid, self.id.1, at)
    }

    fn server(&self, end: Instant) -> io::Result<u64> {
        let device = &self.device;
        let row = self.ctl(
            &["server", "list", &device.server, "--format=csv,noheader"],
            end,
        )?;
        let f = single(&row, 8)?;
        let pid = number(f[2])?;
        if f[0] != device.server
            || number(f[1])? != u64::from(self.site.settings.uid)
            || pid == 0
            || f[3] != "Ready"
            || Path::new(f[4]) != self.pipes.join(&device.server)
            || f[5] != device.uuid
        {
            return Err(err(
                "MPS server identity, ownership or device selection mismatch",
            ));
        }
        Ok(pid)
    }

    fn topology(&self, end: Instant) -> io::Result<()> {
        let device = &self.device;
        let server = format!("--server={}", device.server);
        let devices = self.ctl(&["device", "list", &server, "--format=csv,noheader"], end)?;
        let row = single(&devices, 8)?;
        if row[1] != device.server || row[3] != device.uuid {
            return Err(err("MPS device does not match"));
        }
        let total = number(row[5])?;
        let chunks = number(row[6])?;
        let mut allocated = 0u64;
        let mut seen = BTreeMap::new();
        let split = self.ctl(
            &[
                "sm-partition",
                "list",
                &server,
                "--all",
                "--format=csv,noheader",
            ],
            end,
        )?;
        for line in split.lines() {
            let row = single(line, 10)?;
            let units = number(row[3])?;
            let sms = number(row[4])?;
            let pct = u64::from(self.site.settings.percent);
            if row[0] != device.server
                || row[1] != device.uuid
                || !device.slots.iter().any(|s| s == row[2])
                || units == 0
                || sms == 0
                || sms.saturating_mul(100) > total.saturating_mul(pct)
                || row[6] != "false"
                || row[7] != "0"
                || row[8] != "created"
                || row[9].is_empty()
                || row[9] == "-"
                || seen.insert(row[2], row[9]).is_some()
            {
                return Err(err(
                    "expected static, non-borrowing MPS partitions within quota",
                ));
            }
            allocated = allocated
                .checked_add(units)
                .ok_or_else(|| err("invalid SM partition total"))?;
        }
        if seen.len() != device.slots.len()
            || allocated != chunks
            || seen
                .values()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != seen.len()
        {
            return Err(err(
                "the static SM roster does not cover the device exactly",
            ));
        }
        Ok(())
    }

    pub(super) fn preflight(&self) -> io::Result<u64> {
        let end = Instant::now() + Duration::from_secs(3);
        let pid = self.server(end)?;
        self.topology(end)?;
        self.sample(end)?;
        let server = format!("--server={}", self.device.server);
        let clients = self.ctl(&["client", "list", &server, "--format=csv,noheader"], end)?;
        if !clients.trim().is_empty() {
            return Err(err("MPS server already has clients"));
        }
        let existing = self.ctl(
            &["namespace", "list", &server, "--format=csv,noheader"],
            end,
        )?;
        for line in existing.lines() {
            let fields = single(line, 11)?;
            if fields[0] != "default"
                || fields[1] != self.device.server
                || fields[6] != "-"
                || fields[10] != "-"
            {
                return Err(err("dedicated MPS server has pre-existing assignments"));
            }
        }
        Ok(pid)
    }

    pub(super) fn before(&self, group: &Group, end: Instant) -> io::Result<()> {
        if !group.current()? || self.server(end)? != self.server_pid {
            return Err(err("unavailable job or server generation"));
        }
        let limits = self.smi(&["memory-limits", "--get", "-n", group.text()?], end)?;
        let hard = limit_field(&limits, "hard limit")?;
        if limit_field(&limits, "namespace")? != group.text()?
            || mib(limit_field(&limits, "soft limit")?)? != 0
            || hard != "max" && mib(hard)? < self.site.settings.memory_mb
        {
            return Err(err("existing GPU memory policy is incompatible"));
        }
        Ok(())
    }

    pub(super) fn audit_clients(&self, service: &super::Service, end: Instant) -> io::Result<()> {
        let server = format!("--server={}", self.device.server);
        let clients = self.ctl(&["client", "list", &server, "--format=csv,noheader"], end)?;
        let claims = service
            .claims
            .lock()
            .map_err(|_| err("claim registry poisoned"))?;
        for row in clients.lines() {
            let fields: Vec<_> = row.splitn(5, ',').map(str::trim).collect();
            if fields.len() != 5
                || fields[1] != self.device.server
                || fields[2] != "0" && fields[2] != self.device.uuid
            {
                return Err(err("unexpected active MPS client record"));
            }
            let pid = fields[0]
                .parse::<u32>()
                .map_err(|_| err("unrecognized MPS client"))?;
            if !claims.values().any(|c| {
                c.card == self.id
                    && c.namespace == fields[3]
                    && super::group::client_of(pid, &c.group)
            }) {
                return Err(err("an MPS client is outside its leased namespace"));
            }
        }
        Ok(())
    }

    pub(super) fn create(&self, name: &str, group: &Group, end: Instant) -> io::Result<()> {
        if !group.current()? {
            return Err(err("the job cgroup disappeared before route creation"));
        }
        let server = format!("--server={}", self.device.server);
        let cg = format!("--cgroup={}", group.text()?);
        self.ctl(&["namespace", "create", name, &server, &cg], end)?;
        Ok(())
    }

    pub(super) fn apply(
        &self,
        name: &str,
        slot: &str,
        group: &Group,
        end: Instant,
    ) -> io::Result<()> {
        let server = format!("--server={}", self.device.server);
        let m = &self.site.settings;
        let ram = format!("--pinned-memory-limit={}M", m.memory_mb);
        let threads = format!("--active-thread-percentage={}", m.percent);
        let partition = format!("--sm-partition={slot}");
        let gpu = format!("--device={}", self.device.uuid);
        self.ctl(&["namespace", "set", name, &server, &ram, &threads], end)?;
        self.ctl(&["namespace", "set", name, &server, &gpu, &partition], end)?;
        if !group.current()? {
            return Err(err("the job cgroup disappeared before memory setup"));
        }
        self.smi(
            &[
                "memory-limits",
                "--set",
                "--namespace",
                group.text()?,
                "--soft-limit",
                "0",
                "--hard-limit",
                &m.memory_mb.to_string(),
            ],
            end,
        )?;
        Ok(())
    }

    pub(super) fn verify(
        &self,
        name: &str,
        slot: &str,
        group: &Group,
        end: Instant,
    ) -> io::Result<()> {
        if !group.current()? || group.delegates_memory()? || self.server(end)? != self.server_pid {
            return Err(err("MPS server generation or job cgroup changed"));
        }
        self.topology(end)?;
        let server = format!("--server={}", self.device.server);
        let line = self.ctl(
            &["namespace", "list", name, &server, "--format=csv,noheader"],
            end,
        )?;
        let row = single(&line, 11)?;
        let m = &self.site.settings;
        if row[0] != name
            || row[1] != self.device.server
            || row[2] != "Ready"
            || mib(row[3])? != m.memory_mb
            || number(row[4].trim_end_matches('%'))? != u64::from(m.percent)
            || row[6] != group.text()?
            || row[7] != "unbounded"
            || Path::new(row[8]) != self.pipes.join(&self.device.server).join(name)
            || row[9] != self.device.uuid
            || row[10] != slot
        {
            return Err(err("MPS namespace limits, route or SM assignment changed"));
        }
        let limits = self.smi(&["memory-limits", "--get", "-n", group.text()?], end)?;
        if limit_field(&limits, "namespace")? != group.text()?
            || mib(limit_field(&limits, "soft limit")?)? != 0
            || mib(limit_field(&limits, "hard limit")?)? != m.memory_mb
        {
            return Err(err("GPU cgroup memory limit could not be verified"));
        }
        Ok(())
    }

    pub(super) fn remove(
        &self,
        name: &str,
        slot: &str,
        group: &Group,
        end: Instant,
    ) -> io::Result<()> {
        if self.server(end)? != self.server_pid {
            return Err(err("refusing to change a replacement MPS server"));
        }
        let server = format!("--server={}", self.device.server);
        let before = self.ctl(
            &["namespace", "list", name, &server, "--format=csv,noheader"],
            end,
        )?;
        let row = single(&before, 11)?;
        if row[0] != name
            || row[1] != self.device.server
            || row[6] != group.text()?
            || row[10] != slot
        {
            return Err(err("refusing to delete a replaced or incomplete namespace"));
        }
        self.ctl(&["namespace", "delete", name, &server], end)?;
        let remaining = self.ctl(
            &["namespace", "list", &server, "--format=csv,noheader"],
            end,
        )?;
        for line in remaining.lines() {
            if single(line, 11)?[0] == name {
                return Err(err("MPS namespace survived deletion"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unsupported_or_ambiguous_measurements_refuse() {
        let report = "<driver_version>620.1</driver_version><uuid>GPU-x</uuid><minor_number>3</minor_number><compute_mode>Exclusive_Process</compute_mode><mig_mode><current_mig>Disabled</current_mig></mig_mode><fb_memory_usage><total>100 MiB</total><free>50 MiB</free></fb_memory_usage><utilization><gpu_util>42 %</gpu_util></utilization>";
        let read = |text: &str| sample(text, "GPU-x", 3, Instant::now());
        let good = read(report).unwrap();
        assert_eq!((good.free, good.busy), (50, 42));
        for invalid in [
            report.replace("620.1", "599.0"),
            report.replace("50 MiB", "150 MiB"),
            report.replace("Exclusive_Process", "Default"),
            report.replace("Disabled", "Enabled"),
            report.replace("42 %", "N/A"),
            report.replace("GPU-x", "GPU-y"),
            report.repeat(2),
        ] {
            assert!(read(&invalid).is_err());
        }
    }
}
