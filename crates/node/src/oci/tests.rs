//! Configuration tests only. The runtime is exercised in a disposable VM.
use super::*;
use purr_plugin::Value;

const VALID: &str = r#"{"ociVersion":"1.0.2","root":{"path":"rootfs","readonly":true},"process":{"args":["ignored"],"env":["BASE=yes","A=original"],"cwd":"/","user":{"uid":0,"gid":0},"capabilities":{"effective":[]},"noNewPrivileges":true},"linux":{}}"#;

fn packet() -> Task {
    Task {
        bundle: Bundle {
            path: "/image".into(),
            id: Some("trial-0".into()),
        },
        argv: vec!["/bin/check".into(), "literal $HOME \"quoted\"".into()],
        env: vec![
            "SLURM_JOB_ID=6".into(),
            "A=new".into(),
            "SLURM_CONTAINER=bad".into(),
            "SLURM_JWT=private".into(),
        ],
        batch: false,
        umask: 0o027,
    }
}

fn document(text: &str, task: &Task) -> io::Result<Value> {
    let base = tempfile::tempdir()?;
    let bundle = base.path().canonicalize()?;
    fs::create_dir(bundle.join("rootfs"))?;
    config::prepare(text.as_bytes(), &bundle, task, 1001, 1002)
}

#[test]
fn oci_document_replaces_command_and_enforces_private_identity_without_cgroup_controls() {
    let task = packet();
    let json = document(VALID, &task).unwrap();
    assert_eq!(Value::parse(&json.to_string()).unwrap(), json);
    let linux = json.get("linux").unwrap();
    assert!(linux.get("resources").is_none());
    assert!(linux.get("cgroupsPath").is_none());
    for (key, owner) in [("uidMappings", 1001), ("gidMappings", 1002)] {
        let maps = linux.get(key).unwrap().as_array().unwrap();
        assert_eq!(maps.len(), 1);
        assert_eq!(maps[0].get("containerID").unwrap().as_int(), Some(0));
        assert_eq!(maps[0].get("hostID").unwrap().as_int(), Some(owner));
        assert_eq!(maps[0].get("size").unwrap().as_int(), Some(1));
    }
    let process = json.get("process").unwrap();
    assert_eq!(process.get("args"), Some(&Value::from(task.argv)));
    let variables = process.get("env").unwrap().as_array().unwrap();
    assert!(variables.contains(&"A=new".into()));
    assert!(variables.contains(&"BASE=yes".into()));
    assert!(variables.contains(&"SLURM_CONTAINER=/image".into()));
    assert!(!json.to_string().contains("private"));
    assert!(json.get("hooks").is_none());
    assert_eq!(process.get("noNewPrivileges"), Some(&true.into()));
    assert_eq!(process.get("capabilities"), Some(&Value::Obj(Vec::new())));
}

#[test]
fn oci_refuses_user_extensions_duplicate_keys_maps_and_cwd_escapes() {
    for (from, to) in [
        (r#""linux":{}"#, r#""hooks":{}"#),
        (
            r#""linux":{}"#,
            r#""linux":{"namespaces":[{"type":"pid","path":"/outside"}]}"#,
        ),
        (
            r#""linux":{}"#,
            r#""linux":{"uidMappings":[{"containerID":0,"hostID":1001,"size":2}]}"#,
        ),
        (r#""linux":{}"#, r#""linux":{"resources":{}}"#),
        (r#""linux":{}"#, r#""linux":{"cgroupsPath":"other"}"#),
        (r#""linux":{}"#, r#""linux":{},"linux":{}"#),
        (
            r#""linux":{}"#,
            r#""mounts":[{"destination":"/host","source":"/"}]"#,
        ),
        (r#""readonly":true"#, r#""readonly":false"#),
        (r#""noNewPrivileges":true"#, r#""noNewPrivileges":false"#),
        (r#""cwd":"/""#, r#""cwd":"/../outside""#),
        (r#""effective":[]"#, r#""effective":["CAP_SYS_ADMIN"]"#),
        (r#""A=original""#, r#""SLURM_JOB_ID=7""#),
        (r#""uid":0"#, r#""uid":1"#),
        ("rootfs", "../other"),
    ] {
        assert!(VALID.contains(from));
        assert!(
            document(&VALID.replace(from, to), &packet()).is_err(),
            "{to}"
        );
    }
}

#[test]
fn oci_stops_before_user_data_if_credentials_are_unexpected() {
    let status = "Uid: 1001 1001 1001 1001\nGid: 1002 1002 1002 1002\nGroups: 1002\nCapEff: 0\nCapPrm: 0\nCapAmb: 0\nCapInh: 0\nNoNewPrivs: 1\n";
    check_identity(1001, 1002, status).unwrap();
    for (from, to) in [
        ("Uid: 1001", "Uid: 0"),
        ("1001 1001\n", "0 1001\n"),
        ("Gid: 1002", "Gid: 0"),
        ("CapPrm: 0", "CapPrm: 1"),
        ("Groups: 1002", "Groups: 1002 0"),
        ("NoNewPrivs: 1", "NoNewPrivs: 0"),
    ] {
        assert!(check_identity(1001, 1002, &status.replace(from, to)).is_err());
    }
    assert!(check_identity(0, 1002, status).is_err());
}

#[test]
fn oci_input_must_be_a_bounded_regular_file_and_the_root_beneath_the_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("bundle");
    fs::create_dir(&bundle).unwrap();
    std::os::unix::fs::symlink(dir.path(), bundle.join("rootfs")).unwrap();
    assert!(root_of(&bundle, "rootfs").is_err());
    let path = bundle.join("config.json");
    let file = dir.path().join("file");
    fs::write(&file, [0u8; 32]).unwrap();
    assert_eq!(read_small(&file, 32).unwrap().len(), 32);
    assert!(read_small(&file, 31).is_err());
    std::os::unix::fs::symlink(&file, &path).unwrap();
    assert!(read_small(&path, SPEC).is_err());
    assert!(read_small(&bundle, SPEC).is_err());
}
