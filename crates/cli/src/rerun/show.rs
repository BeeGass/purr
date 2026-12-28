//! What `purr rerun --show` prints.

use std::fmt::Write as _;

use super::saved::Saved;
use crate::json::Json;
use crate::text;
use purr_net::bundle::{self, Entry};

fn variables(env: &[u8]) -> Vec<String> {
    let each = env.split(|&b| b == 0).filter(|v| !v.is_empty());
    each.map(|v| {
        let value = String::from_utf8_lossy(v);
        if let Some((key, _)) = value.split_once('=')
            && (crate::provenance::sensitive(key) || key == "SLURM_EXPORT_ENV")
        {
            return format!("{}=<redacted>", text::safe(key));
        }
        text::safe(&value).into_owned()
    })
    .collect()
}

/// A verifier need not print the command, contents or environment values.
pub(super) fn manifest(saved: &Saved, digest: &str, inputs: &[Entry]) -> String {
    let spec = &saved.spec;
    Json::compact(|j| {
        j.str("schema", "purr/bundle/1");
        j.str("sha256", digest);
        j.raw("job", saved.job);
        j.str(
            "script_sha256",
            &bundle::digest(bundle::script(&saved.script)),
        );
        j.strs("partitions", &spec.partitions);
        if let Some(max) = spec.limit {
            j.raw("limit_ms", max.0);
        }
        if let Some(mem) = spec.res.mem {
            j.str("memory", &format!("{mem:?}"));
        }
        if let Some(value) = spec.requeue {
            j.raw("requeue", value);
        }
        for (label, key) in [
            ("commit", "commit"),
            (bundle::LABEL, "inputs_sha256"),
            (bundle::PROGRAM, "program_sha256"),
            (bundle::BRANCH, "branch_sha256"),
        ] {
            if let Some((_, value)) = spec.labels.iter().find(|l| l.0 == label) {
                j.str(key, value);
            }
        }
        j.strs("nodes", &saved.nodes);
        j.arr("hardware", |j| {
            for m in &saved.machines {
                j.obj("", |j| {
                    j.str("cpu", &m.cpu);
                    j.strs("gpus", &m.gpus);
                    j.str("driver", &m.driver);
                    j.str("kernel", &m.kernel);
                });
            }
        });
        j.arr("files", |j| {
            for entry in inputs {
                j.obj("", |j| {
                    j.str("path", &entry.path);
                    j.str("kind", entry.kind.name());
                    j.raw("directory", entry.directory);
                    j.raw("selected", entry.selected);
                    if !entry.directory {
                        j.raw("executable", entry.executable);
                        j.raw("bytes", entry.bytes.len());
                        j.str("sha256", &bundle::digest(&entry.bytes));
                    }
                });
            }
        });
    })
}

pub(super) fn words(saved: &Saved) -> String {
    let spec = &saved.spec;
    let task = saved.task.map(|t| format!("_{t}")).unwrap_or_default();
    let mut out = format!(
        "job {}{task} ({}) of {}: {}\n",
        saved.job,
        text::safe(&spec.name),
        text::safe(&saved.user),
        saved.state,
    );
    let mut line = |name: &str, value: &str| {
        let _ = writeln!(out, "{name:<12}{}", text::safe(value));
    };
    let when = |t| text::timestamp(t);
    line(
        "submitted",
        &format!("{} from {}", when(saved.submitted), spec.submit_host),
    );
    if crate::provenance::sensitive(&spec.submit_line) || spec.submit_line.contains("--export") {
        line("command", "<redacted>");
    } else {
        line("command", &spec.submit_line);
    }
    line("directory", &spec.cwd);
    let label = |name: &str| spec.labels.iter().find(|l| l.0 == name);
    if let Some((_, commit)) = label("commit") {
        line("commit", commit);
    }
    if let Some((_, digest)) = label(bundle::LABEL) {
        line("inputs", digest);
    }
    if let Some(started) = saved.started {
        let until = saved.ended.map_or_else(|| "now".to_owned(), when);
        let nodes = text::node_list(&saved.nodes);
        line("ran", &format!("{} to {until} on {nodes}", when(started)));
        line("held", &saved.held);
    }
    for machine in &saved.machines {
        let mut what = vec![machine.cpu.clone()];
        what.extend(machine.gpus.iter().cloned());
        if !machine.driver.is_empty() {
            what.push(format!("driver {}", machine.driver));
        }
        if !machine.kernel.is_empty() {
            what.push(format!("kernel {}", machine.kernel));
        }
        what.retain(|w| !w.is_empty());
        line("hardware", &what.join(", "));
    }
    let variables = variables(&saved.env);
    let _ = writeln!(out, "\nenvironment ({} variables)", variables.len());
    for variable in variables {
        let _ = writeln!(out, "  {variable}");
    }
    let script = String::from_utf8_lossy(bundle::script(&saved.script));
    let _ = writeln!(out, "\nscript ({} bytes)", saved.script.len());
    out.push_str(&text::safe_lines(&script));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}
