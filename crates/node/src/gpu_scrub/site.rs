//! Challenge-bound, separate erasure and independent whole-device readback.
//! The trusted site programs implement the physical operations.
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use purr_core::gpu_scrub::{Policy, cleared};

use super::{Device, Intent, Order, error, lock, nonce};

pub(super) fn trusted(policy: &Policy) -> io::Result<()> {
    let identity = |path: &str| {
        purr_plugin::trust::check(Path::new(path), &[], &[]).map_err(io::Error::other)?;
        let meta = fs::metadata(path)?;
        if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o111 == 0 {
            return Err(error("cleanup commands must be root-owned executables"));
        }
        Ok((meta.dev(), meta.ino()))
    };
    if identity(&policy.program)? == identity(&policy.verify)? {
        return Err(error("readback must use an independent executable"));
    }
    Ok(())
}

pub(super) fn device(path: &str) -> io::Result<(u32, u32)> {
    let path = Path::new(path);
    let resolved = path.canonicalize()?;
    if !resolved.starts_with("/dev") {
        return Err(error("device resolves outside /dev"));
    }
    for item in [path, &resolved] {
        for dir in item.ancestors().skip(1) {
            let meta = fs::symlink_metadata(dir)?;
            if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return Err(error("untrusted device path"));
            }
        }
        if fs::symlink_metadata(item)?.uid() != 0 {
            return Err(error("untrusted device owner"));
        }
    }
    crate::gpu::numbers(path).ok_or_else(|| error("missing GPU character device"))
}

pub(super) fn inventory(policy: &Policy, order: &Order) -> io::Result<Vec<Device>> {
    trusted(policy)?;
    let rank = order.launch.rank as usize;
    let info = &order.launch.info;
    let configured = &info.peers[rank].devices;
    if policy.files.len() != configured.len() {
        return Err(error("incomplete device inventory"));
    }
    let mut devices = Vec::new();
    let mut numbers = BTreeSet::new();
    for (file, config) in policy.files.iter().zip(configured) {
        let number = device(file)?;
        if !numbers.insert(number)
            || config.kind != "gpu"
            || config.shared_as.is_some()
            || config.units != 1
            || config.file.as_ref() != Some(file)
        {
            return Err(error("shared, aliased or replaced device"));
        }
        devices.push(Device {
            file: file.clone(),
            number,
            uuid: String::new(),
            capacity: 0,
        });
    }
    let mut seen = BTreeSet::new();
    for held in &info.alloc.nodes[rank].devices {
        if !seen.insert(held.device)
            || held.units != 1
            || usize::from(held.device) >= configured.len()
            || info
                .gres_names
                .get(held.kind.idx())
                .is_none_or(|kind| kind != "gpu")
        {
            return Err(error("invalid or shared allocation"));
        }
    }
    for found in &order.gpus {
        if !crate::gpu::numbers(found).is_some_and(|number| numbers.contains(&number)) {
            return Err(error("uncovered GPU on this node"));
        }
    }
    Ok(devices)
}

fn ask(
    dir: &Path,
    intent: &Intent,
    d: &Device,
    action: &str,
    phase: &str,
) -> io::Result<Vec<String>> {
    let binding = &intent.binding;
    let policy = &binding.policy;
    trusted(policy)?;
    if device(&d.file)? != d.number {
        return Err(error("GPU number changed"));
    }
    let path = if action == "erase" {
        &policy.program
    } else {
        &policy.verify
    };
    let args = [
        action.to_owned(),
        phase.to_owned(),
        binding.node.clone(),
        binding.machine.clone(),
        intent.run.job.0.to_string(),
        intent.run.attempt.to_string(),
        intent.uid.to_string(),
        format!("{:032x}", intent.generation),
        format!("{:032x}", nonce()?),
        d.file.clone(),
        format!("{}:{}", d.number.0, d.number.1),
        if d.uuid.is_empty() {
            "-".into()
        } else {
            d.uuid.clone()
        },
        d.capacity.to_string(),
    ];
    // The driver's stdin is an additional flock. A child that survived a
    // killed supervisor blocks replay, even if the main transaction lock
    // was released. A background writer also prevents a valid response.
    let action_lock = "gpu-scrub-action-lock";
    let reply = crate::equipment::program(path, &lock(dir, action_lock)?, policy.seconds, &args)?;
    drop(lock(dir, action_lock)?);
    echoed(&reply, &args)
}

fn echoed(reply: &str, args: &[String]) -> io::Result<Vec<String>> {
    let text = reply.strip_suffix('\n').unwrap_or(reply);
    let words = text.split(' ').map(str::to_owned).collect::<Vec<_>>();
    if !words.starts_with(args) || text.chars().any(char::is_control) {
        return Err(error("stale or mismatched device acknowledgment"));
    }
    Ok(words[args.len()..].to_vec())
}

fn number(word: &str) -> io::Result<u64> {
    if !word.bytes().all(|b| b.is_ascii_digit()) {
        return Err(error("unsigned decimal device count required"));
    }
    word.parse().map_err(|_| error("invalid readback count"))
}

fn inspect(dir: &Path, intent: &Intent, d: &Device, phase: &str) -> io::Result<(String, u64)> {
    let answer = ask(dir, intent, d, "identify", phase)?;
    let [uuid, size, whole, clients, mappings] = answer.as_slice() else {
        return Err(error("missing inventory proof"));
    };
    if !purr_core::equipment::name(uuid)
        || uuid.starts_with("MIG-")
        || whole != "whole"
        || clients != "0"
        || mappings != "0"
    {
        return Err(error("active clients, mappings or non-whole GPU"));
    }
    let capacity = number(size)?;
    if capacity == 0 {
        return Err(error("invalid device capacity"));
    }
    Ok((uuid.clone(), capacity))
}

pub(super) fn identify(dir: &Path, intent: &mut Intent) -> io::Result<()> {
    for i in 0..intent.binding.devices.len() {
        let (uuid, capacity) = inspect(dir, intent, &intent.binding.devices[i], "enter")?;
        let d = &mut intent.binding.devices[i];
        d.uuid = uuid;
        d.capacity = capacity;
    }
    Ok(())
}

pub(super) fn clear(dir: &Path, intent: &Intent, d: &Device, phase: &str) -> io::Result<()> {
    let (uuid, bytes) = inspect(dir, intent, d, phase)?;
    if (uuid, bytes) != (d.uuid.clone(), d.capacity) {
        return Err(error("physical GPU identity or capacity changed"));
    }
    if !ask(dir, intent, d, "erase", phase)?.is_empty() {
        return Err(error("malformed erase reply"));
    }
    let answer = ask(dir, intent, d, "verify", phase)?;
    let [read, dirty, clients, mappings] = answer.as_slice() else {
        return Err(error("missing independent readback"));
    };
    if !cleared(
        d.capacity,
        number(read)?,
        number(dirty)?,
        number(clients)?,
        number(mappings)?,
    ) {
        return Err(error(
            "incomplete readback, remaining GPU data, clients or host mappings",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_acknowledgment_is_bound_to_every_field() {
        let header = "verify leave n5 host 31 4 1001 gen nonce /dev/nvidia0 195:0 GPU-a 4096";
        let args: Vec<_> = header.split(' ').map(str::to_owned).collect();
        let reply = format!("{header} 4096 0 0 0\n");
        assert_eq!(echoed(&reply, &args).unwrap(), ["4096", "0", "0", "0"]);
        for i in 0..args.len() {
            let mut other = args.clone();
            other[i].push('x');
            assert!(echoed(&reply, &other).is_err());
        }
        assert!(echoed(&format!("{reply}{reply}"), &args).is_err());
        for value in ["", "+0", "-0", "0x0", "18446744073709551616"] {
            assert!(number(value).is_err());
        }
    }
}
