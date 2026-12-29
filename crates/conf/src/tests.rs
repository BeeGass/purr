//! Tests of reading whole configurations, a module for each subject. What they share is here.

use std::collections::BTreeSet;
use std::path::Path;

use super::*;

mod budgets;
mod clusters;
mod files;
mod gpu_mode;
mod gpu_scrub;
mod hardware;
mod options;
mod unified;

fn fixture(name: &str) -> Loaded {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    load(&dir.join(name).join("slurm.conf")).unwrap_or_else(|e| panic!("{e}"))
}

/// Loads a configuration made of these files; the first one is `slurm.conf`.
fn from(files: &[(&str, &str)]) -> Result<Loaded, ConfError> {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    load(&dir.path().join(files[0].0))
}

/// A configuration that names everything it must, plus these lines.
fn minimal(extra: &str) -> Loaded {
    let text = format!(
        "ClusterName=c\nSlurmctldHost=h\n{extra}\n\
         PartitionName=p Nodes=ALL Default=YES\n"
    );
    from(&[("slurm.conf", &text)]).unwrap_or_else(|e| panic!("{e}"))
}

fn severe(l: &Loaded) -> BTreeSet<&str> {
    let found = l.notices.iter().filter(|n| n.severe);
    found.map(|n| n.key.as_str()).collect()
}

fn gpu(file: u32, model: Option<&str>, units: u32) -> DeviceConfig {
    DeviceConfig {
        kind: "gpu".into(),
        model: model.map(str::to_owned),
        file: Some(format!("/dev/nvidia{file}")),
        units,
        shared_as: (units > 1).then(|| "shard".into()),
    }
}
