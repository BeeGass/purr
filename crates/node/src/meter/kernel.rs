//! The other cards, as the kernel tells of them in `/sys` and in the `fdinfo` of the processes
//! that hold them open.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::{MOST_MHZ, MeterCard, MeterSample, MeterUse};
use crate::hardware;

/// Every process has all of its open files looked at once in this many samples, and when it
/// is new. Looking at all of them every time would cost more than everything else together.
const SWEEP: u32 = 5;

/// GPUs as the kernel describes them in `/sys` and `/proc`.
pub(super) struct Kernel {
    proc: PathBuf,
    cards: Vec<Drm>,
    /// For each card, what the looks since the last sample add up to and how many they were.
    looks: Vec<(u32, u32)>,
    /// The numbers of the GPU files that each process holds open.
    open: BTreeMap<u32, Vec<u32>>,
    round: u32,
    /// How long, in ns, the kernels of each client of a card had run at the last look.
    ran: HashMap<(usize, u64), u64>,
    /// When that was.
    at: Option<Instant>,
}

struct Drm {
    file: PathBuf,
    /// The directory of its PCI device in sysfs.
    device: PathBuf,
    pci: String,
}

/// What the kernel says in `fdinfo` about one open file of a GPU.
#[derive(Debug, Default, PartialEq, Eq)]
struct Client {
    pci: String,
    id: Option<u64>,
    /// Time its kernels have run, in ns, if the driver counts it.
    ran: Option<u64>,
    /// Bytes of GPU memory it holds.
    bytes: u64,
}

/// Reads the `fdinfo` of a DRM file, as the kernel's `drm-usage-stats` describes it.
fn client(fdinfo: &str) -> Option<Client> {
    let mut client = Client::default();
    let (mut total, mut older) = (None::<u64>, None::<u64>);
    let on_card = |region: &str| region.starts_with("vram") || region.starts_with("local");
    for (key, value) in fdinfo.lines().filter_map(|l| l.split_once(':')) {
        let mut words = value.split_ascii_whitespace();
        let first = words.next().unwrap_or_default();
        let number = first.parse::<u64>().ok();
        let unit: u64 = match words.next() {
            Some("KiB") => 1 << 10,
            Some("MiB") => 1 << 20,
            Some("GiB") => 1 << 30,
            _ => 1,
        };
        let bytes = number.unwrap_or(0).saturating_mul(unit);
        if key == "drm-pdev" {
            first.clone_into(&mut client.pci);
        } else if key == "drm-client-id" {
            client.id = number;
        } else if let Some("gfx" | "compute" | "render") = key.strip_prefix("drm-engine-") {
            let ran = client.ran.unwrap_or(0);
            client.ran = Some(ran.saturating_add(number.unwrap_or(0)));
        } else if key.strip_prefix("drm-total-").is_some_and(on_card) {
            total = Some(total.unwrap_or(0).saturating_add(bytes));
        } else if key.strip_prefix("drm-memory-").is_some_and(on_card) {
            older = Some(older.unwrap_or(0).saturating_add(bytes));
        }
    }
    client.bytes = total.or(older).unwrap_or(0);
    (!client.pci.is_empty()).then_some(client)
}

/// The numbers of the DRM files that the process of a `/proc` directory holds open.
fn gpu_files(process: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(process.join("fd")) else {
        return Vec::new();
    };
    let gpu = |e: std::fs::DirEntry| {
        let target = std::fs::read_link(e.path()).ok()?;
        target.parent()?.ends_with("dri").then_some(())?;
        e.file_name().to_str()?.parse().ok()
    };
    entries.flatten().filter_map(gpu).collect()
}

/// A file that holds one number.
fn number_in(file: &Path) -> Option<u64> {
    hardware::text(file)?.parse().ok()
}

/// The first of a device's sensors that has this file.
fn sensor(device: &Path, file: &str) -> Option<u64> {
    let sensors = std::fs::read_dir(device.join("hwmon")).ok()?;
    sensors
        .flatten()
        .find_map(|s| number_in(&s.path().join(file)))
}

/// Degrees Celsius from the first sensor of a device, which is that of the GPU itself.
fn temperature(device: &Path) -> u8 {
    let thousandths = sensor(device, "temp1_input");
    thousandths.map_or(0, |t| (t / 1000).min(255) as u8)
}

/// The core clock in MHz, as `amdgpu` says it in Hz. Intel's drivers say it elsewhere and are
/// not read.
fn clock(device: &Path) -> u32 {
    let hertz = sensor(device, "freq1_input");
    hertz.map_or(0, |hz| (hz / 1_000_000).min(MOST_MHZ) as u32)
}

impl Kernel {
    pub(super) fn open(files: Vec<PathBuf>, sys: &Path, proc: &Path) -> Self {
        let cards = files.into_iter().filter_map(|file| {
            let device = sys.join("class/drm").join(file.file_name()?).join("device");
            let pci = hardware::pci_of(&device)?;
            Some(Drm { file, device, pci })
        });
        let cards: Vec<Drm> = cards.collect();
        Self {
            proc: proc.to_owned(),
            looks: vec![(0, 0); cards.len()],
            cards,
            open: BTreeMap::new(),
            round: 0,
            ran: HashMap::new(),
            at: None,
        }
    }

    /// Notes how busy each card is at this moment.
    pub(super) fn glance(&mut self) {
        for (card, (sum, looks)) in self.cards.iter().zip(&mut self.looks) {
            if let Some(busy) = number_in(&card.device.join("gpu_busy_percent")) {
                *sum += busy.min(100) as u32;
                *looks += 1;
            }
        }
    }

    /// Looks through the open files of the processes that are new, and of some of the others.
    fn sweep(&mut self) {
        let entries = std::fs::read_dir(&self.proc)
            .into_iter()
            .flatten()
            .flatten();
        let mut open = BTreeMap::new();
        for pid in entries.filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok()) {
            let files = match self.open.remove(&pid) {
                Some(known) if pid.wrapping_add(self.round) % SWEEP != 0 => known,
                _ => gpu_files(&self.proc.join(pid.to_string())),
            };
            open.insert(pid, files);
        }
        self.open = open;
        self.round = self.round.wrapping_add(1);
    }

    /// The clients that have open files now, with a process that holds each.
    fn clients(&self) -> Vec<(u32, u64, Client)> {
        let mut clients = Vec::new();
        for (&pid, files) in &self.open {
            for &fd in files {
                let path = self.proc.join(format!("{pid}/fdinfo/{fd}"));
                let found = std::fs::read_to_string(path).ok();
                if let Some(found) = found.and_then(|text| client(&text)) {
                    // Without a number of its own, a descriptor stands for a client.
                    let own = u64::from(pid) << 32 | u64::from(fd);
                    clients.push((pid, found.id.unwrap_or(own), found));
                }
            }
        }
        clients
    }

    pub(super) fn sample(&mut self, now: Instant) -> MeterSample {
        self.sweep();
        self.glance();
        let none = vec![(0, 0); self.cards.len()];
        let looks = std::mem::replace(&mut self.looks, none);
        let elapsed = self.at.replace(now);
        let elapsed = elapsed.map(|at| now.saturating_duration_since(at).as_nanos() as u64);
        let share = |ns: u64| elapsed.map(|e| (ns.saturating_mul(100) / e.max(1)).min(100) as u8);
        let clients = self.clients();
        let mut sample = MeterSample::default();
        let mut ran = HashMap::new();
        for (index, card) in self.cards.iter().enumerate() {
            let mut seen = HashSet::new();
            // For each process: the bytes it holds and how long its kernels ran.
            let mut processes: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
            let mut counted = false;
            for (pid, id, client) in clients.iter().filter(|c| c.2.pci == card.pci) {
                // Copies of a descriptor, also in other processes, are one client.
                if !seen.insert(*id) {
                    continue;
                }
                let process = processes.entry(*pid).or_default();
                process.0 = process.0.saturating_add(client.bytes);
                counted |= client.ran.is_some();
                let total = client.ran.unwrap_or(0);
                if let Some(before) = self.ran.get(&(index, *id)) {
                    process.1 = process.1.saturating_add(total.saturating_sub(*before));
                }
                ran.insert((index, *id), total);
            }
            let memory = |name| number_in(&card.device.join(name)).unwrap_or(0) >> 20;
            let (sum, count) = looks[index];
            let busy = sum.checked_div(count).map(|mean| mean as u8);
            // Nobody can say who computes if the driver counts no time (some count cycles
            // instead), or far less than the card does (as when programs fill their queues
            // without the kernel seeing it).
            let blind = match busy {
                Some(busy) => {
                    let shares = processes.values().filter_map(|p| share(p.1));
                    let accounted: u32 = shares.map(u32::from).sum();
                    elapsed.is_some() && busy >= 20 && accounted < u32::from(busy) / 2
                }
                None => !seen.is_empty() && !counted,
            };
            sample.cards.push(MeterCard {
                file: card.file.clone(),
                mem_mb: memory("mem_info_vram_total"),
                used_mb: memory("mem_info_vram_used"),
                busy,
                temp: temperature(&card.device),
                clock: clock(&card.device),
                energy_mj: None,
                slowed: false,
                blind,
            });
            for (pid, (bytes, ns)) in processes {
                sample.uses.push(MeterUse {
                    file: card.file.clone(),
                    pid,
                    used_mb: bytes >> 20,
                    busy: share(ns),
                    ..MeterUse::default()
                });
            }
        }
        self.ran = ran;
        sample
    }

    pub(super) fn describe(&self, out: &mut String) {
        for card in &self.cards {
            let file = card.file.display();
            let memory = number_in(&card.device.join("mem_info_vram_total")).unwrap_or(0) >> 20;
            let _ = writeln!(out, "gpu {file} memory {memory} pci {}", card.pci);
            if let Some(name) = hardware::text(&card.device.join("product_name")) {
                let _ = writeln!(out, "model {file} {name}");
            }
        }
    }
}

#[cfg(test)]
mod tests;
