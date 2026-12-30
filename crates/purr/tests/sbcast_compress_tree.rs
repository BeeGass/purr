//! End-to-end tests for LZ4-compressed `sbcast --compress --treewidth`, `srun --bcast`,
//! `BcastExclude` filtering, and rejection of malformed `ToStep::StdinLz4` frames.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(target_os = "linux")]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{PURR, Site, free_port, until};
use purr_core::ids::JobId;
use purr_core::step::{FileSpec, FromStep, Knock, ToStep};
use purr_net::Conn;

fn synthetic_elf(size: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(size);
    data.extend_from_slice(b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00");
    let text_chunk = b"\x55\x48\x89\xe5\x48\x83\xec\x20\x90\x90\x90\x90\x31\xc0\xc9\xc3";
    while data.len() + 64 < size {
        if (data.len() / 8192) % 2 == 0 {
            data.extend_from_slice(&[0_u8; 64]);
        } else {
            for _ in 0..4 {
                data.extend_from_slice(text_chunk);
            }
        }
    }
    data.resize(size, 0);
    data
}

fn sha256_of(path: &Path) -> String {
    let out = Command::new("/usr/bin/sha256sum")
        .arg(path)
        .output()
        .expect("run sha256sum");
    assert!(
        out.status.success(),
        "sha256sum failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8(out.stdout).unwrap();
    line.split_whitespace().next().unwrap().to_owned()
}

fn run_cmd(
    site: &Site,
    name: &str,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let link = site.path("a/run/bin").join(name);
    let program = if link.exists() {
        link
    } else {
        PathBuf::from(PURR)
    };
    let mut cmd = Command::new(&program);
    cmd.env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", site.path("a/run/bin").display()),
        )
        .env("HOME", site.dir.path())
        .env("PURR_RUN_DIR", site.path("a/run"))
        .current_dir(site.dir.path());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    if program == Path::new(PURR) {
        cmd.arg(name);
    }
    let child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Site::finished(child, name)
}

fn parse_stat(stderr: &str, key: &str) -> u64 {
    let prefix = format!("{key}=");
    stderr
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix(&prefix))
        .and_then(|val| val.parse().ok())
        .unwrap_or_else(|| panic!("missing {key}= in stderr:\n{stderr}"))
}

#[test]
fn sbcast_compress_tree_bcast_exclude_and_malformed_lz4_rejection() {
    let (ctl, p1, p2, p3, p4) = (
        free_port(),
        free_port(),
        free_port(),
        free_port(),
        free_port(),
    );
    let nodes = format!(
        "NodeName=alpha NodeAddr=127.0.0.1 Port={p1} CPUs=2 RealMemory=1000\n\
         NodeName=beta NodeAddr=127.0.0.1 Port={p2} CPUs=2 RealMemory=1000\n\
         NodeName=gamma NodeAddr=127.0.0.1 Port={p3} CPUs=2 RealMemory=1000\n\
         NodeName=delta NodeAddr=127.0.0.1 Port={p4} CPUs=2 RealMemory=1000"
    );
    let extra = format!("SlurmctldHost=ctl(127.0.0.1)\nSlurmctldPort={ctl}");
    let mut site = Site::new(&nodes, &extra);
    let key = site.path("key").display().to_string();
    Site::binary(&["keygen", &key]);
    std::fs::write(site.path("purr.conf"), format!("KeyFile={key}\n")).unwrap();

    site.start("ctld", "a", &["--name", "ctl"]);
    for name in ["alpha", "beta", "gamma", "delta"] {
        site.start("noded", name, &["--name", name]);
    }
    until("all four nodes are idle", || {
        let out = site.run("sinfo", &["-h", "-N", "-o", "%N %T"]);
        let text = String::from_utf8_lossy(&out.stdout);
        ["alpha idle", "beta idle", "gamma idle", "delta idle"]
            .iter()
            .all(|needle| text.contains(needle))
            .then_some(())
    });

    // Allocate all four nodes for sbcast and direct-knock testing.
    let job_id = site
        .text("sbatch", &["-N4", "--parsable", "--wrap", "sleep 60"])
        .trim()
        .to_owned();
    let job_num: u32 = job_id.parse().unwrap();
    until("four-node job is running", || {
        let st = site.text("squeue", &["-h", "-j", &job_id, "-o", "%T"]);
        (st.trim() == "RUNNING").then_some(())
    });

    // 1. Compressible 1 MiB synthetic ELF-like binary broadcast via K=2 tree.
    let src = site.path("synth.elf");
    let dest = site.path("delivered.elf");
    let payload = synthetic_elf(1 << 20);
    std::fs::write(&src, &payload).unwrap();
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = site.run(
        "sbcast",
        &[
            "-v",
            "-f",
            "--compress",
            "--treewidth=2",
            "-j",
            &job_id,
            "-w",
            "alpha,beta,gamma,delta",
            src.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "sbcast failed: {:?}\n{stderr}",
        out.status
    );
    assert!(stderr.contains("wave=0"), "{stderr}");
    assert!(stderr.contains("wave=1"), "{stderr}");
    assert!(stderr.contains("wave=2"), "{stderr}");
    assert!(stderr.contains("waves=2"), "{stderr}");

    let raw_bytes = parse_stat(&stderr, "raw_bytes");
    let wire_bytes = parse_stat(&stderr, "wire_bytes");
    let lz4_blocks = parse_stat(&stderr, "lz4_blocks");
    assert_eq!(raw_bytes, 4 * (1_u64 << 20));
    assert!(lz4_blocks > 0, "{stderr}");
    assert!(
        raw_bytes as f64 / wire_bytes as f64 > 2.5,
        "expected > 2.5x wire reduction: raw={raw_bytes} wire={wire_bytes}\n{stderr}"
    );
    assert_eq!(sha256_of(&src), sha256_of(&dest));
    assert_eq!(std::fs::read(&dest).unwrap(), payload);

    // 2. `srun --bcast` with `SLURM_COMPRESS=lz4` sends a compressible executable script.
    let script = site.path("padded.sh");
    let mut script_body = String::from("#!/bin/sh\necho node=$SLURMD_NODENAME ok=1\n");
    for _ in 0..4096 {
        script_body.push_str("# compressible padding line for lz4 broadcast test\n");
    }
    std::fs::write(&script, script_body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bcast_dir = site.path("srun_bcast");
    std::fs::create_dir_all(&bcast_dir).unwrap();
    let bcast_arg = format!("--bcast={}/", bcast_dir.display());
    let srun_out = run_cmd(
        &site,
        "srun",
        &[
            "-N4",
            "--ntasks-per-node=1",
            "--jobid",
            &job_id,
            &bcast_arg,
            script.to_str().unwrap(),
        ],
        &[("SLURM_COMPRESS", "lz4")],
    );
    let srun_stdout = String::from_utf8_lossy(&srun_out.stdout);
    assert!(
        srun_out.status.success(),
        "srun --bcast failed: {:?}\nstdout={srun_stdout}\nstderr={}",
        srun_out.status,
        String::from_utf8_lossy(&srun_out.stderr)
    );
    for node in ["alpha", "beta", "gamma", "delta"] {
        assert!(
            srun_stdout.contains(&format!("node={node} ok=1")),
            "{srun_stdout}"
        );
    }

    // 3. `BcastExclude` honors excluded library directories via `--send-libs`.
    let custom_dir = site.path("custom_libs");
    std::fs::create_dir_all(&custom_dir).unwrap();
    let lib_src = custom_dir.join("custom.c");
    let lib_so = custom_dir.join("libcustom.so");
    std::fs::write(&lib_src, "int custom_val(void) { return 42; }\n").unwrap();
    let gcc_lib = Command::new("/usr/bin/gcc")
        .args(["-shared", "-fPIC"])
        .arg(&lib_src)
        .arg("-o")
        .arg(&lib_so)
        .output()
        .unwrap();
    assert!(gcc_lib.status.success());

    let app_src = site.path("app.c");
    let app_bin = site.path("app");
    std::fs::write(
        &app_src,
        "int custom_val(void); int main(void) { return custom_val() == 42 ? 0 : 1; }\n",
    )
    .unwrap();
    let gcc_app = Command::new("/usr/bin/gcc")
        .arg(&app_src)
        .arg("-o")
        .arg(&app_bin)
        .arg(format!("-L{}", custom_dir.display()))
        .arg("-lcustom")
        .arg(format!("-Wl,-rpath,{}", custom_dir.display()))
        .output()
        .unwrap();
    assert!(gcc_app.status.success());

    let excl_dest = site.path("app_excl");
    let excl_arg = format!(
        "--exclude={},/lib,/usr/lib,/lib64,/usr/lib64",
        custom_dir.display()
    );
    let excl_out = site.run(
        "sbcast",
        &[
            "-f",
            "--send-libs",
            &excl_arg,
            "-j",
            &job_id,
            "-w",
            "alpha",
            app_bin.to_str().unwrap(),
            excl_dest.to_str().unwrap(),
        ],
    );
    assert!(excl_out.status.success());
    assert!(!site.path("app_excl_libs/libcustom.so").exists());

    let incl_dest = site.path("app_incl");
    let incl_out = site.run(
        "sbcast",
        &[
            "-f",
            "--send-libs",
            "--exclude=/lib,/usr/lib,/lib64,/usr/lib64",
            "-j",
            &job_id,
            "-w",
            "alpha",
            app_bin.to_str().unwrap(),
            incl_dest.to_str().unwrap(),
        ],
    );
    assert!(incl_out.status.success());
    let shipped_lib = site.path("app_incl_libs/libcustom.so");
    assert!(shipped_lib.is_file());
    assert_eq!(sha256_of(&lib_so), sha256_of(&shipped_lib));

    // 4. Malformed `ToStep::StdinLz4` frames are cleanly refused with no file created.
    let corrupt_path = site.path("corrupt.bin");
    let spec = FileSpec {
        job: JobId(job_num),
        path: corrupt_path.display().to_string(),
        mode: 0o600,
        size: 1024,
        times: None,
        force: true,
        make_dir: false,
        remove: false,
    };
    let mut conn = Conn::connect(&site.path("alpha/run/node.sock")).unwrap();
    conn.send(&Knock::File(Box::new(spec))).unwrap();
    conn.send(&ToStep::StdinLz4 {
        raw_len: 1024,
        data: vec![0xFF; 16],
    })
    .unwrap();
    match conn.recv::<FromStep>() {
        Ok(Some(FromStep::Refused(why))) => assert!(why.contains("LZ4"), "{why}"),
        other => panic!("expected Refused for corrupt LZ4 block, got {other:?}"),
    }
    assert!(!corrupt_path.exists());

    let bomb_path = site.path("bomb.bin");
    let bomb_spec = FileSpec {
        job: JobId(job_num),
        path: bomb_path.display().to_string(),
        mode: 0o600,
        size: 64,
        times: None,
        force: true,
        make_dir: false,
        remove: false,
    };
    let mut conn2 = Conn::connect(&site.path("alpha/run/node.sock")).unwrap();
    conn2.send(&Knock::File(Box::new(bomb_spec))).unwrap();
    conn2
        .send(&ToStep::StdinLz4 {
            raw_len: 5 << 20,
            data: Vec::new(),
        })
        .unwrap();
    match conn2.recv::<FromStep>() {
        Ok(Some(FromStep::Refused(why))) => assert!(why.contains("limit"), "{why}"),
        other => panic!("expected Refused for oversize LZ4 block, got {other:?}"),
    }
    assert!(!bomb_path.exists());
}
