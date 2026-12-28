//! Real submission, private controller restart and replay of changed inputs.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use std::fs;
use std::os::unix::fs::symlink;

use common::{Site, until};
use purr_net::{bundle, json};
use rustix::process::Signal;

fn online(site: &Site) {
    until("node online", || {
        let result = site.run("sinfo", &["-h", "-o", "%T"]);
        (result.status.success() && result.stdout == b"idle\n").then_some(())
    });
}

#[test]
fn dirty_code_data_args_and_explicit_environment_survive_restart_and_rerun() {
    let mut site = Site::one_node("MinJobAge=1\nDefMemPerCPU=42");
    let conf = fs::read_to_string(site.conf()).unwrap();
    fs::write(
        site.conf(),
        conf.replace("MaxTime=INFINITE", "MaxTime=5 DefaultTime=2"),
    )
    .unwrap();
    let daemon = site.start("daemon", "a", &[]);
    online(&site);
    // An apparent Git revision is useful metadata but cannot recover local edits.
    let revision = "b".repeat(40);
    fs::create_dir(site.path(".git")).unwrap();
    fs::write(site.path(".git/HEAD"), &revision).unwrap();
    fs::create_dir_all(site.path("src/sub")).unwrap();
    fs::create_dir(site.path("data")).unwrap();
    site.script(
        "src/sub/run",
        "printf 'edited-%s-%s ' \"$1\" \"$GREETING\"; cat data/a",
    );
    fs::write(site.path("data/a"), b"\x00\xff\n").unwrap();
    let image = br#"{"schemaVersion":2,"layers":[]}"#;
    fs::write(site.path("manifest.json"), image).unwrap();
    let hash = bundle::digest(image);
    site.script("job", &format!(
        "set -eu\ntest \"$PURR_BUNDLE_MANIFEST\" = {hash}\ntest -d src/sub\ntest ! -e .git\ntest ! -e not-selected\n./src/sub/run \"$1\" >> \"$PURR_BUNDLE_ORIGIN/answers\""
    ));
    fs::write(site.path("not-selected"), "never capture me").unwrap();
    site.text("sbatch", &["--hold", "--wrap=true"]);
    let args = [
        "--bundle",
        "--bundle-code=src",
        "--bundle-input=data",
        "--bundle-image=manifest.json",
        "--export=GREETING=world",
        "--dependency=afterok:1",
        "--parsable",
        "job",
        "A B",
    ];
    assert_eq!(site.text("sbatch", &args), "2\n");
    let before = site.text("rerun", &["--verify", "--check-live", "2"]);
    for wanted in [
        &revision[..],
        &hash,
        "\"limit_ms\":120000",
        "PerCpu(42)",
        "src/sub/run",
    ] {
        assert!(before.contains(wanted), "missing {wanted} in {before}");
    }
    assert!(!before.contains("GREETING") && !before.contains("edited-"));
    fs::write(site.path("src/sub/run"), "exit 17").unwrap();
    assert!(
        !site
            .run("rerun", &["--verify", "--check-live", "2"])
            .status
            .success()
    );
    fs::rename(site.path("data"), site.path("moved")).unwrap();
    fs::rename(site.path("manifest.json"), site.path("moved-manifest")).unwrap();
    fs::write(site.path("job"), "changed").unwrap();
    site.text("scontrol", &["release", "1"]);
    site.finish("2");
    let expected = b"edited-A B-world \x00\xff\n";
    assert_eq!(fs::read(site.path("answers")).unwrap(), expected);
    site.text("rerun", &["--save", "captured", "2"]);
    let bytes = fs::read(site.path("captured")).unwrap();
    let want = bundle::digest(&bytes);
    let verified = site.text("rerun", &["--verify", "--expect", &want, "captured"]);
    let value = json::parse(verified.as_bytes()).unwrap();
    assert_eq!(value.get("sha256").unwrap().as_str(), Some(want.as_str()));
    let shown = site.text("rerun", &["--show", "captured"]);
    assert!(shown.contains("test -d src/sub") && !shown.contains("printf 'edited-"));
    let mut tampered = bytes;
    *tampered.last_mut().unwrap() ^= 1;
    fs::write(site.path("tampered"), tampered).unwrap();
    for args in [
        vec!["--verify", "tampered"],
        vec!["tampered"],
        vec!["--expect", &hash, "captured"],
    ] {
        assert!(!site.run("rerun", &args).status.success());
    }
    site.signal(daemon, Signal::KILL);
    site.reap(daemon);
    let conf = fs::read_to_string(site.conf()).unwrap();
    fs::write(
        site.conf(),
        conf.replace("DefaultTime=2", "DefaultTime=3")
            .replace("DefMemPerCPU=42", "DefMemPerCPU=76"),
    )
    .unwrap();
    site.start("daemon", "a", &[]);
    online(&site);
    for (from, id) in [("captured", "3"), ("2", "4")] {
        let said = site.text("rerun", &[from]);
        assert!(said.contains(&format!("job {id}")), "{said}");
        site.finish(id);
        let verified = site.text("rerun", &["--verify", id]);
        assert!(
            verified.contains("\"limit_ms\":120000") && verified.contains("PerCpu(42)"),
            "{verified}"
        );
    }
    assert_eq!(fs::read(site.path("answers")).unwrap(), expected.repeat(3));
}

#[test]
fn explicit_pins_refuse_links_traversal_hidden_credentials_and_directive_injection() {
    let mut site = Site::one_node("");
    site.start("daemon", "a", &[]);
    online(&site);
    fs::create_dir(site.path("box")).unwrap();
    fs::write(site.path("box/data"), b"payload").unwrap();
    fs::write(site.path("box/.env"), b"synthetic").unwrap();
    fs::write(site.path("example.key"), b"synthetic").unwrap();
    symlink("box", site.path("alias")).unwrap();
    symlink("box/data", site.path("link")).unwrap();
    fs::hard_link(site.path("box/data"), site.path("other")).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(site.path("socket")).unwrap();
    for invalid in [
        "box",
        "example.key",
        "nonexistent",
        "alias/data",
        "link",
        "other",
        "socket",
        "/absolute",
        "../outside",
        "box//data",
        "box/../box/data",
        ".git/config",
    ] {
        let args = ["--bundle", "--bundle-input", invalid, "--wrap=true"];
        assert!(!site.run("sbatch", &args).status.success(), "{invalid}");
    }
    fs::write(site.path("good"), "safe").unwrap();
    fs::create_dir(site.path("other-root")).unwrap();
    fs::write(site.path("other-root/good"), "wrong source").unwrap();
    fs::write(
        site.path("redirect"),
        "#!/bin/sh\n#SBATCH --chdir=other-root\ntrue\n",
    )
    .unwrap();
    fs::write(
        site.path("malformed"),
        "#!/bin/sh\n#SBATCH --bundle-input=good\ntrue\n",
    )
    .unwrap();
    for args in [
        vec!["--bundle", "malformed"],
        vec!["--bundle", "--bundle-input=good", "redirect"],
        vec!["--bundle-input=good", "--wrap=true"],
        vec![
            "--bundle",
            "--bundle-input=good",
            "--export=\"ALL\"",
            "--wrap=true",
        ],
        vec![
            "--bundle",
            "--bundle-input=good",
            "--export=ALL",
            "--wrap=true",
        ],
        vec![
            "--bundle",
            "--bundle-input=good",
            "--export=API_TOKEN=synthetic",
            "--wrap=true",
        ],
        vec![
            "--bundle",
            "--bundle-input=good",
            "--bundle-code=good",
            "--wrap=true",
        ],
    ] {
        assert!(!site.run("sbatch", &args).status.success(), "{args:?}");
    }
    assert_eq!(site.text("squeue", &["-h"]), "");
}
