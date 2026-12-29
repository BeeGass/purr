//! Compile a restricted input profile into a fresh OCI document. Never
//! forward a user's runtime directives, hooks or cgroup configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use purr_plugin::Value;

use super::{Task, invalid, root_of};

const NAMESPACES: [&str; 6] = ["user", "mount", "pid", "ipc", "uts", "network"];

fn fields(value: &Value, allowed: &[&str]) -> io::Result<()> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid("expected OCI object"))?;
    let mut seen = BTreeSet::new();
    for (name, _) in object {
        if !allowed.contains(&name.as_str()) || !seen.insert(name) {
            return Err(invalid("unsupported or duplicate OCI field"));
        }
    }
    Ok(())
}

fn mapping(owner: u32) -> Value {
    Value::object([
        ("containerID", 0.into()),
        ("hostID", owner.into()),
        ("size", 1.into()),
    ])
}

fn linux(input: Option<&Value>, uid: u32, gid: u32) -> io::Result<Value> {
    if let Some(policy) = input {
        fields(policy, &["namespaces", "uidMappings", "gidMappings"])?;
        if let Some(namespaces) = policy.get("namespaces") {
            let mut seen = BTreeSet::new();
            for ns in namespaces
                .as_array()
                .ok_or_else(|| invalid("invalid OCI namespaces"))?
            {
                fields(ns, &["type"])?;
                let kind = ns
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("missing namespace type"))?;
                if !NAMESPACES.contains(&kind) || !seen.insert(kind) {
                    return Err(invalid("invalid or repeated OCI namespace"));
                }
            }
        }
        for (key, owner) in [("uidMappings", uid), ("gidMappings", gid)] {
            if let Some(list) = policy.get(key) {
                let Some([one]) = list.as_array() else {
                    return Err(invalid("OCI requires one owner mapping"));
                };
                fields(one, &["containerID", "hostID", "size"])?;
                for (name, expected) in [("hostID", owner), ("containerID", 0), ("size", 1)] {
                    if one.get(name).and_then(Value::as_int) != Some(i64::from(expected)) {
                        return Err(invalid("OCI mapping must name only the job owner"));
                    }
                }
            }
        }
    }
    Ok(Value::object([
        (
            "namespaces",
            Value::Arr(
                NAMESPACES
                    .into_iter()
                    .map(|kind| Value::object([("type", kind.into())]))
                    .collect(),
            ),
        ),
        ("uidMappings", vec![mapping(uid)].into()),
        ("gidMappings", vec![mapping(gid)].into()),
    ]))
}

fn guard_process(process: &Value) -> io::Result<()> {
    fields(
        process,
        &[
            "args",
            "env",
            "cwd",
            "terminal",
            "user",
            "capabilities",
            "noNewPrivileges",
        ],
    )?;
    if process
        .get("terminal")
        .is_some_and(|v| v.as_bool() != Some(false))
        || process
            .get("noNewPrivileges")
            .is_some_and(|v| v.as_bool() != Some(true))
    {
        return Err(invalid("OCI terminal or privilege changes unavailable"));
    }
    if let Some(user) = process.get("user") {
        fields(user, &["uid", "gid"])?;
        if ["uid", "gid"]
            .iter()
            .any(|key| user.get(key).and_then(Value::as_int) != Some(0))
        {
            return Err(invalid(
                "container UID and GID must both be zero in the private namespace",
            ));
        }
    }
    if let Some(caps) = process.get("capabilities") {
        fields(
            caps,
            &[
                "bounding",
                "effective",
                "permitted",
                "inheritable",
                "ambient",
            ],
        )?;
        if caps
            .as_object()
            .is_none_or(|pairs| pairs.iter().any(|(_, v)| v.as_array() != Some(&[])))
        {
            return Err(invalid("OCI capabilities are unavailable"));
        }
    }
    if let Some(args) = process.get("args")
        && args
            .as_array()
            .is_none_or(|args| args.iter().any(|arg| arg.as_str().is_none()))
    {
        return Err(invalid("invalid OCI process arguments"));
    }
    Ok(())
}

fn mount(target: &str, kind: &str, source: &str, options: Vec<&str>) -> Value {
    Value::object([
        ("destination", target.into()),
        ("type", kind.into()),
        ("source", source.into()),
        ("options", options.into()),
    ])
}

fn environment(process: &Value, task: &Task) -> io::Result<Value> {
    let mut variables = BTreeMap::new();
    if let Some(env) = process.get("env") {
        for entry in env
            .as_array()
            .ok_or_else(|| invalid("invalid OCI environment"))?
        {
            let (name, value) = entry
                .as_str()
                .and_then(|s| s.split_once('='))
                .ok_or_else(|| invalid("invalid OCI environment entry"))?;
            if name.is_empty()
                || name.starts_with("SLURM_")
                || name.starts_with("PURR_")
                || name.chars().any(char::is_control)
                || value.contains('\0')
                || variables
                    .insert(name.to_owned(), value.to_owned())
                    .is_some()
            {
                return Err(invalid(
                    "invalid, reserved or duplicate OCI environment key",
                ));
            }
        }
    }
    for entry in &task.env {
        let (name, value) = entry
            .split_once('=')
            .ok_or_else(|| invalid("invalid task environment"))?;
        if !matches!(
            name,
            "SLURM_CONTAINER"
                | "SLURM_CONTAINER_ID"
                | "SLURM_TASK_PID"
                | "SLURM_JWT"
                | "SLURM_CONF"
                | "SLURM_CONF_SERVER"
                | "SSH_AUTH_SOCK"
                | "PURR_RUN_DIR"
                | "SRUN_CONTAINER"
                | "SRUN_CONTAINER_ID"
                | "PWD"
        ) {
            variables.insert(name.to_owned(), value.to_owned());
        }
    }
    variables.insert("SLURM_CONTAINER".into(), task.bundle.path.clone());
    if let Some(id) = &task.bundle.id {
        variables.insert("SLURM_CONTAINER_ID".into(), id.clone());
    }
    Ok(Value::Arr(
        variables
            .into_iter()
            .map(|(name, value)| format!("{name}={value}").into())
            .collect(),
    ))
}

pub(super) fn prepare(
    data: &[u8],
    bundle: &Path,
    task: &Task,
    uid: u32,
    gid: u32,
) -> io::Result<Value> {
    let input =
        Value::parse(std::str::from_utf8(data).map_err(io::Error::other)?).map_err(invalid)?;
    fields(
        &input,
        &["ociVersion", "root", "process", "linux", "mounts"],
    )?;
    if !matches!(
        input.get("ociVersion").and_then(Value::as_str),
        Some("1.0.0" | "1.0.1" | "1.0.2" | "1.1.0" | "1.2.0" | "1.3.0")
    ) {
        return Err(invalid("unsupported OCI version"));
    }
    let root = input
        .get("root")
        .ok_or_else(|| invalid("missing OCI root"))?;
    fields(root, &["path", "readonly"])?;
    if root
        .get("readonly")
        .is_some_and(|v| v.as_bool() != Some(true))
    {
        return Err(invalid("OCI requires a read-only root filesystem"));
    }
    let path = root
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("missing OCI root path"))?;
    let path = root_of(bundle, path)?;
    let root = Value::object([
        (
            "path",
            path.to_str()
                .ok_or_else(|| invalid("OCI root is not UTF-8"))?
                .into(),
        ),
        ("readonly", true.into()),
    ]);
    let process = input
        .get("process")
        .ok_or_else(|| invalid("missing OCI process"))?;
    guard_process(process)?;
    let cwd = process
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("missing OCI cwd"))?;
    if cwd != "/" && !purr_core::oci::absolute(cwd) {
        return Err(invalid("OCI cwd must be absolute"));
    }
    if input
        .get("mounts")
        .is_some_and(|v| v.as_array() != Some(&[]))
    {
        return Err(invalid("user-specified OCI mounts are unavailable"));
    }
    let linux = linux(input.get("linux"), uid, gid)?;
    let mut mounts = vec![
        mount("/proc", "proc", "proc", vec!["nosuid", "noexec", "nodev"]),
        mount(
            "/dev",
            "tmpfs",
            "tmpfs",
            vec!["nosuid", "noexec", "mode=755", "size=4096k"],
        ),
        mount(
            "/tmp",
            "tmpfs",
            "tmpfs",
            vec!["nosuid", "nodev", "mode=1777"],
        ),
    ];
    let mut argv = task.argv.clone();
    let command = argv
        .first_mut()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("missing OCI command"))?;
    if task.batch {
        mounts.push(mount(
            "/run/purr-batch",
            "bind",
            command,
            vec!["bind", "ro", "nosuid", "nodev"],
        ));
        *command = "/run/purr-batch".into();
    }
    let user = Value::object([
        ("uid", 0.into()),
        ("gid", 0.into()),
        ("umask", task.umask.into()),
    ]);
    let process = Value::object([
        ("terminal", false.into()),
        ("args", argv.into()),
        ("env", environment(process, task)?),
        ("cwd", cwd.into()),
        ("user", user),
        ("noNewPrivileges", true.into()),
        ("capabilities", Value::Obj(Vec::new())),
    ]);
    Ok(Value::object([
        ("ociVersion", "1.0.2".into()),
        ("root", root),
        ("process", process),
        ("mounts", mounts.into()),
        ("linux", linux),
    ]))
}
