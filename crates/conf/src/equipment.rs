//! Site-controlled power and device profiles for exclusive partitions.

use std::collections::BTreeSet;

use purr_core::cluster::ClusterConfig;
use purr_core::equipment::{Caps, Driver, MemoryPool, Profile, Window};

use crate::ConfError;
use crate::load::Field;
use crate::syntax::Line;

fn window(f: Field<'_>) -> Result<Window, ConfError> {
    let minute = |s: &str| {
        let (h, m) = s.split_once(':')?;
        if h.len() != 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (h, m) = (h.parse::<u16>().ok()?, m.parse::<u16>().ok()?);
        (h < 24 && m < 60).then(|| h * 60 + m)
    };
    let (from, to) = f.text.split_once('-').ok_or_else(|| f.wrong())?;
    Ok(Window {
        start: minute(from).ok_or_else(|| f.wrong())?,
        end: minute(to).ok_or_else(|| f.wrong())?,
    })
}

fn watts(f: Field<'_>) -> Result<u32, ConfError> {
    let n = f.number()?;
    if !(1..=1_000_000).contains(&n) {
        return Err(f.wrong());
    }
    Ok(n)
}

pub(crate) fn pools(cfg: &mut ClusterConfig, lines: &[Line]) -> Result<(), ConfError> {
    let mut assigned = BTreeSet::new();
    let mut names = BTreeSet::new();
    for line in lines {
        let place = &line.place;
        let name = &line.pairs[0].1;
        if !purr_core::equipment::name(name) || !names.insert(name) {
            return Err(place.error("invalid or duplicate CxlPool"));
        }
        if !cfg.params.select_memory
            || !cfg.params.node.constrain_ram
            || cfg.params.node.allowed_ram_percent > 100.0
        {
            return Err(place.error("CxlPool requires memory selection and ConstrainRAMSpace=yes with AllowedRAMSpace at most 100"));
        }
        let mut capacity = None;
        let mut profiles = None;
        for (key, text) in line.pairs.iter().skip(1) {
            let field = Field { place, key, text };
            match key.to_ascii_lowercase().as_str() {
                "capacitymib" if capacity.is_none() => {
                    let amount = field.mib()?;
                    if !(1..=1_000_000_000).contains(&amount) {
                        return Err(field.wrong());
                    }
                    capacity = Some(amount as u32);
                }
                "profiles" if profiles.is_none() => profiles = Some(text),
                _ => return Err(place.error(format!("unknown or duplicate CxlPool field {key}"))),
            }
        }
        let capacity_mib = capacity.ok_or_else(|| place.error("CxlPool needs CapacityMiB"))?;
        let mut members = Vec::new();
        for named in profiles
            .ok_or_else(|| place.error("CxlPool needs Profiles"))?
            .split(',')
        {
            let (part, label) = named
                .split_once('/')
                .ok_or_else(|| place.error("CxlPool expects partition/profile pairs"))?;
            let profile = cfg
                .params
                .node
                .hardware
                .iter()
                .find(|p| p.partition == part && p.name == label)
                .ok_or_else(|| place.error(format!("unknown CxlPool profile {named}")))?;
            if !assigned.insert((part, label))
                || !profile
                    .attach_mib
                    .is_some_and(|m| m > 0 && m <= capacity_mib)
            {
                return Err(place.error(
                    "CxlPool needs distinct profiles with an AttachMiB quantity within the pool",
                ));
            }
            let partition = cfg
                .partitions
                .iter()
                .find(|p| p.name == part)
                .ok_or_else(|| place.error("unknown CxlPool partition"))?;
            if cfg.partitions.iter().any(|other| {
                other.sharing.spare && other.nodes.iter().any(|n| partition.nodes.contains(n))
            }) {
                return Err(
                    place.error("CxlPool cannot share a member node with a spare partition")
                );
            }
            members.push((part.to_owned(), label.to_owned()));
        }
        cfg.params.node.memory_pools.push(MemoryPool {
            name: name.clone(),
            capacity_mib,
            profiles: members,
        });
    }
    if let Some(line) = lines.first() {
        crate::budgets::check_pools(&line.place, cfg.params.pools().len())?;
    }
    Ok(())
}

fn profile(line: &Line) -> Result<Profile, ConfError> {
    let place = &line.place;
    let mut values = BTreeSet::new();
    let (mut cpu, mut gpu, mut program, mut schedule) = (None, None, None, None);
    let (mut name, mut partition, mut default, mut timeout) =
        (String::new(), String::new(), false, 5);
    let (mut caps, mut peak) = (Caps::default(), Caps::default());
    let (mut label, mut slices, mut attach_mib) = (None, None, None);
    for (key, text) in &line.pairs {
        let lower = key.to_ascii_lowercase();
        let f = Field { place, key, text };
        if !values.insert(lower.clone()) || text.is_empty() {
            return Err(place.error(format!("duplicate or empty {key} in HardwareProfile")));
        }
        match lower.as_str() {
            "hardwareprofile" => name.clone_from(text),
            "partition" => partition.clone_from(text),
            "default" => default = f.flag()?,
            "program" => program = Some(text.clone()),
            "cpupath" => cpu = Some(text.clone()),
            "gpupath" => gpu = Some(text.clone()),
            "cpuwatts" => caps.cpu = watts(f)?,
            "gpuwatts" => caps.gpu = watts(f)?,
            "peakutc" => schedule = Some(window(f)?),
            "peakcpuwatts" => peak.cpu = watts(f)?,
            "peakgpuwatts" => peak.gpu = watts(f)?,
            "layout" => label = Some(text.clone()),
            "slices" => slices = Some(f.number()?),
            "attachmib" => attach_mib = Some(u32::try_from(f.mib()?).map_err(|_| f.wrong())?),
            "timeoutseconds" => {
                timeout = u16::try_from(f.seconds()?.secs()).map_err(|_| f.wrong())?;
            }
            _ => return Err(place.error(format!("unknown HardwareProfile setting {key}"))),
        }
    }
    if schedule.is_none() != (peak == Caps::default()) {
        return Err(place.error("PeakUTC and at least one peak cap must be given together"));
    }
    if label.is_some() != slices.is_some() {
        return Err(place.error("Layout and Slices must be given together"));
    }
    let driver = match program {
        Some(_) if cpu.is_some() || gpu.is_some() => {
            return Err(place.error("Program cannot be combined with CpuPath or GpuPath"));
        }
        Some(program) => Driver::Program(program),
        None => Driver::Sysfs { cpu, gpu },
    };
    let p = Profile {
        name,
        partition,
        default,
        driver,
        caps,
        peak: schedule.map(|w| (w, peak)),
        layout: label.zip(slices),
        attach_mib,
        timeout,
    };
    if !p.valid() {
        return Err(place.error("invalid hardware profile, cap, time window or driver"));
    }
    Ok(p)
}

pub(crate) fn apply(cfg: &mut ClusterConfig, lines: &[Line]) -> Result<(), ConfError> {
    let mut names = BTreeSet::new();
    for line in lines {
        let error = |s| line.place.error(s);
        let p = profile(line)?;
        if !names.insert((p.partition.clone(), p.name.clone())) {
            return Err(error("duplicate hardware profile in a partition"));
        }
        let partition = cfg
            .partitions
            .iter()
            .find(|part| part.name == p.partition)
            .ok_or_else(|| error("HardwareProfile names an unknown partition"))?;
        if !partition.exclusive || partition.sharing.lend || partition.sharing.spare {
            return Err(error(
                "HardwareProfile requires OverSubscribe=EXCLUSIVE without lending or guests",
            ));
        }
        if let Some((_, count)) = p.layout
            && cfg
                .nodes
                .iter()
                .filter(|n| partition.nodes.contains(&n.name))
                .any(|n| n.devices.iter().filter(|d| d.kind == "gpu").count() != usize::from(count))
        {
            return Err(error(
                "Slices must match every node's logical GPU slots in the partition",
            ));
        }
        let profiles = &mut cfg.params.node.hardware;
        for other in profiles
            .iter()
            .filter(|other| other.partition == p.partition)
        {
            if other.default && p.default {
                return Err(error(
                    "only one default hardware profile is allowed per partition",
                ));
            }
            if p.caps != other.caps || p.peak != other.peak {
                return Err(error(
                    "profiles within a partition must agree on power policy",
                ));
            }
        }
        profiles.push(p);
    }
    for p in &cfg.params.node.hardware {
        if (p.caps != Caps::default() || p.peak.is_some())
            && !cfg
                .params
                .node
                .hardware
                .iter()
                .any(|o| o.partition == p.partition && o.default)
        {
            return Err(lines[0]
                .place
                .error("a partition with power caps needs a Default=yes hardware profile"));
        }
    }
    Ok(())
}
