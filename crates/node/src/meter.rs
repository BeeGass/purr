//! What the GPUs of this node are doing.
//!
//! The drivers are asked by a program of its own, `purr meter`, because a call into a
//! driver may hang when a card fails. Once a second it writes a few lines and `end`:
//!
//! ```text
//! gpu /dev/nvidia0 memory 97887 used 2338 busy 37 temp 65 clock 2100
//! use /dev/nvidia0 pid 12345 used 1800 busy 30
//! use /dev/nvidia0 pid 12346 used 250 busy 10 sm 16 hbm 37 tensor 5 pcie 12 nvlink 48
//! end
//! ```
//!
//! Memory is in MiB, `busy` is the percentage of the last second in which kernels ran, `clock`
//! the core clock in MHz. The extra activity samples on a `use` line are optional
//! percentages for pairing. A whole-card line can include cumulative energy_mj. A line may lack what the driver cannot tell. A `gpu` line may also
//! say `slowed` (heat or a power limit slows the card down) and `blind` (the driver cannot
//! tell what single processes compute). `--describe` writes once what only a driver knows:
//!
//! ```text
//! gpu /dev/nvidia0 memory 97887 pci 0000:01:00.0
//! slice /dev/nvidia-caps/nvidia-cap12 card /dev/nvidia0 instance /dev/nvidia-caps/nvidia-cap11 uuid MIG-.. memory 4864
//! model /dev/nvidia0 NVIDIA RTX A6000
//! nvlink /dev/nvidia0 /dev/nvidia1 4
//! ```
//!
//! A card that MIG has divided is measured slice by slice, each under the device file of its
//! compute instance, and described by a `slice` line for each; the card itself is described
//! as any other, for where it sits.
//!
//! A site may put a program of its own in the place of this one (`GpuMeter`), so nothing that
//! is read is taken on trust.

mod handle;
mod kernel;
mod nvidia;
mod text;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) use handle::{Meter, describe};
use kernel::Kernel;
use nvidia::Nvidia;

use crate::hardware;

/// Time between two samples.
const PERIOD: Duration = Duration::from_secs(1);
/// Longest line that is read. Nothing that a meter has to say comes close.
const LINE: usize = 4096;
/// Highest clock a line is believed to name, in MHz.
const MOST_MHZ: u64 = 100_000;
/// Time between two looks at how busy a card is.
const GLANCE: Duration = Duration::from_millis(100);

/// One GPU in a sample. Zero stands for what the driver cannot tell.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MeterCard {
    /// Its device file.
    pub(crate) file: PathBuf,
    /// Its memory in MiB.
    pub(crate) mem_mb: u64,
    /// How much of that is in use.
    pub(crate) used_mb: u64,
    /// Percentage of the last second in which kernels ran.
    pub(crate) busy: Option<u8>,
    /// Degrees Celsius.
    pub(crate) temp: u8,
    /// Core clock in MHz.
    pub(crate) clock: u32,
    /// Cumulative energy in millijoules, whole devices only.
    pub(crate) energy_mj: Option<u64>,
    /// Heat or a power limit slows it down.
    pub(crate) slowed: bool,
    /// The driver cannot tell what single processes compute.
    pub(crate) blind: bool,
}

/// What a process does with one GPU.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MeterUse {
    /// The GPU's device file.
    pub(crate) file: PathBuf,
    /// The process.
    pub(crate) pid: u32,
    /// GPU memory it holds in MiB.
    pub(crate) used_mb: u64,
    /// Percentage of the last second in which its kernels ran, if known.
    pub(crate) busy: Option<u8>,
    /// Optional per-process activity percentages reported by a site meter.
    pub(crate) sm: Option<u8>,
    pub(crate) memory: Option<u8>,
    pub(crate) tensor: Option<u8>,
    pub(crate) pcie: Option<u8>,
    pub(crate) nvlink: Option<u8>,
}

/// What a meter said about one second.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MeterSample {
    pub(crate) cards: Vec<MeterCard>,
    pub(crate) uses: Vec<MeterUse>,
}

/// What only a driver knows about one GPU.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Described {
    pub(crate) file: PathBuf,
    pub(crate) model: String,
    pub(crate) mem_mb: u64,
    /// Its PCI address; empty if unknown.
    pub(crate) pci: String,
    /// The other GPUs that it has `NVLink`s to, and how many.
    pub(crate) nvlinks: Vec<(PathBuf, u8)>,
    /// Set for a slice of a card that MIG has divided.
    pub(crate) slice: Option<SliceOf>,
}

/// What a slice is part of.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SliceOf {
    /// The device file of its card.
    pub(crate) card: PathBuf,
    /// That of its GPU instance.
    pub(crate) instance: PathBuf,
    /// Its name for `CUDA_VISIBLE_DEVICES`.
    pub(crate) uuid: String,
}

// --- the program ------------------------------------------------------------------------

/// The `meter` mode of the binary: without arguments it writes a sample every second until
/// nobody reads them any more or its parent is gone.
#[must_use]
pub fn main(args: Vec<String>) -> i32 {
    // A driver can hold us up for good; the daemon's death ends us even then.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort parent-death signal setup
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
    let parent = rustix::process::getppid();
    let describe = match args.as_slice() {
        [] => false,
        [word] if word == "--describe" => true,
        _ => {
            eprintln!("usage: purr meter [--describe]");
            return 1;
        }
    };
    let source = Source::open(Path::new("/dev"), Path::new("/sys"), Path::new("/proc"));
    let done = source.and_then(|mut source| {
        if describe {
            let mut text = String::new();
            source.describe(&mut text);
            io::stdout().lock().write_all(text.as_bytes())
        } else {
            report(&mut source, parent)
        }
    });
    match done {
        Ok(()) => 0,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(e) => {
            eprintln!("purr: error: meter: {e}");
            1
        }
    }
}

/// Writes a sample every second.
fn report(source: &mut Source, parent: Option<rustix::process::Pid>) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let mut text = String::new();
    let mut next = Instant::now();
    while rustix::process::getppid() == parent {
        text.clear();
        source.sample().write(&mut text);
        out.write_all(text.as_bytes())?;
        out.flush()?;
        next = (next + PERIOD).max(Instant::now() + PERIOD / 10);
        source.sleep_until(next);
    }
    Ok(())
}

/// What tells about the GPUs of this machine.
enum Source {
    Nvidia(Nvidia),
    Kernel(Kernel),
    Both(Nvidia, Kernel),
}

/// The number of an NVIDIA device file.
fn minor(file: &Path) -> Option<u32> {
    let name = file.file_name()?.to_str()?;
    name.strip_prefix("nvidia")?.parse().ok()
}

impl Source {
    fn open(dev: &Path, sys: &Path, proc: &Path) -> io::Result<Self> {
        let (cuda, drm): (Vec<_>, Vec<_>) = hardware::gpus_in(dev, sys)
            .into_iter()
            .partition(|f| minor(f).is_some());
        if cuda.is_empty() {
            return Ok(Self::Kernel(Kernel::open(drm, sys, proc)));
        }
        let driver = Nvidia::open(cuda, dev, proc)?;
        if drm.is_empty() {
            return Ok(Self::Nvidia(driver));
        }
        Ok(Self::Both(driver, Kernel::open(drm, sys, proc)))
    }

    fn sample(&mut self) -> MeterSample {
        match self {
            Self::Nvidia(nvidia) => nvidia.sample(),
            Self::Kernel(kernel) => kernel.sample(Instant::now()),
            Self::Both(driver, kernel) => {
                let mut data = driver.sample();
                let more = kernel.sample(Instant::now());
                data.cards.extend(more.cards);
                data.uses.extend(more.uses);
                data
            }
        }
    }

    /// Sleeps until the next sample is due. The kernel says how busy a card is only for a
    /// moment, so it is asked again and again meanwhile.
    fn sleep_until(&mut self, next: Instant) {
        loop {
            let left = next.saturating_duration_since(Instant::now());
            match self {
                Self::Kernel(kernel) | Self::Both(_, kernel) if left > GLANCE => {
                    std::thread::sleep(GLANCE);
                    kernel.glance();
                }
                Self::Nvidia(_) | Self::Kernel(_) | Self::Both(..) => {
                    return std::thread::sleep(left);
                }
            }
        }
    }

    fn describe(&self, out: &mut String) {
        match self {
            Self::Nvidia(nvidia) => nvidia.describe(out),
            Self::Kernel(kernel) => kernel.describe(out),
            Self::Both(driver, kernel) => {
                driver.describe(out);
                kernel.describe(out);
            }
        }
    }
}
