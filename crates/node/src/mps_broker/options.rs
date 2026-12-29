//! Only an administrator supplies the program paths, GPU UUIDs, server and
//! partition names. A connecting job cannot supply commands or paths.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use purr_core::gpu_mode::Mps;

use super::{Device, err};

pub(super) struct Options {
    pub settings: Mps,
    pub root: PathBuf,
    pub smi: PathBuf,
    pub control: PathBuf,
    pub devices: Vec<Device>,
}

fn name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn uuid(s: &str) -> bool {
    let Some(value) = s.strip_prefix("GPU-") else {
        return false;
    };
    let mut groups = value.split('-');
    [8, 4, 4, 4, 12].into_iter().all(|len| {
        groups.next().is_some_and(|word| {
            word.len() == len
                && word
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        })
    }) && groups.next().is_none()
}

fn path(s: &str) -> bool {
    s.starts_with('/')
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == ',')
        && s.split('/').skip(1).all(|p| !matches!(p, "" | "." | ".."))
}

fn device(s: &str) -> io::Result<Device> {
    let fields: Vec<_> = s.split(',').collect();
    let [file, id, server, slots @ ..] = fields.as_slice() else {
        return Err(err("missing card fields"));
    };
    if !file
        .strip_prefix("/dev/nvidia")
        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        || !uuid(id)
        || !name(server)
        || slots.is_empty()
        || slots.len() > 100
        || slots.iter().any(|s| !name(s))
        || slots.iter().collect::<BTreeSet<_>>().len() != slots.len()
    {
        return Err(err("invalid card, server or static SM partition list"));
    }
    Ok(Device {
        path: PathBuf::from(file),
        uuid: (*id).into(),
        server: (*server).into(),
        slots: slots.iter().map(|s| (*s).to_owned()).collect(),
    })
}

pub(super) fn parse(args: &[String]) -> io::Result<Options> {
    let mut fields = BTreeMap::new();
    let mut devices = Vec::new();
    for pair in args.chunks(2) {
        let [key, value] = pair else {
            return Err(err("expected a value for every broker option"));
        };
        if key == "--card" {
            devices.push(device(value)?);
        } else if !matches!(
            key.as_str(),
            "--socket"
                | "--pipes"
                | "--cgroups"
                | "--control"
                | "--smi"
                | "--uid"
                | "--percent"
                | "--memory-mib"
                | "--max-busy"
        ) || fields.insert(key.as_str(), value.as_str()).is_some()
        {
            return Err(err("unknown or duplicate broker option"));
        }
    }
    let field = |k: &str| {
        fields
            .get(k)
            .copied()
            .ok_or_else(|| err("missing broker option"))
    };
    let number = |k: &str| {
        field(k)?
            .parse::<u32>()
            .map_err(|_| err("invalid unsigned broker limit"))
    };
    let settings = Mps {
        uid: number("--uid")?,
        percent: u8::try_from(number("--percent")?).map_err(|_| err("invalid percentage"))?,
        max_busy: u8::try_from(number("--max-busy")?).map_err(|_| err("invalid busy threshold"))?,
        memory_mb: number("--memory-mib")?.into(),
        broker: field("--socket")?.into(),
        pipes: field("--pipes")?.into(),
    };
    let root = field("--cgroups")?;
    let smi = fields
        .get("--smi")
        .copied()
        .unwrap_or("/usr/bin/nvidia-smi");
    let control = fields
        .get("--control")
        .copied()
        .unwrap_or("/usr/bin/nvidia-cuda-mps-control");
    if !settings.valid()
        || ![root, smi, control, &settings.broker, &settings.pipes]
            .into_iter()
            .all(path)
        || !Path::new(root).starts_with(crate::cgroup::MOUNT)
        || root == crate::cgroup::MOUNT
        || smi == control
        || !(1..=16).contains(&devices.len())
    {
        return Err(err(
            "invalid broker settings, limits or delegated cgroup root",
        ));
    }
    let (mut ids, mut paths) = (BTreeSet::new(), BTreeSet::new());
    for d in &devices {
        if !ids.insert(&d.uuid)
            || !paths.insert(&d.path)
            || d.slots.len() * usize::from(settings.percent) > 100
        {
            return Err(err("duplicate card or excessive SM commitments"));
        }
    }
    Ok(Options {
        settings,
        root: root.into(),
        smi: smi.into(),
        control: control.into(),
        devices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "--socket /run/site/broker --pipes /run/site/pipes --uid 1001 --percent 50 --memory-mib 4096 --max-busy 40 --cgroups /sys/fs/cgroup/purr --card /dev/nvidia0,GPU-12345678-abcd-ef12-3456-789abcdef012,service,left,right";

    #[test]
    fn only_device_ids_and_named_slots_from_site_configuration() {
        let check = |s: &str| {
            parse(
                &s.split_ascii_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            )
        };
        let site = check(VALID).unwrap();
        assert_eq!(site.devices.len(), 1);
        assert_eq!(site.devices[0].slots, ["left", "right"]);
        for bad in [
            VALID.replace("service", "service;touch"),
            VALID.replace("left,right", "left,left"),
            VALID.replace("1001", "0"),
            VALID.replace("50", "60"),
            VALID.replace("GPU-", "MIG-"),
            VALID.replace("nvidia0", "nvidia.."),
            VALID.replace("/cgroup/purr", "/cgroup"),
            VALID.replace("/run/site", "/run/../tmp"),
            format!("{VALID} --uid 1001"),
            format!("{VALID} --shell /bin/sh"),
        ] {
            assert!(check(&bad).is_err(), "{bad}");
        }
    }
}
