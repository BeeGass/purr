//! Which GPUs of a node a job or a step holds, and what it must not open.
//!
//! The configuration numbers a node's devices by position; `DeviceAlloc` refers to those
//! positions. A position names its device file, or else the next GPU found on the machine.
//! A slice of a GPU that MIG has divided is a GPU of its own, with the file of its compute
//! instance.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use purr_core::cluster::DeviceConfig;
use purr_core::job::DeviceAlloc;
use serde::{Deserialize, Serialize};

use crate::env::Env;
use crate::proto::HeldCard;

/// A slice of a GPU that MIG has divided, with the device files that open it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Slice {
    /// That of its compute instance, which is its own and stands for it in the configuration.
    pub(crate) file: PathBuf,
    /// Those of its card and of its GPU instance, which other slices may share.
    pub(crate) card: PathBuf,
    pub(crate) instance: PathBuf,
    /// Its name for `CUDA_VISIBLE_DEVICES`.
    pub(crate) uuid: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Gpu {
    position: u16,
    file: Option<PathBuf>,
    /// Its number among the GPUs of the machine, as `SLURM_JOB_GPUS` counts.
    index: u32,
    /// The number of its card, as CUDA and `nvidia-smi` count.
    card: u32,
    slice: Option<Slice>,
    /// Shares it is divided into.
    units: u32,
}

/// A GPU, or a part of one, that a job holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) position: u16,
    pub(crate) units: u32,
    /// Held as shards rather than as the whole device.
    pub(crate) shard: bool,
}

/// The GPUs of this node and what the job holds of them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Gpus {
    all: Vec<Gpu>,
    held: Vec<Held>,
    /// Whether the job is kept from opening the others.
    fenced: bool,
    /// The device files of all that the node hands out one by one, GPUs and others, and
    /// those among them that the job may open.
    files: Vec<PathBuf>,
    open: Vec<PathBuf>,
}

const VARIABLES: [&str; 6] = [
    "CUDA_VISIBLE_DEVICES",
    "ROCR_VISIBLE_DEVICES",
    "SLURM_GPUS_ON_NODE",
    "SLURM_JOB_GPUS",
    "SLURM_SHARDS_ON_NODE",
    "SLURM_STEP_GPUS",
];

fn join(numbers: impl IntoIterator<Item = u32>) -> String {
    let words: Vec<String> = numbers.into_iter().map(|n| n.to_string()).collect();
    words.join(",")
}

impl Gpus {
    pub(crate) fn new(
        devices: &[DeviceConfig],
        found: &[PathBuf],
        slices: &[Slice],
        allocated: &[DeviceAlloc],
        gres_names: &[String],
        fenced: bool,
    ) -> Self {
        let slice = |file: &Path| slices.iter().find(|s| s.file == file);
        // The cards of the machine in order, each once however many slices it has.
        let mut cards: Vec<&Path> = Vec::new();
        for file in found {
            let card = slice(file).map_or(file.as_path(), |s| &s.card);
            if !cards.contains(&card) {
                cards.push(card);
            }
        }
        let all: Vec<Gpu> = devices
            .iter()
            .enumerate()
            .filter(|(_, d)| d.kind == "gpu")
            .enumerate()
            .map(|(nth, (position, d))| {
                let file = d.file.as_ref().map(PathBuf::from);
                let file = file.or_else(|| found.get(nth).cloned());
                let number = file
                    .as_ref()
                    .and_then(|f| found.iter().position(|x| x == f));
                let slice = file.as_deref().and_then(slice);
                let card = slice.map_or(file.as_deref(), |s| Some(&s.card));
                let card = card.and_then(|card| cards.iter().position(|c| *c == card));
                Gpu {
                    position: position as u16,
                    index: number.unwrap_or(nth) as u32,
                    card: card.unwrap_or(nth) as u32,
                    slice: slice.cloned(),
                    units: d.units.max(1),
                    file,
                }
            })
            .collect();
        // What opens a device: its file, and for a slice also those of its card and instance.
        let opens = |position: usize| -> Vec<PathBuf> {
            match all.iter().find(|g| usize::from(g.position) == position) {
                Some(Gpu { slice: Some(s), .. }) => {
                    vec![s.file.clone(), s.card.clone(), s.instance.clone()]
                }
                Some(gpu) => gpu.file.clone().into_iter().collect(),
                None => {
                    let other = devices.get(position).and_then(|d| d.file.as_ref());
                    other.map(PathBuf::from).into_iter().collect()
                }
            }
        };
        let files = (0..devices.len()).flat_map(opens).collect();
        let open = allocated.iter().flat_map(|a| opens(usize::from(a.device)));
        let open = open.collect();
        let held = allocated
            .iter()
            .filter(|a| all.iter().any(|g| g.position == a.device))
            .map(|a| Held {
                position: a.device,
                units: a.units,
                shard: gres_names.get(a.kind.idx()).is_some_and(|n| n != "gpu"),
            })
            .collect();
        Self {
            all,
            held,
            fenced,
            files,
            open,
        }
    }

    pub(crate) fn held(&self) -> &[Held] {
        &self.held
    }

    /// The number of a GPU on the machine and the shares it is divided into.
    pub(crate) fn shares_of(&self, position: u16) -> Option<(u32, u32)> {
        self.gpu(position).map(|g| (g.index, g.units))
    }

    /// Every GPU of the node: position, shares it is divided into and device file.
    pub(crate) fn node(&self) -> impl Iterator<Item = (u16, u32, &Path)> {
        self.all.iter().map(|g| {
            let file = g.file.as_deref().unwrap_or(Path::new(""));
            (g.position, g.units, file)
        })
    }

    /// What the job holds, GPU by GPU, as the daemon notes it down.
    pub(crate) fn cards(&self) -> Vec<HeldCard> {
        let mut cards: Vec<HeldCard> = Vec::new();
        for held in &self.held {
            if let Some(card) = cards.iter_mut().find(|c| c.device == held.position) {
                card.units += held.units;
            } else if let Some(gpu) = self.gpu(held.position) {
                cards.push(HeldCard {
                    device: held.position,
                    units: held.units,
                    of: gpu.units,
                    file: gpu.file.clone().unwrap_or_default(),
                });
            }
        }
        cards
    }

    /// `count` whole GPUs of the job that no one uses, and its shards, which steps share.
    pub(crate) fn pick(&self, count: usize, used: &BTreeSet<u16>) -> Vec<Held> {
        let whole = self.held.iter().filter(|h| !h.shard);
        let free = whole.filter(|h| !used.contains(&h.position)).take(count);
        free.chain(self.held.iter().filter(|h| h.shard && count > 0))
            .copied()
            .collect()
    }

    fn gpu(&self, position: u16) -> Option<&Gpu> {
        self.all.iter().find(|g| g.position == position)
    }

    /// The number of a card as the programs of the job count: they cannot open a card of
    /// which they hold nothing.
    fn visible(&self, card: u32) -> u32 {
        if !self.fenced {
            return card;
        }
        let held = |g: &&Gpu| self.held.iter().any(|h| h.position == g.position);
        let open: BTreeSet<u32> = self.all.iter().filter(held).map(|g| g.card).collect();
        let lower = self.all.iter().map(|g| g.card).filter(|&c| c < card);
        let hidden: BTreeSet<u32> = lower.filter(|c| !open.contains(c)).collect();
        card - hidden.len() as u32
    }

    /// How `CUDA_VISIBLE_DEVICES` names the GPU with this number.
    fn name(&self, index: u32) -> String {
        match self.all.iter().find(|g| g.index == index) {
            // A process computes on one slice alone, which it may choose among these.
            Some(Gpu { slice: Some(s), .. }) => s.uuid.clone(),
            Some(gpu) => self.visible(gpu.card).to_string(),
            None => index.to_string(),
        }
    }

    fn indices(&self, held: &[Held]) -> BTreeSet<u32> {
        held.iter()
            .filter_map(|h| self.gpu(h.position))
            .map(|g| g.index)
            .collect()
    }

    /// Sets the variables of a task, for the whole job or for the part a step holds. A node
    /// without configured GPUs leaves the user's variables alone.
    pub(crate) fn variables(&self, env: &mut Env, step: Option<&[Held]>) {
        if self.all.is_empty() {
            return;
        }
        for name in VARIABLES {
            env.unset(name);
        }
        let own = step.unwrap_or(&self.held);
        if !self.held.is_empty() {
            env.set("SLURM_JOB_GPUS", join(self.indices(&self.held)));
        }
        if own.is_empty() {
            return;
        }
        let amd = self.all.iter().any(|g| {
            g.file
                .as_ref()
                .is_some_and(|f| f.to_string_lossy().contains("renderD"))
        });
        let name = if amd {
            "ROCR_VISIBLE_DEVICES"
        } else {
            "CUDA_VISIBLE_DEVICES"
        };
        let indices = self.indices(own);
        let names: Vec<String> = indices.iter().map(|&i| self.name(i)).collect();
        env.set(name, names.join(","));
        env.set("SLURM_GPUS_ON_NODE", indices.len().to_string());
        if step.is_some() {
            env.set("SLURM_STEP_GPUS", join(indices));
        }
        let shards: u32 = own.iter().filter(|h| h.shard).map(|h| h.units).sum();
        if shards > 0 {
            env.set("SLURM_SHARDS_ON_NODE", shards.to_string());
        }
    }

    /// The device numbers that the job may not open: those of the devices it does not hold,
    /// GPUs and others, but not what something it holds needs as well.
    pub(crate) fn denied(&self) -> Vec<(u32, u32)> {
        let open: BTreeSet<(u32, u32)> = self.open.iter().filter_map(|f| numbers(f)).collect();
        let files = self.files.iter().filter_map(|f| numbers(f));
        let closed: BTreeSet<(u32, u32)> = files.filter(|n| !open.contains(n)).collect();
        closed.into_iter().collect()
    }
}

/// Major and minor number of a character device file; other files are not fenced.
fn numbers(file: &Path) -> Option<(u32, u32)> {
    let stat = rustix::fs::stat(file).ok()?;
    let device = rustix::fs::FileType::from_raw_mode(stat.st_mode).is_char_device();
    device.then(|| {
        (
            rustix::fs::major(stat.st_rdev),
            rustix::fs::minor(stat.st_rdev),
        )
    })
}

#[cfg(test)]
mod tests;
