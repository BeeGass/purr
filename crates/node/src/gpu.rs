//! Which GPUs of a node a job or a step holds, and what it must not open.
//!
//! The configuration numbers a node's devices by position; `DeviceAlloc` refers to those
//! positions. A position names its device file, or else the next GPU found on the machine.
//! A slice of a GPU that MIG has divided is a GPU of its own, with the file of its compute
//! instance.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use purr_core::binding::Gpu as Binding;
use purr_core::cluster::DeviceConfig;
use purr_core::job::DeviceAlloc;
use serde::{Deserialize, Serialize};

use crate::env::Env;
use crate::hardware::Topology;
use crate::proto::HeldCard;

mod sockets;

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
    /// Driver-specific ordinal. CUDA and ROCm each start at zero.
    card: u32,
    amd: bool,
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

pub(crate) const VARIABLES: [&str; 6] = [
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
                let is_amd = |p: &Path| {
                    p.file_name()
                        .is_some_and(|n| n.as_encoded_bytes().starts_with(b"renderD"))
                };
                let amd = card.is_some_and(is_amd);
                let card = card.and_then(|card| {
                    cards
                        .iter()
                        .filter(|c| is_amd(c) == amd)
                        .position(|c| *c == card)
                });
                let preceding = devices[..position]
                    .iter()
                    .filter(|d| {
                        d.kind == "gpu"
                            && d.file.as_deref().is_some_and(|f| is_amd(Path::new(f))) == amd
                    })
                    .count();
                Gpu {
                    position: position as u16,
                    index: number.unwrap_or(nth) as u32,
                    card: card.unwrap_or(preceding) as u32,
                    amd,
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

    /// If this node schedules verbs devices as file-backed resources, an
    /// HCA hint may only name one held by the job. An unresolved uverbs
    /// mapping never widens a restricted allocation.
    pub(crate) fn allocated_hcas(&self, sys: &Path) -> Option<BTreeSet<String>> {
        fn verbs(device: &Path) -> Option<&str> {
            if device.parent()? != Path::new("/dev/infiniband") {
                return None;
            }
            let file = device.file_name()?.to_str()?;
            let number = file.strip_prefix("uverbs")?;
            (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(file)
        }
        if !self.files.iter().any(|p| verbs(p).is_some()) {
            return None;
        }
        let base = sys.join("class/infiniband_verbs");
        Some(
            self.open
                .iter()
                .filter_map(|f| verbs(f))
                .filter_map(|id| crate::hardware::text(&base.join(id).join("ibdev")))
                .collect(),
        )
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

    /// Whole GPUs cannot be shared by non-overlapping steps. Shards can be.
    /// Inherit all shards for an unspecified GRES request, even when the job
    /// holds no whole card. An explicit zero hides them.
    pub(crate) fn pick(
        &self,
        count: usize,
        shards: Option<u32>,
        used: &BTreeSet<u16>,
    ) -> Option<Vec<Held>> {
        let whole = self
            .held
            .iter()
            .filter(|h| !h.shard && !used.contains(&h.position));
        let mut held: Vec<_> = whole.take(count).copied().collect();
        if held.len() != count {
            return None;
        }
        let mut left = shards;
        for h in self.held.iter().filter(|h| h.shard) {
            let units = left.map_or(h.units, |n| n.min(h.units));
            if units != 0 {
                held.push(Held { units, ..*h });
            }
            left = left.map(|n| n - units);
        }
        left.is_none_or(|n| n == 0).then_some(held)
    }

    fn gpu(&self, position: u16) -> Option<&Gpu> {
        self.all.iter().find(|g| g.position == position)
    }

    /// The number of a card as the programs of the job count: they cannot open a card of
    /// which they hold nothing.
    fn visible(&self, gpu: &Gpu) -> u32 {
        let card = gpu.card;
        if !self.fenced {
            return card;
        }
        let held = |g: &&Gpu| self.held.iter().any(|h| h.position == g.position);
        let family = self.all.iter().filter(|g| g.amd == gpu.amd);
        let open: BTreeSet<u32> = family.clone().filter(held).map(|g| g.card).collect();
        let lower = family.map(|g| g.card).filter(|&c| c < card);
        let hidden: BTreeSet<u32> = lower.filter(|c| !open.contains(c)).collect();
        card - hidden.len() as u32
    }

    /// How `CUDA_VISIBLE_DEVICES` names the GPU with this number.
    fn mask(&self, ids: &[u32]) -> Visibility {
        let mut cuda = Vec::new();
        let mut rocr = Vec::new();
        let mut positions = Vec::new();
        for &id in ids {
            if let Some(gpu) = self.all.iter().find(|g| g.index == id) {
                positions.push(gpu.position);
                let name = gpu
                    .slice
                    .as_ref()
                    .map_or_else(|| self.visible(gpu).to_string(), |s| s.uuid.clone());
                if gpu.amd {
                    rocr.push(name);
                } else {
                    cuda.push(name);
                }
            }
        }
        Visibility {
            positions,
            cuda: self.all.iter().any(|g| !g.amd).then(|| cuda.join(",")),
            rocr: self.all.iter().any(|g| g.amd).then(|| rocr.join(",")),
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
            // Unsetting a driver's mask would give the task its default view
            // of every GPU permitted by the job's device fence.
            if step.is_some() {
                env.set("CUDA_VISIBLE_DEVICES", "");
                env.set("ROCR_VISIBLE_DEVICES", "");
            }
            return;
        }
        let indices = self.indices(own);
        self.mask(&indices.iter().copied().collect::<Vec<_>>())
            .apply(env);
        env.set("SLURM_GPUS_ON_NODE", indices.len().to_string());
        if step.is_some() {
            env.set("SLURM_STEP_GPUS", join(indices));
        }
        let shards: u32 = own.iter().filter(|h| h.shard).map(|h| h.units).sum();
        if shards > 0 {
            env.set("SLURM_SHARDS_ON_NODE", shards.to_string());
        }
    }

    /// Resolve every rank before launching the first. Explicit IDs are physical
    /// unless a device fence makes them relative to the job (not the step).
    /// The returned strings are the driver's names, including UUIDs for MIG.
    pub(crate) fn bindings(
        &self,
        step: &[Held],
        how: &Binding,
        topology: &Topology,
        cpus: &[&[usize]],
    ) -> Result<Vec<Visibility>, String> {
        let job = self.indices(&self.held);
        let own = self.indices(step);
        let ids: Vec<_> = job.iter().copied().collect();
        let available: Vec<_> = job.intersection(&own).copied().collect();
        let mut used = vec![0_u32; available.len()];
        let mut names = Vec::new();
        let near: Vec<_> = available
            .iter()
            .map(|id| {
                self.all
                    .iter()
                    .find(|g| g.index == *id)
                    .and_then(|g| g.file.as_ref())
                    .and_then(|file| topology.near_gpus.get(file))
            })
            .collect();

        for (rank, task) in cpus.iter().enumerate() {
            let local =
                |i: usize| near[i].is_some_and(|near| task.iter().any(|cpu| near.contains(cpu)));
            let mut selected = Vec::new();
            match how {
                Binding::None => selected.clone_from(&available),
                Binding::Listed(list) => {
                    for &id in list.at(rank as u32) {
                        let index = if self.fenced {
                            ids.get(id).copied()
                        } else {
                            u32::try_from(id).ok()
                        };
                        let Some(index) = index.filter(|i| available.binary_search(i).is_ok())
                        else {
                            return Err(format!("GPU {id} is outside of the step's allocation"));
                        };
                        selected.push(index);
                    }
                }
                Binding::Closest => {
                    for (i, &id) in available.iter().enumerate() {
                        if local(i) {
                            selected.push(id);
                        }
                    }
                    // When the kernel reports no local device, they are tied.
                    if selected.is_empty() {
                        selected.clone_from(&available);
                    }
                }
                Binding::Single(group) => {
                    // Prefer a local device with room, filling it in rank order.
                    // When every group is full a new round starts.
                    let best =
                        (0..available.len()).min_by_key(|&i| (used[i] / group, !local(i), i));
                    if let Some(i) = best {
                        selected.push(available[i]);
                        used[i] += 1;
                    }
                }
                Binding::PerTask(count) => {
                    let mut free: Vec<_> = (0..available.len()).filter(|&i| used[i] == 0).collect();
                    if free.len() < *count as usize {
                        return Err(format!("not enough GPUs in this step for {count} per task"));
                    }
                    free.sort_by_key(|&i| !local(i));
                    for i in free.into_iter().take(*count as usize) {
                        selected.push(available[i]);
                        used[i] = 1;
                    }
                }
            }
            if selected.is_empty() && *how != Binding::None {
                return Err("GPU binding needs a GPU in the step's allocation".to_owned());
            }
            names.push(self.mask(&selected));
        }
        Ok(names)
    }

    /// Original device paths behind this task's effective driver mask.
    /// Compare device identities even when two drivers both name a card 0.
    pub(crate) fn bound_files(&self, held: &[Held], visible: Option<&Visibility>) -> Vec<&str> {
        self.all
            .iter()
            .filter(|gpu| {
                let assigned = |list: &[Held]| list.iter().any(|h| h.position == gpu.position);
                assigned(&self.held)
                    && assigned(held)
                    && visible.is_none_or(|mask| mask.positions.contains(&gpu.position))
            })
            .filter_map(|gpu| gpu.file.as_deref()?.to_str())
            .collect()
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

/// Keep the selected positions alongside the masks. Different runtimes
/// can use the same ordinal for different physical paths.
#[derive(Clone, Debug)]
pub(crate) struct Visibility {
    positions: Vec<u16>,
    cuda: Option<String>,
    rocr: Option<String>,
}

impl Visibility {
    pub(crate) fn apply(&self, env: &mut Env) {
        if let Some(mask) = &self.cuda {
            env.set("CUDA_VISIBLE_DEVICES", mask);
        }
        if let Some(mask) = &self.rocr {
            env.set("ROCR_VISIBLE_DEVICES", mask);
        }
    }
    pub(crate) fn describe(&self) -> String {
        match (&self.cuda, &self.rocr) {
            (Some(c), Some(r)) => format!("CUDA={c} ROCr={r}"),
            (Some(v), None) | (None, Some(v)) => v.clone(),
            _ => String::new(),
        }
    }
}

/// Major and minor number of a character device file; other files are not fenced.
pub(crate) fn numbers(file: &Path) -> Option<(u32, u32)> {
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
