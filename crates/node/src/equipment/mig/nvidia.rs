//! The driver API supplies the stable device identities. The management
//! command supplies placements, including GPU instances with no compute
//! instance. A disagreement or an unfamiliar output format is an error.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use purr_sys::nvml::Nvml;

use super::transaction::{Board, Compute, Created, Hardware, Instance};
use super::{Slot, invalid};

pub(super) struct Nvidia<'a> {
    pub smi: &'a Path,
    pub gpu: &'a str,
}

impl Nvidia<'_> {
    fn command(&self, operation: &[&str]) -> io::Result<(bool, String)> {
        // Stay in the supervisor's process group and inherit the spool
        // lock. The outer hardware transaction enforces its time limit.
        let mut child = Command::new(self.smi)
            .args(["mig", "-i", self.gpu])
            .args(operation)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .current_dir("/")
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .ok_or_else(|| invalid("missing management pipe"))?
            .take(65537)
            .read_to_end(&mut bytes);
        if read.is_err() || bytes.len() > 65536 {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cleanup of failed or oversized nvidia-smi child
            let _ = child.kill();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of killed nvidia-smi child
            let _ = child.wait();
            return Err(invalid("invalid or oversized MIG command output"));
        }
        let status = child.wait()?;
        Ok((
            status.success(),
            String::from_utf8(bytes).map_err(io::Error::other)?,
        ))
    }
}

fn number(text: &str) -> io::Result<u32> {
    text.parse::<u32>()
        .map_err(|_| invalid("invalid MIG instance number"))
}

pub(super) fn instances(output: &str, ordinal: u32) -> io::Result<Vec<Instance>> {
    if matches!(
        output.trim(),
        "No GPU instances found" | "No GPU instances found."
    ) {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    let mut seen = 0;
    let bad = || invalid("unrecognized GPU instance table");
    for line in output.lines().map(str::trim) {
        if line.is_empty() || line.bytes().all(|b| b"+-|=".contains(&b)) {
            continue;
        }
        let fields: Vec<_> = line
            .strip_prefix('|')
            .and_then(|l| l.strip_suffix('|'))
            .ok_or_else(bad)?
            .split_ascii_whitespace()
            .collect();
        match fields.as_slice() {
            ["GPU", "instances:"] if seen == 0 => seen = 1,
            ["GPU", "Name", "Profile", "Instance", "Placement"] if seen == 1 => seen = 2,
            ["ID", "ID", "Start:Size"] if seen == 2 => seen = 3,
            [index, "MIG", _label, profile, id, placement] if seen == 3 => {
                if number(index)? != ordinal {
                    return Err(bad());
                }
                let (start, size) = placement.split_once(':').ok_or_else(bad)?;
                rows.push(Instance {
                    id: number(id)?,
                    slot: Slot {
                        profile: number(profile)?,
                        start: number(start)?,
                    },
                    size: number(size)?,
                    compute: None,
                });
            }
            _ => return Err(bad()),
        }
    }
    if rows.is_empty() {
        return Err(bad());
    }
    Ok(rows)
}

pub(super) fn receipt(text: &str, profile: u32, success: bool) -> io::Result<Created> {
    let bad = || invalid("no unambiguous MIG creation receipt");
    let mut result: Option<Created> = None;
    for line in text.lines().map(str::trim) {
        let Some(created) = line.strip_prefix("Successfully created ") else {
            continue;
        };
        let words: Vec<_> = created.split_ascii_whitespace().collect();
        match words.as_slice() {
            [
                "GPU",
                "instance",
                "ID",
                id,
                "on",
                "GPU",
                gpu,
                "using",
                "profile",
                "MIG",
                _,
                "(ID",
                p,
            ] if result.is_none() && number(p.strip_suffix(')').ok_or_else(bad)?)? == profile => {
                result = Some(Created {
                    gpu: number(gpu)?,
                    id: number(id)?,
                    ci: None,
                    success,
                });
            }
            [
                "compute",
                "instance",
                "ID",
                ci,
                "on",
                "GPU",
                gpu,
                "GPU",
                "instance",
                "ID",
                gi,
                "using",
                "profile",
                "MIG",
                _,
                "(ID",
                p,
            ] => {
                let prior = result.as_mut().ok_or_else(bad)?;
                number(p.strip_suffix(')').ok_or_else(bad)?)?;
                if prior.gpu != number(gpu)? || prior.id != number(gi)? || prior.ci.is_some() {
                    return Err(bad());
                }
                prior.ci = Some(number(ci)?);
            }
            _ => return Err(bad()),
        }
    }
    result.ok_or_else(bad)
}

impl Hardware for Nvidia<'_> {
    fn inventory(&mut self) -> io::Result<Board> {
        let (ok, table) = self.command(&["-lgi"])?;
        if !ok {
            return Err(invalid("cannot read GPU instance placements"));
        }
        // Reacquire handles after every mutation. The driver can reuse an
        // index when instances are destroyed or the board is reset.
        let nvml = Nvml::load()?;
        let (gpu, index, slices) = nvml.idle_mig(self.gpu)?;
        let mut instances = instances(&table, index)?;
        for ci in slices {
            let Some(row) = instances.iter_mut().find(|row| row.id == ci.gpu_instance) else {
                return Err(invalid("NVML and GPU instance table disagree"));
            };
            if row.compute.is_some() {
                return Err(invalid(
                    "multiple compute instances in a managed GPU instance",
                ));
            }
            row.compute = Some(Compute {
                id: ci.compute_instance,
                uuid: ci.uuid,
            });
        }
        let mut board = Board {
            index,
            minor: gpu.minor,
            instances,
        };
        board.validate()?;
        Ok(board)
    }

    fn create(&mut self, slot: Slot) -> io::Result<Created> {
        let spec = format!("{}:{}", slot.profile, slot.start);
        let (success, output) = self.command(&["-cgi", &spec, "-C"])?;
        receipt(&output, slot.profile, success)
    }

    fn remove(&mut self, gpu: u32, compute: Option<u32>) -> io::Result<()> {
        let gi = gpu.to_string();
        let (ok, _) = match compute {
            Some(id) => self.command(&["-dci", "-gi", &gi, "-ci", &id.to_string()])?,
            None => self.command(&["-dgi", "-gi", &gi])?,
        };
        if !ok {
            return Err(invalid("MIG instance removal failed"));
        }
        Ok(())
    }
}

fn single(mut numbers: impl Iterator<Item = io::Result<u32>>) -> io::Result<u32> {
    let bad = || invalid("missing or ambiguous NVIDIA device binding");
    let n = numbers.next().ok_or_else(bad)??;
    if numbers.next().is_some() {
        return Err(bad());
    }
    Ok(n)
}

pub(super) fn major(devices: &str, driver: &str) -> io::Result<u32> {
    single(devices.lines().filter_map(|line| {
        let mut words = line.split_ascii_whitespace();
        let n = words.next()?;
        (words.next()? == driver && words.next().is_none()).then(|| number(n))
    }))
}

fn device(path: PathBuf, major: u32, minor: u32) -> io::Result<PathBuf> {
    if path.canonicalize()? != path || crate::gpu::numbers(&path) != Some((major, minor)) {
        return Err(invalid("NVIDIA device file identity mismatch"));
    }
    Ok(path)
}

fn capability(dir: &Path, caps: u32) -> io::Result<PathBuf> {
    let access = fs::read_to_string(dir.join("access"))?;
    let n = single(access.lines().filter_map(|line| {
        line.strip_prefix("DeviceFileMinor:")
            .map(|v| number(v.trim()))
    }))?;
    device(
        PathBuf::from(format!("/dev/nvidia-caps/nvidia-cap{n}")),
        caps,
        n,
    )
}

pub(super) fn mapping(minor: u32, rows: &[Instance]) -> io::Result<String> {
    let devices = fs::read_to_string("/proc/devices")?;
    let cards = major(&devices, "nvidia-frontend")?;
    let caps = major(&devices, "nvidia-caps")?;
    let card = device(PathBuf::from(format!("/dev/nvidia{minor}")), cards, minor)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut output = String::new();
    for row in rows {
        let ci = row
            .compute
            .as_ref()
            .ok_or_else(|| invalid("missing MIG compute instance"))?;
        let dir = PathBuf::from(format!(
            "/proc/driver/nvidia/capabilities/gpu{minor}/mig/gi{}",
            row.id
        ));
        let parent = capability(&dir, caps)?;
        let file = capability(&dir.join(format!("ci{}", ci.id)), caps)?;
        if !seen.insert(parent.clone()) || !seen.insert(file.clone()) {
            return Err(invalid("duplicate MIG device capability"));
        }
        writeln!(
            output,
            "{} {} {} {}",
            ci.uuid,
            file.display(),
            card.display(),
            parent.display()
        )
        .map_err(io::Error::other)?;
    }
    Ok(output)
}
