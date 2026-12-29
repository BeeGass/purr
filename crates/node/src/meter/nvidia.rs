//! NVIDIA cards, as the driver's management library tells of them, and the slices of the cards
//! that MIG has divided.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use purr_sys::nvml::{self, Nvml};

use super::{MeterCard, MeterSample, MeterUse, SliceOf, minor};

/// The driver measures what each process computes once a second, over the second before. A
/// little more than that is looked at, so that no measurement is missed.
const WINDOW: Duration = Duration::from_millis(1100);

pub(super) struct Nvidia {
    nvml: Nvml,
    cards: Vec<NvidiaCard>,
}

struct NvidiaCard {
    file: PathBuf,
    gpu: nvml::Gpu,
    /// Its slices, where MIG has divided it.
    slices: Vec<MigSlice>,
}

/// A slice of a divided card, with the device files that open it.
struct MigSlice {
    /// That of its compute instance, which is its own.
    file: PathBuf,
    /// That of its GPU instance, which other slices may share.
    instance: PathBuf,
    slice: nvml::Slice,
}

/// The device file of a capability of the driver, that of a GPU instance of the card with this
/// minor number or of a compute instance in it, as `/proc/driver/nvidia/capabilities` names it
/// (see "Device nodes and nvidia-capabilities" in NVIDIA's MIG user guide).
fn capability(dev: &Path, proc: &Path, minor: u32, gi: u32, ci: Option<u32>) -> Option<PathBuf> {
    let mut path = proc.join(format!("driver/nvidia/capabilities/gpu{minor}/mig/gi{gi}"));
    if let Some(ci) = ci {
        path.push(format!("ci{ci}"));
    }
    let text = std::fs::read_to_string(path.join("access")).ok()?;
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("DeviceFileMinor:"))?;
    let number: u32 = line.trim().parse().ok()?;
    Some(dev.join(format!("nvidia-caps/nvidia-cap{number}")))
}

/// `1g.10gb` from a name such as `NVIDIA A100-SXM4-80GB MIG 1g.10gb`.
fn profile(name: &str) -> String {
    let profile = name
        .rsplit_once("MIG ")
        .map_or(name, |(_, profile)| profile);
    profile.replace(' ', "_")
}

/// The latest measurement of each process.
fn newest(computed: &[nvml::Computed]) -> BTreeMap<u32, (u32, Option<u8>)> {
    let mut latest: BTreeMap<u32, (u64, u32, Option<u8>)> = BTreeMap::new();
    for c in computed {
        let entry = latest.entry(c.pid).or_default();
        if c.time_us >= entry.0 {
            *entry = (
                c.time_us,
                c.busy.min(100),
                u8::try_from(c.memory).ok().filter(|m| *m <= 100),
            );
        }
    }
    latest
        .into_iter()
        .map(|(pid, (_, busy, memory))| (pid, (busy, memory)))
        .collect()
}

/// Whether the reasons for low clocks mean that the card is slowed down. The software power
/// cap is only believed of a card that computes: the driver reports it now and then on a
/// card that does nothing.
fn slowed(reasons: u64, busy: Option<u8>) -> bool {
    let capped = reasons & nvml::POWER_CAP != 0 && busy.is_some_and(|b| b >= 50);
    reasons & nvml::SLOWDOWN != 0 || capped
}

/// The `NVLink`s between two GPUs: the direct ones, and those that lead over switches.
fn connections(own: &[nvml::Link], other: &[nvml::Link], address: &str) -> usize {
    let direct = own
        .iter()
        .filter(|l| !l.switch && l.peer == address)
        .count();
    let switched = |links: &[nvml::Link]| links.iter().filter(|l| l.switch).count();
    direct + switched(own).min(switched(other))
}

impl Nvidia {
    pub(super) fn open(files: Vec<PathBuf>, dev: &Path, proc: &Path) -> io::Result<Self> {
        let nvml = Nvml::load()?;
        let cards = files.into_iter().filter_map(|file| {
            let number = minor(&file)?;
            let gpu = nvml.gpus().find(|g| g.minor == number)?;
            // Those whose files cannot be found could not be given to anybody.
            let slices = nvml.slices(gpu).into_iter().filter_map(|slice| {
                let gi = slice.gpu_instance;
                let ci = Some(slice.compute_instance);
                Some(MigSlice {
                    file: capability(dev, proc, gpu.minor, gi, ci)?,
                    instance: capability(dev, proc, gpu.minor, gi, None)?,
                    slice,
                })
            });
            let slices = slices.collect();
            Some(NvidiaCard { file, gpu, slices })
        });
        let cards = cards.collect();
        Ok(Self { nvml, cards })
    }

    pub(super) fn sample(&self) -> MeterSample {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let since = now.unwrap_or_default().saturating_sub(WINDOW).as_micros() as u64;
        let mut sample = MeterSample::default();
        for card in &self.cards {
            if card.slices.is_empty() {
                self.card(&card.file, card.gpu, since, &mut sample);
            } else {
                self.slices(card, &mut sample);
            }
        }
        sample
    }

    /// What the slices of a divided card hold. The driver says nothing of how busy they are,
    /// which also keeps guests off what an owner holds.
    fn slices(&self, card: &NvidiaCard, into: &mut MeterSample) {
        let nvml = &self.nvml;
        let temp = nvml.temperature(card.gpu).map_or(0, |t| t.min(255) as u8);
        let clock = nvml.clock(card.gpu).unwrap_or(0);
        let slowed = slowed(nvml.clock_reasons(card.gpu).unwrap_or(0), None);
        for found in &card.slices {
            let used = nvml.slice_used(&found.slice);
            let processes = nvml.slice_processes(&found.slice);
            let (Some(used), Some(processes)) = (used, processes) else {
                continue;
            };
            into.cards.push(MeterCard {
                file: found.file.clone(),
                mem_mb: found.slice.memory >> 20,
                used_mb: used >> 20,
                busy: None,
                temp,
                clock,
                energy_mj: None,
                slowed,
                blind: true,
            });
            let uses = processes.into_iter().map(|(pid, bytes)| MeterUse {
                file: found.file.clone(),
                pid,
                used_mb: bytes.unwrap_or(0) >> 20,
                busy: None,
                ..MeterUse::default()
            });
            into.uses.extend(uses);
        }
    }

    fn card(&self, file: &Path, gpu: nvml::Gpu, since: u64, into: &mut MeterSample) {
        let nvml = &self.nvml;
        // If the driver does not answer about a card, nothing is said about it.
        let (Some(used), Some(processes)) = (nvml.memory_used(gpu), nvml.processes(gpu)) else {
            return;
        };
        let computed = nvml.computed(gpu, since).map(|c| newest(&c));
        // The figure for the whole device covers only the latest moments, while each process
        // has had its last second measured.
        let busy = match &computed {
            Some(by_pid) => Some(by_pid.values().map(|v| v.0).sum::<u32>().min(100) as u8),
            None => nvml.utilization(gpu).map(|b| b.min(100) as u8),
        };
        into.cards.push(MeterCard {
            file: file.to_owned(),
            mem_mb: gpu.memory >> 20,
            used_mb: used >> 20,
            busy,
            temp: nvml.temperature(gpu).map_or(0, |t| t.min(255) as u8),
            clock: nvml.clock(gpu).unwrap_or(0),
            energy_mj: nvml.energy_mj(gpu),
            slowed: slowed(nvml.clock_reasons(gpu).unwrap_or(0), busy),
            blind: computed.is_none(),
        });
        for (pid, bytes) in processes {
            let latest = computed.as_ref().and_then(|m| m.get(&pid));
            into.uses.push(MeterUse {
                file: file.to_owned(),
                pid,
                used_mb: bytes.unwrap_or(0) >> 20,
                busy: computed.as_ref().map(|_| latest.map_or(0, |s| s.0 as u8)),
                memory: latest.and_then(|s| s.1),
                ..MeterUse::default()
            });
        }
    }

    pub(super) fn describe(&self, out: &mut String) {
        let gpus = self.cards.iter().map(|card| card.gpu);
        let addresses: Vec<String> = gpus
            .clone()
            .map(|g| self.nvml.pci_address(g).unwrap_or_default())
            .collect();
        let links: Vec<Vec<nvml::Link>> = gpus.map(|g| self.nvml.links(g)).collect();
        for (i, card) in self.cards.iter().enumerate() {
            let file = card.file.display();
            let _ = write!(out, "gpu {file} memory {}", card.gpu.memory >> 20);
            if !addresses[i].is_empty() {
                let _ = write!(out, " pci {}", addresses[i]);
            }
            out.push('\n');
            if let Some(name) = self.nvml.name(card.gpu) {
                let _ = writeln!(out, "model {file} {name}");
            }
            for (j, peer) in self.cards.iter().enumerate() {
                let n = connections(&links[i], &links[j], &addresses[j]);
                if i != j && n > 0 {
                    let _ = writeln!(out, "nvlink {file} {} {n}", peer.file.display());
                }
            }
            for found in &card.slices {
                let slice = SliceOf {
                    card: card.file.clone(),
                    instance: found.instance.clone(),
                    uuid: found.slice.uuid.clone(),
                };
                let (memory, name) = (found.slice.memory >> 20, &found.slice.name);
                describe_slice(out, &found.file, &slice, memory, name);
            }
        }
    }
}

/// The lines that say what a slice with the device file `file`, `memory` MiB and this name in
/// the driver is.
fn describe_slice(out: &mut String, file: &Path, slice: &SliceOf, memory: u64, name: &str) {
    let file = file.display();
    let _ = writeln!(
        out,
        "slice {file} card {} instance {} uuid {} memory {memory}",
        slice.card.display(),
        slice.instance.display(),
        slice.uuid
    );
    let _ = writeln!(out, "model {file} {}", profile(name));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meter::Described;
    use crate::meter::text::descriptions;

    #[test]
    fn the_files_of_a_slice_are_those_of_its_capabilities() {
        let proc = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = proc.path().join("driver/nvidia/capabilities").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "gpu1/mig/gi2/access",
            "DeviceFileMinor: 12\nDeviceFileMode: 292\n",
        );
        write("gpu1/mig/gi2/ci0/access", "DeviceFileMinor: 13\n");
        write("gpu1/mig/gi3/access", "DeviceFileMode: 292\n");
        let dev = Path::new("/dev");
        let of = |minor, gi, ci| capability(dev, proc.path(), minor, gi, ci);
        assert_eq!(of(1, 2, None), Some("/dev/nvidia-caps/nvidia-cap12".into()));
        assert_eq!(
            of(1, 2, Some(0)),
            Some("/dev/nvidia-caps/nvidia-cap13".into())
        );
        assert_eq!(of(1, 2, Some(1)), None);
        assert_eq!(of(1, 3, None), None, "no number");
        assert_eq!(of(0, 2, None), None, "another card");
    }

    #[test]
    fn slices_are_described_and_read_back() {
        let slice = SliceOf {
            card: "/dev/nvidia0".into(),
            instance: "/dev/nvidia-caps/nvidia-cap11".into(),
            uuid: "MIG-5f1a".into(),
        };
        let file = Path::new("/dev/nvidia-caps/nvidia-cap12");
        let mut text = String::new();
        describe_slice(
            &mut text,
            file,
            &slice,
            4864,
            "NVIDIA A100 80GB MIG 1g.10gb",
        );
        let read = Described {
            file: file.into(),
            model: "1g.10gb".into(),
            mem_mb: 4864,
            slice: Some(slice),
            ..Described::default()
        };
        assert_eq!(descriptions(&text), [read]);
        // A line that does not say all it has to makes no slice.
        let part = "slice /dev/nvidia-caps/nvidia-cap30 card /dev/nvidia0 uuid MIG-x\n";
        assert_eq!(descriptions(part)[0].slice, None);
    }

    #[test]
    fn the_latest_measurement_of_each_process_counts() {
        let at = |pid, time_us, busy| nvml::Computed {
            pid,
            time_us,
            busy,
            memory: if pid == 2 { u32::MAX } else { busy },
        };
        let computed = [at(1, 20, 30), at(2, 10, 250), at(1, 10, 90)];
        assert_eq!(
            newest(&computed),
            BTreeMap::from([(1, (30, Some(30))), (2, (100, None))])
        );
    }

    #[test]
    fn a_power_cap_slows_only_a_card_that_computes() {
        assert!(!slowed(nvml::POWER_CAP, Some(1)));
        assert!(!slowed(nvml::POWER_CAP, None));
        assert!(slowed(nvml::POWER_CAP, Some(100)));
        assert!(slowed(nvml::SLOWDOWN & 0x20, Some(0)));
        assert!(!slowed(0x1, Some(100)), "being idle is no slowdown");
    }

    #[test]
    fn links_are_counted_directly_and_over_switches() {
        let link = |peer: &str, switch| nvml::Link {
            peer: peer.into(),
            switch,
        };
        let a = [
            link("b", false),
            link("b", false),
            link("s", true),
            link("s", true),
        ];
        let b = [link("a", false), link("a", false), link("s", true)];
        assert_eq!(connections(&a, &b, "b"), 3);
        assert_eq!(connections(&b, &a, "a"), 3);
        assert_eq!(connections(&a, &[], "c"), 0);
    }
}
