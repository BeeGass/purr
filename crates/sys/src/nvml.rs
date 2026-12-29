//! The few functions of NVIDIA's management library that are needed to watch GPUs, loaded at
//! run time so that nothing has to be installed where there is none. Signatures and layouts
//! are those of the published `nvml.h`.

use std::collections::BTreeMap;
use std::ffi::{CStr, c_void};
use std::io;

type Device = *mut c_void;
type Status = libc::c_int;
const SUCCESS: Status = 0;
const NOT_FOUND: Status = 6;
const TOO_SMALL: Status = 7;

/// In [`Nvml::clock_reasons`]: the software power cap holds the clocks down. The driver says
/// so now and then even of a GPU that does nothing.
pub const POWER_CAP: u64 = 0x4;
/// In [`Nvml::clock_reasons`]: heat or the power supply slow the clocks down.
pub const SLOWDOWN: u64 = 0x8 | 0x20 | 0x40 | 0x80;

type Call = unsafe extern "C" fn() -> Status;
type Count = unsafe extern "C" fn(*mut u32) -> Status;
type ByIndex = unsafe extern "C" fn(u32, *mut Device) -> Status;
/// Functions that answer with one value.
type Answer<T> = unsafe extern "C" fn(Device, *mut T) -> Status;
type Processes = unsafe extern "C" fn(Device, *mut u32, *mut Process) -> Status;
type Samples = unsafe extern "C" fn(Device, *mut Sample, *mut u32, u64) -> Status;
type TemperatureOf = unsafe extern "C" fn(Device, u32, *mut u32) -> Status;
type NameOf = unsafe extern "C" fn(Device, *mut u8, u32) -> Status;
type ModeOf = unsafe extern "C" fn(Device, *mut u32, *mut u32) -> Status;
type LinkState = unsafe extern "C" fn(Device, u32, *mut u32) -> Status;
type LinkPci = unsafe extern "C" fn(Device, u32, *mut Pci) -> Status;
type HandleOf = unsafe extern "C" fn(Device, u32, *mut Device) -> Status;

/// More slices than any GPU is divided into.
const MOST_SLICES: u32 = 64;

/// What finding the slices of a divided GPU takes; a driver without all of it has none.
#[derive(Clone, Copy, Debug)]
struct Mig {
    most: Answer<u32>,
    by_index: HandleOf,
    gpu_instance: Answer<u32>,
    compute_instance: Answer<u32>,
    uuid: NameOf,
    name: NameOf,
}

/// `nvmlMemory_t`.
#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

/// `nvmlProcessInfo_t`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Process {
    pid: u32,
    used: u64,
    gpu_instance: u32,
    compute_instance: u32,
}

/// `nvmlUtilization_t`.
#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: u32,
    memory: u32,
}

/// `nvmlProcessUtilizationSample_t`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Sample {
    pid: u32,
    time_us: u64,
    sm: u32,
    memory: u32,
    encoder: u32,
    decoder: u32,
}

/// `nvmlPciInfo_t`.
#[repr(C)]
#[derive(Default)]
struct Pci {
    legacy_bus_id: [u8; 16],
    domain: u32,
    bus: u32,
    device: u32,
    device_id: u32,
    subsystem: u32,
    bus_id: [u8; 32],
}

/// The name that the kernel gives the device, as in `/sys/bus/pci/devices`.
fn address(pci: &Pci) -> String {
    format!("{:04x}:{:02x}:{:02x}.0", pci.domain, pci.bus, pci.device)
}

/// One GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gpu {
    /// The minor number of its device file: `/dev/nvidia<minor>`.
    pub minor: u32,
    /// Its memory in bytes.
    pub memory: u64,
}

/// A part of a GPU that MIG has divided: a compute instance within a GPU instance.
#[derive(Clone, Debug)]
pub struct Slice {
    device: Device,
    /// Its name for `CUDA_VISIBLE_DEVICES`: `MIG-` and a UUID.
    pub uuid: String,
    /// What the driver calls it, such as `NVIDIA A100-SXM4-40GB MIG 1g.5gb`.
    pub name: String,
    /// Its memory in bytes.
    pub memory: u64,
    /// The number of its GPU instance.
    pub gpu_instance: u32,
    /// The number of its compute instance within that.
    pub compute_instance: u32,
}

/// What a process computed on a GPU, as one measurement of the driver has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Computed {
    /// The process.
    pub pid: u32,
    /// When it was measured, in microseconds since the epoch.
    pub time_us: u64,
    /// Percentage of the driver's sampling period in which its kernels ran.
    pub busy: u32,
    /// Device-memory activity from the same process sample.
    pub memory: u32,
}

/// The other end of an active `NVLink`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// Its PCI address.
    pub peer: String,
    /// It is a switch, which leads to every other GPU on it.
    pub switch: bool,
}

/// The loaded library. Only the functions that have always been used here must be there.
#[derive(Debug)]
pub struct Nvml {
    devices: Vec<(Device, Gpu)>,
    memory: Answer<Memory>,
    processes: Processes,
    shutdown: Call,
    graphics: Option<Processes>,
    utilization: Option<Answer<Utilization>>,
    energy_mj: Option<Answer<u64>>,
    samples: Option<Samples>,
    temperature: Option<TemperatureOf>,
    clock: Option<TemperatureOf>,
    reasons: Option<Answer<u64>>,
    name: Option<NameOf>,
    pci: Option<Answer<Pci>>,
    index: Option<Answer<u32>>,
    mig: Option<ModeOf>,
    slicing: Option<Mig>,
    link_state: Option<LinkState>,
    link_pci: Option<LinkPci>,
    link_kind: Option<LinkState>,
}

/// Looks up a function.
fn symbol(library: *mut c_void, name: &CStr) -> io::Result<*mut c_void> {
    // SAFETY: a handle from `dlopen` and a NUL-terminated name.
    let found = unsafe { libc::dlsym(library, name.as_ptr()) };
    if found.is_null() {
        let text = format!("libnvidia-ml lacks {}", name.to_string_lossy());
        return Err(io::Error::new(io::ErrorKind::Unsupported, text));
    }
    Ok(found)
}

macro_rules! function {
    ($library:expr, $name:literal, $type:ty) => {{
        let address = symbol($library, $name)?;
        // SAFETY: the signature is the one of this function in NVIDIA's `nvml.h`.
        unsafe { std::mem::transmute::<*mut c_void, $type>(address) }
    }};
}

/// A function that not every driver has, under the first of its names that this one knows.
macro_rules! optional {
    ($library:expr, $type:ty, $($name:literal),+) => {{
        let address = [$($name),+].into_iter().find_map(|n| symbol($library, n).ok());
        // SAFETY: each name is a function of `nvml.h` with this signature.
        address.map(|a| unsafe { std::mem::transmute::<*mut c_void, $type>(a) })
    }};
}

fn check(status: Status) -> io::Result<()> {
    if status == SUCCESS {
        return Ok(());
    }
    Err(io::Error::other(format!("NVML call failed with {status}")))
}

/// All processes that `function` lists, or none if it does not answer.
fn list(function: Processes, device: Device) -> Option<Vec<Process>> {
    let mut list = vec![Process::default(); 64];
    loop {
        let mut n = list.len() as u32;
        // SAFETY: the list has room for `n` entries and the handle is from `load`.
        let status = unsafe { function(device, &raw mut n, list.as_mut_ptr()) };
        match status {
            SUCCESS => {
                list.truncate(n as usize);
                return Some(list);
            }
            TOO_SMALL if list.len() < 1 << 20 => list.resize(list.len() * 4, Process::default()),
            _ => return None,
        }
    }
}

/// The text that a function writes about a device.
fn text(function: NameOf, device: Device) -> Option<String> {
    let mut text = [0_u8; 96];
    // SAFETY: a handle of a device and a buffer that is as long as said.
    let status = unsafe { function(device, text.as_mut_ptr(), text.len() as u32) };
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    (status == SUCCESS).then(|| String::from_utf8_lossy(&text[..end]).into_owned())
}

/// The memory of each process. One that computes and draws is in both lists, each time with
/// all of its memory, so only what it holds in different GPU instances is added up.
fn merge<'a>(entries: impl Iterator<Item = &'a Process>) -> Vec<(u32, Option<u64>)> {
    let mut instances: BTreeMap<(u32, u32, u32), Option<u64>> = BTreeMap::new();
    for p in entries {
        // All ones means that the driver cannot tell.
        let used = (p.used != u64::MAX).then_some(p.used);
        let most = instances
            .entry((p.pid, p.gpu_instance, p.compute_instance))
            .or_default();
        *most = (*most).max(used);
    }
    let mut processes: BTreeMap<u32, Option<u64>> = BTreeMap::new();
    for ((pid, ..), used) in instances {
        let sum = processes.entry(pid).or_default();
        *sum = match (*sum, used) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        };
    }
    processes.into_iter().collect()
}

impl Nvml {
    /// Loads and starts the library.
    ///
    /// # Errors
    /// If there is no NVIDIA driver on this machine.
    pub fn load() -> io::Result<Self> {
        // SAFETY: loading NVIDIA's library runs its initialisers, which are safe to run.
        let library = unsafe { libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_NOW) };
        if library.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "libnvidia-ml.so.1 cannot be loaded",
            ));
        }
        let init = function!(library, c"nvmlInit_v2", Call);
        let shutdown = function!(library, c"nvmlShutdown", Call);
        let count = function!(library, c"nvmlDeviceGetCount_v2", Count);
        let by_index = function!(library, c"nvmlDeviceGetHandleByIndex_v2", ByIndex);
        let minor_of = function!(library, c"nvmlDeviceGetMinorNumber", Answer<u32>);
        let memory = function!(library, c"nvmlDeviceGetMemoryInfo", Answer<Memory>);
        let processes = symbol(library, c"nvmlDeviceGetComputeRunningProcesses_v3")
            .or_else(|_| symbol(library, c"nvmlDeviceGetComputeRunningProcesses_v2"))?;
        // SAFETY: both versions have this signature and this structure layout.
        let processes = unsafe { std::mem::transmute::<*mut c_void, Processes>(processes) };
        let graphics = optional!(
            library,
            Processes,
            c"nvmlDeviceGetGraphicsRunningProcesses_v3",
            c"nvmlDeviceGetGraphicsRunningProcesses_v2"
        );
        // SAFETY: the first call, as the library requires.
        check(unsafe { init() })?;
        let mut loaded = Self {
            devices: Vec::new(),
            memory,
            processes,
            shutdown,
            graphics,
            utilization: optional!(
                library,
                Answer<Utilization>,
                c"nvmlDeviceGetUtilizationRates"
            ),
            samples: optional!(library, Samples, c"nvmlDeviceGetProcessUtilization"),
            energy_mj: optional!(library, Answer<u64>, c"nvmlDeviceGetTotalEnergyConsumption"),
            temperature: optional!(library, TemperatureOf, c"nvmlDeviceGetTemperature"),
            clock: optional!(library, TemperatureOf, c"nvmlDeviceGetClockInfo"),
            reasons: optional!(
                library,
                Answer<u64>,
                c"nvmlDeviceGetCurrentClocksEventReasons",
                c"nvmlDeviceGetCurrentClocksThrottleReasons"
            ),
            name: optional!(library, NameOf, c"nvmlDeviceGetName"),
            pci: optional!(library, Answer<Pci>, c"nvmlDeviceGetPciInfo_v3"),
            index: optional!(library, Answer<u32>, c"nvmlDeviceGetIndex"),
            mig: optional!(library, ModeOf, c"nvmlDeviceGetMigMode"),
            slicing: Self::slicing(library),
            link_state: optional!(library, LinkState, c"nvmlDeviceGetNvLinkState"),
            link_pci: optional!(library, LinkPci, c"nvmlDeviceGetNvLinkRemotePciInfo_v2"),
            link_kind: optional!(library, LinkState, c"nvmlDeviceGetNvLinkRemoteDeviceType"),
        };
        let mut n = 0;
        // SAFETY: a valid place for the count.
        check(unsafe { count(&raw mut n) })?;
        for index in 0..n {
            let mut device: Device = std::ptr::null_mut();
            // SAFETY: a valid place for the handle.
            if unsafe { by_index(index, &raw mut device) } != SUCCESS {
                continue;
            }
            // A GPU that has failed is left out, not the others with it.
            let (mut minor, mut total) = (0, Memory::default());
            // SAFETY: a handle just obtained and a valid place for the number.
            let numbered = unsafe { minor_of(device, &raw mut minor) };
            // SAFETY: the same handle and a structure of the expected layout.
            let sized = unsafe { memory(device, &raw mut total) };
            if numbered == SUCCESS && sized == SUCCESS {
                let gpu = Gpu {
                    minor,
                    memory: total.total,
                };
                loaded.devices.push((device, gpu));
            }
        }
        Ok(loaded)
    }

    fn slicing(library: *mut c_void) -> Option<Mig> {
        Some(Mig {
            most: optional!(library, Answer<u32>, c"nvmlDeviceGetMaxMigDeviceCount")?,
            by_index: optional!(library, HandleOf, c"nvmlDeviceGetMigDeviceHandleByIndex")?,
            gpu_instance: optional!(library, Answer<u32>, c"nvmlDeviceGetGpuInstanceId")?,
            compute_instance: optional!(library, Answer<u32>, c"nvmlDeviceGetComputeInstanceId")?,
            uuid: optional!(library, NameOf, c"nvmlDeviceGetUUID")?,
            name: optional!(library, NameOf, c"nvmlDeviceGetName")?,
        })
    }

    /// The GPUs of the machine.
    pub fn gpus(&self) -> impl Iterator<Item = Gpu> + '_ {
        self.devices.iter().map(|(_, gpu)| *gpu)
    }

    fn device(&self, gpu: Gpu) -> Option<Device> {
        let found = self.devices.iter().find(|(_, g)| g.minor == gpu.minor);
        found.map(|(device, _)| *device)
    }

    fn ask<T: Default>(&self, gpu: Gpu, question: Option<Answer<T>>) -> Option<T> {
        let (function, device) = (question?, self.device(gpu)?);
        let mut answer = T::default();
        // SAFETY: the handle is from `load`, and the place is of the type that the signature
        // of the function says it writes.
        let status = unsafe { function(device, &raw mut answer) };
        (status == SUCCESS).then_some(answer)
    }

    /// Memory in use in bytes, including what the driver keeps for itself.
    #[must_use]
    pub fn memory_used(&self, gpu: Gpu) -> Option<u64> {
        self.ask(gpu, Some(self.memory)).map(|m| m.used)
    }

    /// Percentage of the driver's sampling period in which any kernel ran.
    #[must_use]
    pub fn utilization(&self, gpu: Gpu) -> Option<u32> {
        self.ask(gpu, self.utilization).map(|u| u.gpu)
    }

    /// Cumulative whole-card energy in millijoules, when supported by the driver.
    #[must_use]
    pub fn energy_mj(&self, gpu: Gpu) -> Option<u64> {
        self.ask(gpu, self.energy_mj)
    }

    /// Why the clocks are held down: see [`POWER_CAP`] and [`SLOWDOWN`].
    #[must_use]
    pub fn clock_reasons(&self, gpu: Gpu) -> Option<u64> {
        self.ask(gpu, self.reasons)
    }

    /// Where the GPU sits on the PCI bus, as the kernel names it.
    #[must_use]
    pub fn pci_address(&self, gpu: Gpu) -> Option<String> {
        self.ask(gpu, self.pci).map(|p| address(&p))
    }

    /// Current clock of the shader processors in MHz.
    #[must_use]
    pub fn clock(&self, gpu: Gpu) -> Option<u32> {
        let (function, device) = (self.clock?, self.device(gpu)?);
        let mut mhz = 0;
        // SAFETY: a handle from `load`; clock 1 is that of the shader processors
        // (`NVML_CLOCK_SM`), and the function has the same shape as the temperature one.
        let status = unsafe { function(device, 1, &raw mut mhz) };
        (status == SUCCESS).then_some(mhz)
    }

    /// Degrees Celsius of the GPU itself.
    #[must_use]
    pub fn temperature(&self, gpu: Gpu) -> Option<u32> {
        let (function, device) = (self.temperature?, self.device(gpu)?);
        let mut degrees = 0;
        // SAFETY: a handle from `load`; sensor 0 is the GPU die.
        let status = unsafe { function(device, 0, &raw mut degrees) };
        (status == SUCCESS).then_some(degrees)
    }

    /// What the GPU calls itself.
    #[must_use]
    pub fn name(&self, gpu: Gpu) -> Option<String> {
        text(self.name?, self.device(gpu)?)
    }

    /// The processes with a compute or graphics context on the GPU, each once, with the
    /// memory it holds in bytes where the driver can tell. `None` if the driver does not
    /// answer.
    #[must_use]
    pub fn processes(&self, gpu: Gpu) -> Option<Vec<(u32, Option<u64>)>> {
        self.processes_of(self.device(gpu)?)
    }

    fn processes_of(&self, device: Device) -> Option<Vec<(u32, Option<u64>)>> {
        let compute = list(self.processes, device)?;
        let graphics = self.graphics.and_then(|f| list(f, device));
        Some(merge(compute.iter().chain(graphics.iter().flatten())))
    }

    /// The slices of a GPU that MIG has divided; none where it has not, or where the driver
    /// cannot tell.
    #[must_use]
    pub fn slices(&self, gpu: Gpu) -> Vec<Slice> {
        let (Some(mig), Some(device)) = (self.slicing, self.device(gpu)) else {
            return Vec::new();
        };
        let mut most = 0;
        // SAFETY: a handle from `load` and a valid place for the count.
        let counted = unsafe { (mig.most)(device, &raw mut most) };
        if !self.divided(device) || counted != SUCCESS {
            return Vec::new();
        }
        // The places of slices that do not exist answer that there is nothing.
        let places = 0..most.min(MOST_SLICES);
        places
            .filter_map(|i| self.slice(mig, device, i).ok().flatten())
            .collect()
    }

    /// Exact inventory for a privileged layout change. Unlike best-effort
    /// monitoring, never interpret a failed query as an empty device.
    /// Return the physical card, current management index and MIG devices.
    /// A management index need not match the kernel device minor.
    ///
    /// # Errors
    /// Returns an error if MIG symbols or inventory queries are unavailable,
    /// `uuid` does not uniquely match a GPU, MIG is not stably enabled, active
    /// processes are present, or any slice descriptor is incomplete.
    pub fn idle_mig(&self, uuid: &str) -> io::Result<(Gpu, u32, Vec<Slice>)> {
        let missing = || io::Error::other("MIG inventory is unavailable or ambiguous");
        let mig = self.slicing.ok_or_else(missing)?;
        let mut cards = self
            .devices
            .iter()
            .filter(|(d, _)| text(mig.uuid, *d).as_deref() == Some(uuid));
        let &(parent, gpu) = cards.next().ok_or_else(missing)?;
        if cards.next().is_some()
            || self
                .devices
                .iter()
                .filter(|(_, g)| g.minor == gpu.minor)
                .count()
                != 1
        {
            return Err(missing());
        }
        let ordinal = self.ask(gpu, self.index).ok_or_else(missing)?;
        let mode = self.mig.ok_or_else(missing)?;
        let (mut current, mut pending) = (0, 0);
        // SAFETY: the device and function are from load and the two
        // distinct output pointers hold initialized mode values.
        check(unsafe { mode(parent, &raw mut current, &raw mut pending) })?;
        if (current, pending) != (1, 1) {
            return Err(io::Error::other(
                "MIG must already be enabled without a pending change",
            ));
        }
        for query in [self.processes, self.graphics.ok_or_else(missing)?] {
            if !list(query, parent).ok_or_else(missing)?.is_empty() {
                return Err(io::Error::other("the MIG board has active processes"));
            }
        }
        let mut count = 0;
        // SAFETY: the handle is from load and the output is a valid u32.
        check(unsafe { (mig.most)(parent, &raw mut count) })?;
        if !(1..=MOST_SLICES).contains(&count) {
            return Err(missing());
        }
        let mut slices = Vec::new();
        for index in 0..count {
            if let Some(slice) = self.slice(mig, parent, index)? {
                slices.push(slice);
            }
        }
        Ok((gpu, ordinal, slices))
    }

    fn slice(&self, mig: Mig, parent: Device, place: u32) -> io::Result<Option<Slice>> {
        let mut device: Device = std::ptr::null_mut();
        // SAFETY: a handle from `load` and a valid place for the handle of the slice.
        let found = unsafe { (mig.by_index)(parent, place, &raw mut device) };
        if found == NOT_FOUND {
            return Ok(None);
        }
        check(found)?;
        if device.is_null() {
            return Err(io::Error::other("missing MIG device handle"));
        }
        self.describe_slice(mig, device)
            .map(Some)
            .ok_or_else(|| io::Error::other("incomplete MIG device descriptor"))
    }

    fn describe_slice(&self, mig: Mig, device: Device) -> Option<Slice> {
        let number = |function: Answer<u32>| {
            let mut n = 0;
            // SAFETY: the handle just obtained and a valid place for the number.
            let status = unsafe { function(device, &raw mut n) };
            (status == SUCCESS).then_some(n)
        };
        let mut memory = Memory::default();
        // SAFETY: the same handle and a structure of the expected layout.
        let sized = unsafe { (self.memory)(device, &raw mut memory) };
        if sized != SUCCESS {
            return None;
        }
        Some(Slice {
            device,
            uuid: text(mig.uuid, device)?,
            name: text(mig.name, device)?,
            memory: memory.total,
            gpu_instance: number(mig.gpu_instance)?,
            compute_instance: number(mig.compute_instance)?,
        })
    }

    /// Memory in use on a slice in bytes.
    #[must_use]
    pub fn slice_used(&self, slice: &Slice) -> Option<u64> {
        let mut memory = Memory::default();
        // SAFETY: a handle of a slice from `slices` and a structure of the expected layout.
        let status = unsafe { (self.memory)(slice.device, &raw mut memory) };
        (status == SUCCESS).then_some(memory.used)
    }

    /// The processes on a slice, as [`Nvml::processes`] has those of a GPU.
    #[must_use]
    pub fn slice_processes(&self, slice: &Slice) -> Option<Vec<(u32, Option<u64>)>> {
        self.processes_of(slice.device)
    }

    /// True if the GPU is divided by MIG, which hides what single processes compute.
    fn divided(&self, device: Device) -> bool {
        let (mut current, mut pending) = (0, 0);
        self.mig.is_some_and(|function| {
            // SAFETY: a handle from `load` and two valid places for the modes.
            let status = unsafe { function(device, &raw mut current, &raw mut pending) };
            status == SUCCESS && current == 1
        })
    }

    /// The measurements of single processes after `since_us`. A process that computed is in
    /// them at least once; one that did nothing may or may not be. `None` if the driver cannot
    /// tell what single processes compute.
    #[must_use]
    pub fn computed(&self, gpu: Gpu, since_us: u64) -> Option<Vec<Computed>> {
        let (function, device) = (self.samples?, self.device(gpu)?);
        if self.divided(device) {
            return None;
        }
        let mut list = vec![Sample::default(); 128];
        loop {
            let mut n = list.len() as u32;
            // SAFETY: the list has room for `n` entries and the handle is from `load`.
            let status = unsafe { function(device, list.as_mut_ptr(), &raw mut n, since_us) };
            match status {
                SUCCESS => list.truncate(n as usize),
                NOT_FOUND => list.clear(),
                TOO_SMALL if list.len() < 1 << 16 => {
                    list.resize(list.len() * 4, Sample::default());
                    continue;
                }
                _ => return None,
            }
            let computed = list.iter().map(|s| Computed {
                pid: s.pid,
                time_us: s.time_us,
                busy: s.sm,
                memory: s.memory,
            });
            return Some(computed.collect());
        }
    }

    /// The active `NVLink`s of the GPU.
    #[must_use]
    pub fn links(&self, gpu: Gpu) -> Vec<Link> {
        let (Some(state), Some(remote), Some(device)) =
            (self.link_state, self.link_pci, self.device(gpu))
        else {
            return Vec::new();
        };
        // `NVML_NVLINK_MAX_LINKS`; a link that the device does not have is refused.
        let links = (0..36).filter_map(|link| {
            let mut on = 0;
            // SAFETY: a handle from `load` and a valid place for the state.
            if unsafe { state(device, link, &raw mut on) } != SUCCESS || on != 1 {
                return None;
            }
            let mut pci = Pci::default();
            // SAFETY: the same handle and a structure of the expected layout.
            if unsafe { remote(device, link, &raw mut pci) } != SUCCESS {
                return None;
            }
            let switch = self.link_kind.is_some_and(|function| {
                let mut kind = 0;
                // SAFETY: the same handle and a valid place for the kind.
                let status = unsafe { function(device, link, &raw mut kind) };
                status == SUCCESS && kind == 2
            });
            Some(Link {
                peer: address(&pci),
                switch,
            })
        });
        links.collect()
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        // SAFETY: `load` initialised the library and nothing uses it any more.
        unsafe { (self.shutdown)() };
    }
}

#[cfg(test)]
mod tests;
