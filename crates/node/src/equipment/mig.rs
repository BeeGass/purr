//! Privileged adapter for already MIG-enabled physical boards. The
//! hardware-profile transaction supplies the generation and owns the spool
//! lock. The manager keeps a separate, durable per-board instance ledger.

mod nvidia;
#[cfg(test)]
mod tests;
mod transaction;

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use purr_core::equipment::name;
use purr_core::ids::Run;
use serde::{Deserialize, Serialize};

use super::driver::Device;
use super::guard::{self, spool_directory, trusted};

use nvidia::Nvidia;
use transaction::{Generation, Manager};

/// A retained GI need not be in the logical GRES inventory at all. Fence
/// the entire capability major, including nodes created after submission.
pub(crate) fn fence(
    group: std::os::fd::BorrowedFd<'_>,
    slices: &[crate::gpu::Slice],
) -> io::Result<()> {
    if !slices
        .iter()
        .any(|s| s.file.starts_with("/dev/nvidia-caps"))
    {
        return Ok(());
    }
    let major = nvidia::major(&fs::read_to_string("/proc/devices")?, "nvidia-caps")?;
    let mut allowed = Vec::new();
    for path in slices.iter().flat_map(|s| [&s.file, &s.instance]) {
        let Some((card, minor)) = crate::gpu::numbers(path) else {
            return Err(invalid("missing managed MIG capability"));
        };
        if card != major {
            return Err(invalid("wrong managed MIG capability major"));
        }
        allowed.push(minor);
    }
    purr_sys::bpf::allow_only_minors(group, major, &allowed)
}

/// This operator command takes its policy from a trusted profile wrapper.
pub const HELP: &str = "\
Usage: purr mig-layout --state DIR --gpu GPU-UUID --layout NAME
       --slots PROFILE:START[,PROFILE:START...] [--keep MIG-UUID]...
       [--smi /usr/bin/nvidia-smi] OPERATION

Serve inspect, cas and slices for an exclusive hardware profile. Requires
MIG already enabled, a quiescent board, a private state directory and
the node's inherited transaction lock. See docs/mig-layout.md.
";

fn invalid(why: &str) -> io::Error {
    io::Error::other(why)
}

fn uuid(text: &str, kind: &str) -> bool {
    let Some(id) = text.strip_prefix(kind) else {
        return false;
    };
    id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Slot {
    profile: u32,
    start: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Plan {
    gpu: String,
    name: String,
    slots: Vec<Slot>,
    keep: Vec<String>,
}

struct Invocation<'a> {
    dir: &'a Path,
    smi: &'a Path,
    plan: Plan,
    op: &'a str,
    args: &'a [String],
}

fn parse(args: &[String]) -> io::Result<Invocation<'_>> {
    let [
        state,
        dir,
        selected,
        gpu,
        layout,
        label,
        slots,
        spec,
        rest @ ..,
    ] = args
    else {
        return Err(invalid(HELP));
    };
    if state != "--state"
        || selected != "--gpu"
        || layout != "--layout"
        || slots != "--slots"
        || !uuid(gpu, "GPU-")
        || !name(label)
        || !Path::new(dir).is_absolute()
    {
        return Err(invalid(HELP));
    }
    let mut plan = Plan {
        gpu: gpu.clone(),
        name: label.clone(),
        slots: Vec::new(),
        keep: Vec::new(),
    };
    for pair in spec.split(',') {
        let (profile, first) = pair.split_once(':').ok_or_else(|| invalid(HELP))?;
        let number = |s: &str| {
            s.parse::<u32>()
                .ok()
                .filter(|n| s == n.to_string())
                .ok_or_else(|| invalid("invalid MIG slot"))
        };
        let slot = Slot {
            profile: number(profile)?,
            start: number(first)?,
        };
        if slot.start >= 64
            || slot.profile == u32::MAX
            || plan.slots.iter().any(|other| other.start == slot.start)
            || plan.slots.len() >= 16
        {
            return Err(invalid("too many, duplicate or invalid MIG placements"));
        }
        plan.slots.push(slot);
    }
    let mut rest = rest;
    let mut program = None;
    while let [option, value, more @ ..] = rest {
        match option.as_str() {
            "--keep"
                if uuid(value, "MIG-") && plan.keep.len() < 64 && !plan.keep.contains(value) =>
            {
                plan.keep.push(value.clone());
            }
            "--smi" if program.is_none() && Path::new(value).is_absolute() => {
                program = Some(Path::new(value));
            }
            _ => break,
        }
        rest = more;
    }
    plan.keep.sort_unstable();
    let [op, tail @ ..] = rest else {
        return Err(invalid(HELP));
    };
    if !matches!(
        (op.as_str(), tail.len()),
        ("inspect", 0) | ("cas", 10) | ("slices", 1)
    ) {
        return Err(invalid(HELP));
    }
    Ok(Invocation {
        dir: Path::new(dir),
        smi: program.unwrap_or_else(|| Path::new("/usr/bin/nvidia-smi")),
        plan,
        op,
        args: tail,
    })
}

fn generation(dir: &Path, plan: &Plan, acquiring: bool) -> io::Result<Generation> {
    let saved = guard::transaction(dir, acquiring, |order| {
        if !order.params.constrain_devices || order.cgroups.is_none() {
            return Err(invalid("MIG requires preparing a device-fenced allocation"));
        }
        Ok(())
    })?;
    if saved.profile.layout.as_ref() != Some(&(plan.name.clone(), plan.slots.len() as u16))
        || saved.profile.attach_mib.is_some()
    {
        return Err(invalid(
            "MIG generation does not match this hardware profile",
        ));
    }
    Ok(Generation {
        owner: saved.owner,
        run: saved.run,
        boot: saved.boot,
    })
}

fn manage(args: &[String]) -> io::Result<()> {
    let Invocation {
        dir,
        smi,
        plan,
        op,
        args,
    } = parse(args)?;
    if !rustix::process::geteuid().is_root() {
        return Err(invalid("mig-layout requires root"));
    }
    let spool = spool_directory()?;
    if dir.canonicalize()? != dir || fs::metadata(dir)?.mode() & 0o077 != 0 || dir == spool {
        return Err(invalid(
            "MIG state requires a separate private root directory",
        ));
    }
    trusted(smi)?;
    let _guard = super::lock(dir)?;
    trusted(&dir.join("hardware-lock"))?;
    let manager = Manager { dir, plan: &plan };
    let mut driver = Nvidia {
        smi,
        gpu: &plan.gpu,
    };
    match op {
        "inspect" => {
            let state = manager.inspect(&mut driver)?;
            println!("{}", state.words().join(" "));
        }
        "cas" => {
            let old = Device::read(&args[..5].join(" "))?;
            let new = Device::read(&args[5..].join(" "))?;
            let grant = generation(&spool, &plan, old.owner == "-")?;
            manager.exchange(&mut driver, &grant, &old, &new)?;
        }
        "slices" => {
            let grant = generation(&spool, &plan, true)?;
            if grant.owner != args[0] {
                return Err(invalid("stale MIG owner"));
            }
            let (minor, rows) = manager.slices(&mut driver, &grant)?;
            print!("{}", nvidia::mapping(minor, &rows)?);
        }
        _ => return Err(invalid(HELP)),
    }
    Ok(())
}

/// Run one transaction requested by the trusted hardware-profile wrapper.
pub fn run(args: &[String]) -> Result<(), String> {
    manage(args).map_err(|e| e.to_string())
}
