//! Privacy-bounded phase and provenance fields shared by job JSON and OTLP.
//! No environment, unstructured labels, file contents or command text.

use std::fmt::Write as _;

use purr_core::job::{Job, StepId};
use purr_core::trace::{INVENTORIES, Version};
use sha2::{Digest, Sha256};

use crate::json::Json;

fn hex(bytes: &[u8]) -> String {
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by fixed 32-byte SHA-256 digest slice bytes.len() * 2
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Length framing distinguishes, for example, two arguments from a single
/// argument with an embedded space. This is a correlation key, not a secret.
fn digest<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    let mut hash = Sha256::new();
    for word in words {
        hash.update((word.len() as u64).to_be_bytes());
        hash.update(word.as_bytes());
    }
    hex(&hash.finalize())
}

pub(crate) fn ids(cluster: &str, job: &Job) -> (String, u64) {
    let start = job
        .start
        .filter(|_| job.trace.is_some() && job.alloc.is_some());
    purr_core::trace::ids(cluster, job.run(), start.unwrap_or(job.submit))
}

fn release([x, y, z]: Version) -> String {
    format!("{x}.{y}.{z}")
}

pub(crate) fn step(id: StepId) -> String {
    match id {
        StepId::Batch => "batch".into(),
        StepId::Num(n) => n.to_string(),
    }
}

/// Emit only explicit, bounded evidence. Model strings are from the host's
/// registered hardware. Each text field and list is bounded independently.
pub(crate) fn attributes(job: &Job) -> Vec<(String, String)> {
    let Some(trace) = job.trace.as_ref() else {
        return Vec::new();
    };
    let mut fields = Vec::new();
    if !job.spec.argv.is_empty() {
        fields.push((
            "argv_sha256".into(),
            digest(job.spec.argv.iter().map(String::as_str)),
        ));
    }
    if let Some(script) = trace.script_sha256 {
        fields.push(("script_sha256".into(), hex(&script)));
    }
    if job.usage.gpu_mhz != 0 {
        fields.push(("gpu_mhz".into(), job.usage.gpu_mhz.to_string()));
        fields.push(("gpu_slowed_us".into(), job.usage.gpu_slowed_us.to_string()));
    }
    if let Some(scope) = &job.spec.scope {
        let uid = job.spec.cred.uid.to_string();
        fields.push((
            "scope_sha256".into(),
            digest([uid.as_str(), scope.as_str()]),
        ));
        if let Some((parent, _)) = scope.rsplit_once('/') {
            fields.push(("parent_scope_sha256".into(), digest([uid.as_str(), parent])));
        }
    }
    if let Some((_, revision)) = job.spec.labels.iter().find(|(k, v)| {
        k == "commit" && matches!(v.len(), 40 | 64) && v.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        fields.push(("git_commit".into(), revision.to_ascii_lowercase()));
    }
    // Only the fixed-width digests from branch and pinned-input records.
    // Never use a bearer token (or a hash of one) as a join key.
    for (label, name) in [
        ("purr.branch.v1", "branch_sha256"),
        ("purr.inputs.v1", "inputs_sha256"),
        ("purr.program.v1", "program_sha256"),
    ] {
        if let Some((_, value)) =
            job.spec.labels.iter().find(|(k, v)| {
                k == label && v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            fields.push((name.into(), value.to_ascii_lowercase()));
        }
    }
    let printable = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .take(100)
            .collect::<String>()
    };
    for (number, m) in job.machines.iter().take(8).enumerate() {
        let prefix = format!("machine.{number}");
        let mut parts = vec![
            printable(&m.cpu),
            printable(&m.kernel),
            printable(&m.driver),
        ];
        for (label, s) in ["cpu", "kernel", "driver"].into_iter().zip(&parts) {
            if !s.is_empty() {
                fields.push((format!("{prefix}.{label}"), s.clone()));
            }
        }
        for (i, gpu) in m.gpus.iter().take(8).enumerate() {
            let value = printable(gpu);
            parts.push(value.clone());
            fields.push((format!("{prefix}.gpu.{i}"), value));
        }
        fields.push((
            format!("{prefix}.sha256"),
            digest(parts.iter().map(String::as_str)),
        ));
    }
    for (i, card) in trace.devices.iter().take(INVENTORIES).enumerate() {
        let prefix = format!("assigned.{i}");
        fields.push((format!("{prefix}.node_rank"), card.rank.to_string()));
        fields.push((format!("{prefix}.device"), card.device.to_string()));
        if let Some(path) = &card.pci {
            fields.push((format!("{prefix}.pci"), printable(path)));
        }
        let model = printable(&card.model);
        let driver = printable(&card.driver);
        let memory = card.memory_mib.to_string();
        if !model.is_empty() {
            fields.push((format!("{prefix}.model"), model.clone()));
        }
        if !driver.is_empty() {
            fields.push((format!("{prefix}.driver"), driver.clone()));
        }
        if card.memory_mib > 0 {
            fields.push((format!("{prefix}.memory_mib"), memory.clone()));
        }
        if !model.is_empty() && !driver.is_empty() && card.memory_mib > 0 {
            fields.push((
                format!("{prefix}.profile_sha256"),
                digest([model.as_str(), driver.as_str(), memory.as_str()]),
            ));
        }
    }
    for (rank, tools) in trace.tools.iter().take(INVENTORIES) {
        for (name, version) in [("cuda", tools.cuda), ("rocm", tools.rocm)] {
            if let Some(v) = version {
                fields.push((format!("rank.{rank}.{name}"), release(v)));
            }
        }
    }
    fields
}

pub(crate) fn json(j: &mut Json, job: &Job, cluster: &str) {
    let Some(trace) = &job.trace else { return };
    j.obj("phase_trace", |j| {
        // Do not expose a provisional ID before the allocation anchor exists.
        if job.alloc.is_some() || job.end.is_some() {
            let (id, root) = ids(cluster, job);
            j.str("trace_id", &id);
            j.str("root_span_id", &format!("{root:016x}"));
        }
        j.raw("omitted", trace.omitted);
        j.obj("provenance", |j| {
            for (key, value) in attributes(job) {
                j.str(&key, &value);
            }
        });
        j.arr("intervals", |j| {
            for i in &trace.intervals {
                j.obj("", |j| {
                    j.str("phase", i.kind.name());
                    j.raw("start_ms", i.at.0);
                    j.raw("duration_us", i.us);
                    j.raw("ok", i.ok);
                    if let Some(rank) = i.rank {
                        j.raw("node_rank", rank);
                    }
                    if let Some(s) = i.step {
                        j.str("step", &step(s));
                    }
                });
            }
        });
    });
}
