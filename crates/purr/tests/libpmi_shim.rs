//! End-to-end verification of the clean-room `libpmi.so` and `libpmi2.so` C ABI shim
//! against a real multi-node `purr` cluster (`srun -n 4` and `srun -n 4 --mpi=pmi2`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(target_os = "linux")]

mod common;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{PURR, Site, free_port, until};

const PMI1_SRC: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int PMI_Init(int *spawned);
int PMI_Initialized(int *initialized);
int PMI_Finalize(void);
int PMI_Get_size(int *size);
int PMI_Get_rank(int *rank);
int PMI_Get_universe_size(int *size);
int PMI_Get_appnum(int *appnum);
int PMI_Barrier(void);
int PMI_KVS_Get_my_name(char *kvsname, int length);
int PMI_KVS_Get_name_length_max(int *length);
int PMI_KVS_Get_key_length_max(int *length);
int PMI_KVS_Get_value_length_max(int *length);
int PMI_KVS_Put(const char *kvsname, const char *key, const char *value);
int PMI_KVS_Commit(const char *kvsname);
int PMI_KVS_Get(const char *kvsname, const char *key, char *value, int length);

int main(void) {
    int spawned = -1, init = 0, size = 0, rank = -1, univ = 0, appnum = 0;
    int name_max = 0, key_max = 0, val_max = 0;
    char kvs[256];
    char key[64];
    char val[128];
    char out[256];

    if (PMI_Init(&spawned) != 0) return 10;
    if (PMI_Initialized(&init) != 0 || init != 1) return 11;
    if (PMI_Get_size(&size) != 0 || size <= 0) return 12;
    if (PMI_Get_rank(&rank) != 0 || rank < 0 || rank >= size) return 13;
    if (PMI_Get_universe_size(&univ) != 0 || univ != size) return 14;
    if (PMI_Get_appnum(&appnum) != 0) return 15;
    if (PMI_KVS_Get_name_length_max(&name_max) != 0 || name_max <= 0) return 16;
    if (PMI_KVS_Get_key_length_max(&key_max) != 0 || key_max <= 0) return 17;
    if (PMI_KVS_Get_value_length_max(&val_max) != 0 || val_max <= 0) return 18;
    if (PMI_KVS_Get_my_name(kvs, (int)sizeof(kvs)) != 0) return 19;

    snprintf(key, sizeof(key), "pmi1_r%d", rank);
    snprintf(val, sizeof(val), "hello from rank %d", rank);
    if (PMI_KVS_Put(kvs, key, val) != 0) return 20;
    if (PMI_KVS_Commit(kvs) != 0) return 21;
    if (PMI_Barrier() != 0) return 22;

    for (int p = 0; p < size; p++) {
        char expect[128];
        snprintf(key, sizeof(key), "pmi1_r%d", p);
        snprintf(expect, sizeof(expect), "hello from rank %d", p);
        memset(out, 0, sizeof(out));
        if (PMI_KVS_Get(kvs, key, out, (int)sizeof(out)) != 0) return 23;
        if (strcmp(out, expect) != 0) {
            fprintf(stderr, "rank %d mismatch for %s: got '%s' want '%s'\n", rank, key, out, expect);
            return 24;
        }
    }

    if (PMI_Barrier() != 0) return 25;
    if (PMI_Finalize() != 0) return 26;
    printf("pmi1 rank=%d size=%d ok=1\n", rank, size);
    return 0;
}
"#;

const PMI2_SRC: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int PMI2_Init(int *spawned, int *size, int *rank, int *appnum);
int PMI2_Initialized(void);
int PMI2_Finalize(void);
int PMI2_Job_GetId(char *jobid, int jobid_size);
int PMI2_Job_GetRank(int *rank);
int PMI2_Info_GetSize(int *size);
int PMI2_Info_GetJobAttr(const char *name, char *value, int valuelen, int *found);
int PMI2_Info_PutNodeAttr(const char *name, const char *value);
int PMI2_Info_GetNodeAttr(const char *name, char *value, int valuelen, int *found, int waitfor);
int PMI2_KVS_Put(const char *name, const char *value);
int PMI2_KVS_Fence(void);
int PMI2_KVS_Get(const char *jobid, int src_pmi_id, const char *name, char *value, int valuelen, int *vallen);

int main(void) {
    int spawned = -1, size = 0, rank = -1, appnum = 0;
    int qrank = -1, qsize = 0, found = 0, vallen = 0;
    char jobid[128];
    char mapping[256];
    char key[64];
    char val[128];
    char out[256];

    if (PMI2_Initialized() != 0) return 10;
    if (PMI2_Init(&spawned, &size, &rank, &appnum) != 0) return 11;
    if (PMI2_Initialized() != 1) return 12;
    if (PMI2_Job_GetId(jobid, (int)sizeof(jobid)) != 0 || jobid[0] == '\0') return 13;
    if (PMI2_Job_GetRank(&qrank) != 0 || qrank != rank) return 14;
    if (PMI2_Info_GetSize(&qsize) != 0 || qsize != size) return 15;
    if (PMI2_Info_GetJobAttr("PMI_process_mapping", mapping, (int)sizeof(mapping), &found) != 0) return 16;
    if (!found || strncmp(mapping, "(vector,", 8) != 0) return 17;

    if (size >= 4) {
        if ((rank % 2) == 0) {
            char nval[64];
            snprintf(nval, sizeof(nval), "node_leader_%d", rank);
            if (PMI2_Info_PutNodeAttr("node_tag", nval) != 0) return 18;
        } else {
            char expect[64];
            snprintf(expect, sizeof(expect), "node_leader_%d", rank - 1);
            memset(out, 0, sizeof(out));
            if (PMI2_Info_GetNodeAttr("node_tag", out, (int)sizeof(out), &found, 1) != 0) return 19;
            if (!found || strcmp(out, expect) != 0) return 20;
        }
    }

    snprintf(key, sizeof(key), "pmi2_r%d", rank);
    snprintf(val, sizeof(val), "val;from;rank=%d", rank);
    if (PMI2_KVS_Put(key, val) != 0) return 21;
    if (PMI2_KVS_Fence() != 0) return 22;

    for (int p = 0; p < size; p++) {
        char expect[128];
        snprintf(key, sizeof(key), "pmi2_r%d", p);
        snprintf(expect, sizeof(expect), "val;from;rank=%d", p);
        memset(out, 0, sizeof(out));
        vallen = -1;
        if (PMI2_KVS_Get(NULL, -1, key, out, (int)sizeof(out), &vallen) != 0) return 23;
        if (strcmp(out, expect) != 0 || vallen != (int)strlen(expect)) {
            fprintf(stderr, "rank %d mismatch for %s: got '%s' (%d)\n", rank, key, out, vallen);
            return 24;
        }
    }

    if (PMI2_KVS_Fence() != 0) return 25;
    if (PMI2_Finalize() != 0) return 26;
    if (PMI2_Initialized() != 0) return 27;

    const char *ld = getenv("LD_LIBRARY_PATH");
    printf("pmi2 rank=%d size=%d ok=1 ld=%s\n", rank, size, ld ? ld : "");
    return 0;
}
"#;

fn build_shim_dir(base: &Path) -> PathBuf {
    let cargo_target = base.join("pmi-target");
    let shim_dir = base.join("pmi-lib");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packaging/pmi/Cargo.toml");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args(["build", "--offline", "--lib", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&cargo_target)
        .output()
        .expect("build packaging/pmi");
    assert!(
        out.status.success(),
        "packaging/pmi build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let built = cargo_target.join("debug/libpurr_pmi.so");
    assert!(built.is_file(), "missing {}", built.display());
    for name in ["libpmi.so", "libpmi.so.0", "libpmi2.so", "libpmi2.so.0"] {
        symlink(&built, shim_dir.join(name)).unwrap();
    }
    shim_dir
}

fn compile_c(src_path: &Path, bin_path: &Path, shim_dir: &Path, lib: &str, rpath: bool) {
    let mut cmd = Command::new("/usr/bin/gcc");
    cmd.args(["-Wall", "-Wextra", "-Werror", "-O2"])
        .arg(src_path)
        .arg("-o")
        .arg(bin_path)
        .arg(format!("-L{}", shim_dir.display()))
        .arg(format!("-l{lib}"));
    if rpath {
        cmd.arg(format!("-Wl,-rpath,{}", shim_dir.display()));
    }
    let out = cmd.output().expect("run gcc");
    assert!(
        out.status.success(),
        "gcc failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_srun(site: &Site, args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
    let link = site.path("a/run/bin/srun");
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
        .env("SLURM_CONF", site.conf())
        .current_dir(site.dir.path());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    if program == Path::new(PURR) {
        cmd.arg("srun");
    }
    let child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Site::finished(child, "srun")
}

#[test]
fn libpmi_and_libpmi2_shims_work_end_to_end_across_four_tasks() {
    let (ctl, p1, p2) = (free_port(), free_port(), free_port());
    let nodes = format!(
        "NodeName=alpha NodeAddr=127.0.0.1 Port={p1} CPUs=4 RealMemory=2000\n\
         NodeName=beta NodeAddr=127.0.0.1 Port={p2} CPUs=4 RealMemory=2000"
    );
    let extra = format!("SlurmctldHost=ctl(127.0.0.1)\nSlurmctldPort={ctl}\nMpiDefault=pmi2");
    let mut site = Site::new(&nodes, &extra);
    let key = site.path("key").display().to_string();
    Site::binary(&["keygen", &key]);
    std::fs::write(site.path("purr.conf"), format!("KeyFile={key}\n")).unwrap();

    let shim_dir = build_shim_dir(site.dir.path());
    let pmi1_src = site.path("pmi1_probe.c");
    let pmi2_src = site.path("pmi2_probe.c");
    let pmi1_bin = site.path("pmi1_probe");
    let pmi2_bin = site.path("pmi2_probe");
    let pmi2_ldpath_bin = site.path("pmi2_ldpath_probe");
    std::fs::write(&pmi1_src, PMI1_SRC).unwrap();
    std::fs::write(&pmi2_src, PMI2_SRC).unwrap();
    compile_c(&pmi1_src, &pmi1_bin, &shim_dir, "pmi", true);
    compile_c(&pmi2_src, &pmi2_bin, &shim_dir, "pmi2", true);
    compile_c(&pmi2_src, &pmi2_ldpath_bin, &shim_dir, "pmi2", false);

    // Singleton fallback directly outside srun (PMI_FD unset).
    for (bin, prefix) in [(&pmi1_bin, "pmi1"), (&pmi2_bin, "pmi2")] {
        let out = Command::new(bin).env_remove("PMI_FD").output().unwrap();
        assert!(
            out.status.success(),
            "{prefix} singleton failed: {:?} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&format!("{prefix} rank=0 size=1 ok=1")),
            "{stdout}"
        );
    }

    site.start("ctld", "a", &["--name", "ctl"]);
    site.start("noded", "alpha", &["--name", "alpha"]);
    site.start("noded", "beta", &["--name", "beta"]);
    until("both nodes are idle", || {
        let out = site.run("sinfo", &["-h", "-N", "-o", "%N %T"]);
        let text = String::from_utf8_lossy(&out.stdout);
        (text.contains("alpha idle") && text.contains("beta idle")).then_some(())
    });

    // 4-task multi-node PMI-1 run (`MpiDefault=pmi2` provides PMI_FD sockets).
    let pmi1_out = run_srun(
        &site,
        &[
            "-N2",
            "-n4",
            "--ntasks-per-node=2",
            pmi1_bin.to_str().unwrap(),
        ],
        &[],
    );
    let pmi1_stdout = String::from_utf8_lossy(&pmi1_out.stdout);
    assert!(
        pmi1_out.status.success(),
        "pmi1 srun failed: {:?}\nstdout={pmi1_stdout}\nstderr={}",
        pmi1_out.status,
        String::from_utf8_lossy(&pmi1_out.stderr)
    );
    for rank in 0..4 {
        assert!(
            pmi1_stdout.contains(&format!("pmi1 rank={rank} size=4 ok=1")),
            "{pmi1_stdout}"
        );
    }

    // 4-task multi-node PMI-2 run with `--mpi=pmi2`.
    let pmi2_out = run_srun(
        &site,
        &[
            "-N2",
            "-n4",
            "--ntasks-per-node=2",
            "--mpi=pmi2",
            pmi2_bin.to_str().unwrap(),
        ],
        &[],
    );
    let pmi2_stdout = String::from_utf8_lossy(&pmi2_out.stdout);
    assert!(
        pmi2_out.status.success(),
        "pmi2 srun failed: {:?}\nstdout={pmi2_stdout}\nstderr={}",
        pmi2_out.status,
        String::from_utf8_lossy(&pmi2_out.stderr)
    );
    for rank in 0..4 {
        assert!(
            pmi2_stdout.contains(&format!("pmi2 rank={rank} size=4 ok=1")),
            "{pmi2_stdout}"
        );
    }

    // Verify `PURR_PMI_LIB_DIR` prepends to `LD_LIBRARY_PATH` without clobbering user entries.
    let shim_str = shim_dir.to_str().unwrap();
    let user_ld = "/nonexistent/user/keepme";
    let ld_out = run_srun(
        &site,
        &[
            "-N2",
            "-n4",
            "--ntasks-per-node=2",
            "--mpi=pmi2",
            pmi2_ldpath_bin.to_str().unwrap(),
        ],
        &[("PURR_PMI_LIB_DIR", shim_str), ("LD_LIBRARY_PATH", user_ld)],
    );
    let ld_stdout = String::from_utf8_lossy(&ld_out.stdout);
    assert!(
        ld_out.status.success(),
        "pmi2 ld_library_path srun failed: {:?}\nstdout={ld_stdout}\nstderr={}",
        ld_out.status,
        String::from_utf8_lossy(&ld_out.stderr)
    );
    let want_ld = format!("ld={shim_str}:{user_ld}");
    for rank in 0..4 {
        assert!(
            ld_stdout.contains(&format!("pmi2 rank={rank} size=4 ok=1 {want_ld}")),
            "{ld_stdout}"
        );
    }
}
