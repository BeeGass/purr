//! `purr init`: starter `slurm.conf` and `purr.conf` generator for single hosts, multi-node
//! HA clusters, and submit-only laptop/macOS clients.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::say;

/// Help text for `purr init`.
pub(crate) const HELP: &str = "\
usage: purr init [OPTION]...

Prints starter configuration files (or writes them into DIR with --write=DIR)
for a single machine, a multi-node / HA cluster, or a laptop/macOS client.

Options:
  --mode=MODE         single (default on Linux), cluster, or client (default on macOS)
  --cluster=NAME      ClusterName (default: local or lab)
  --controller=HOST   primary controller host[:port] (default: local hostname or ctl1)
  --backup=HOST       optional HA standby controller host for --mode=cluster
  --nodes=HOSTLIST    compute NodeName list for --mode=cluster (default: node[1-4])
  --partition=NAME    default PartitionName (default: main)
  --write=DIR         write generated slurm.conf / purr.conf into DIR
  --force             overwrite existing files when used with --write=DIR
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Single,
    Cluster,
    Client,
}

impl Mode {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "single" => Ok(Self::Single),
            "cluster" => Ok(Self::Cluster),
            "client" => Ok(Self::Client),
            other => Err(format!(
                "unknown --mode \"{other}\" (expected single, cluster or client)"
            )),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Cluster => "cluster",
            Self::Client => "client",
        }
    }
}

struct Options {
    mode: Mode,
    cluster: Option<String>,
    controller: Option<String>,
    backup: Option<String>,
    nodes: Option<String>,
    partition: String,
    write_dir: Option<PathBuf>,
    force: bool,
}

fn default_hostname() -> String {
    let raw = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    if raw.is_empty() {
        "localhost".to_owned()
    } else {
        raw
    }
}

#[cfg(target_os = "linux")]
fn local_node_line(host: &str) -> (String, Option<String>) {
    let hw = purr_node::hardware::detect();
    let gpus = purr_node::hardware::gpus();
    let cpus =
        u32::from(hw.sockets) * u32::from(hw.cores_per_socket) * u32::from(hw.threads_per_core);
    let gres = if gpus.is_empty() {
        String::new()
    } else {
        format!(" Gres=gpu:{}", gpus.len())
    };
    let node_line = format!(
        "NodeName={host} NodeAddr=127.0.0.1 CPUs={cpus} Boards=1 SocketsPerBoard={} \
         CoresPerSocket={} ThreadsPerCore={} RealMemory={}{gres}",
        hw.sockets, hw.cores_per_socket, hw.threads_per_core, hw.mem_mb
    );
    let gres_conf = (!gpus.is_empty()).then(|| {
        let mut lines = String::new();
        for (idx, dev) in gpus.iter().enumerate() {
            let _ = writeln!(lines, "Name=gpu File={} Index={idx}", dev.display());
        }
        lines
    });
    (node_line, gres_conf)
}

#[cfg(not(target_os = "linux"))]
fn local_node_line(host: &str) -> (String, Option<String>) {
    (
        format!("NodeName={host} NodeAddr=127.0.0.1 CPUs=8 RealMemory=16384"),
        None,
    )
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let default_mode = if cfg!(target_os = "macos") {
        Mode::Client
    } else {
        Mode::Single
    };
    let mut opts = Options {
        mode: default_mode,
        cluster: None,
        controller: None,
        backup: None,
        nodes: None,
        partition: "main".to_owned(),
        write_dir: None,
        force: false,
    };
    let mut idx = 0;
    let take_val = |flag: &str, idx: &mut usize| -> Result<String, String> {
        *idx += 1;
        args.get(*idx)
            .cloned()
            .ok_or_else(|| format!("{flag} requires a value"))
    };
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--force" {
            opts.force = true;
        } else if arg == "--mode" {
            opts.mode = Mode::parse(&take_val("--mode", &mut idx)?)?;
        } else if let Some(v) = arg.strip_prefix("--mode=") {
            opts.mode = Mode::parse(v)?;
        } else if arg == "--cluster" {
            opts.cluster = Some(take_val("--cluster", &mut idx)?);
        } else if let Some(v) = arg.strip_prefix("--cluster=") {
            opts.cluster = Some(v.to_owned());
        } else if arg == "--controller" {
            opts.controller = Some(take_val("--controller", &mut idx)?);
        } else if let Some(v) = arg.strip_prefix("--controller=") {
            opts.controller = Some(v.to_owned());
        } else if arg == "--backup" {
            opts.backup = Some(take_val("--backup", &mut idx)?);
        } else if let Some(v) = arg.strip_prefix("--backup=") {
            opts.backup = Some(v.to_owned());
        } else if arg == "--nodes" {
            opts.nodes = Some(take_val("--nodes", &mut idx)?);
        } else if let Some(v) = arg.strip_prefix("--nodes=") {
            opts.nodes = Some(v.to_owned());
        } else if arg == "--partition" {
            opts.partition = take_val("--partition", &mut idx)?;
        } else if let Some(v) = arg.strip_prefix("--partition=") {
            v.clone_into(&mut opts.partition);
        } else if arg == "--write" {
            opts.write_dir = Some(PathBuf::from(take_val("--write", &mut idx)?));
        } else if let Some(v) = arg.strip_prefix("--write=") {
            opts.write_dir = Some(PathBuf::from(v));
        } else {
            return Err(format!("unknown option \"{arg}\" (try `purr init --help`)"));
        }
        idx += 1;
    }
    Ok(opts)
}

struct GeneratedFile {
    name: &'static str,
    contents: String,
}

fn generate(opts: &Options) -> (Vec<GeneratedFile>, String) {
    match opts.mode {
        Mode::Single => {
            let host = opts.controller.clone().unwrap_or_else(default_hostname);
            let cluster = opts.cluster.clone().unwrap_or_else(|| "local".to_owned());
            let (node_line, gres_conf) = local_node_line(&host);
            let has_gpus = gres_conf.is_some();
            let gres_header = if has_gpus { "GresTypes=gpu\n" } else { "" };
            let slurm_conf = format!(
                "# Single-machine purr configuration (compatible with slurm.conf)\n\
                 ClusterName={cluster}\n\
                 SlurmctldHost={host}\n\
                 SelectType=select/cons_tres\n\
                 SelectTypeParameters=CR_Core_Memory\n\
                 ReturnToService=2\n\
                 {gres_header}\
                 {node_line}\n\
                 PartitionName={} Nodes=ALL Default=YES MaxTime=INFINITE State=UP\n",
                opts.partition
            );
            let mut files = vec![GeneratedFile {
                name: "slurm.conf",
                contents: slurm_conf,
            }];
            if let Some(gres_body) = gres_conf {
                files.push(GeneratedFile {
                    name: "gres.conf",
                    contents: gres_body,
                });
            }
            let next = "Next steps:\n  sudo purr links /usr/local/bin\n  sudo systemctl enable --now purr\n  purr doctor\n".to_owned();
            (files, next)
        }
        Mode::Cluster => {
            let cluster = opts.cluster.clone().unwrap_or_else(|| "cluster".to_owned());
            let ctl = opts.controller.clone().unwrap_or_else(|| "ctl1".to_owned());
            let nodes = opts.nodes.clone().unwrap_or_else(|| "node[1-4]".to_owned());
            let backup_line = opts
                .backup
                .as_ref()
                .map_or_else(String::new, |b| format!("SlurmctldHost={b}\n"));
            let slurm_conf = format!(
                "# Multi-node purr cluster configuration\n\
                 ClusterName={cluster}\n\
                 SlurmctldHost={ctl}\n\
                 {backup_line}\
                 SlurmctldPort=6817\n\
                 SlurmdPort=6818\n\
                 SelectType=select/cons_tres\n\
                 SelectTypeParameters=CR_Core_Memory\n\
                 ReturnToService=2\n\
                 # Replace CPUs/RealMemory with `purr hardware -C` from each compute node:\n\
                 NodeName={nodes} CPUs=32 RealMemory=65536\n\
                 PartitionName={} Nodes={nodes} Default=YES MaxTime=INFINITE State=UP\n",
                opts.partition
            );
            let purr_conf = "# Shared 32-byte Noise transport key (mode 0600 on every host)\n\
                 KeyFile=/etc/purr/cluster.key\n"
                .to_owned();
            let next = "Next steps:\n  1. sudo purr keygen /etc/purr/cluster.key && copy (mode 0600) to all hosts\n  2. Place slurm.conf and purr.conf in /etc/slurm/ on every host\n  3. Enable `purr-ctld` on controller(s), `purr-node` on compute nodes, `purr-login` on login hosts\n".to_owned();
            (
                vec![
                    GeneratedFile {
                        name: "slurm.conf",
                        contents: slurm_conf,
                    },
                    GeneratedFile {
                        name: "purr.conf",
                        contents: purr_conf,
                    },
                ],
                next,
            )
        }
        Mode::Client => {
            let cluster = opts.cluster.clone().unwrap_or_else(|| "lab".to_owned());
            let raw_ctl = opts
                .controller
                .clone()
                .unwrap_or_else(|| "lab-ctl.example.org:6817".to_owned());
            let ctl = if raw_ctl.contains(':') {
                raw_ctl
            } else {
                format!("{raw_ctl}:6817")
            };
            let purr_conf = format!(
                "# Laptop / macOS submit-only client configuration (~/.config/purr/purr.conf)\n\
                 PeerCluster={cluster} Controller={ctl} KeyFile={cluster}.key\n"
            );
            let next = format!(
                "Next steps:\n  1. purr keygen ~/.config/purr/{cluster}.key\n  2. Register `PeerCluster=laptop KeyFile=/etc/purr/peers/laptop.key` on the cluster controller\n  3. Start `purr login` (or `brew services start beegass/purr/purr` on macOS)\n"
            );
            (
                vec![GeneratedFile {
                    name: "purr.conf",
                    contents: purr_conf,
                }],
                next,
            )
        }
    }
}

fn write_files(dir: &Path, files: &[GeneratedFile], force: bool) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !force {
        for f in files {
            let dest = dir.join(f.name);
            if dest.exists() {
                return Err(format!(
                    "{} already exists (pass --force to overwrite)",
                    dest.display()
                ));
            }
        }
    }
    let mut written = Vec::new();
    for f in files {
        let dest = dir.join(f.name);
        std::fs::write(&dest, &f.contents).map_err(|e| format!("{}: {e}", dest.display()))?;
        written.push(dest);
    }
    Ok(written)
}

/// Runs `purr init`.
pub(crate) fn run(args: &[String]) -> Result<(), String> {
    let opts = parse_options(args)?;
    let (files, next_steps) = generate(&opts);
    let written = match &opts.write_dir {
        Some(dir) => write_files(dir, &files, opts.force)?,
        None => Vec::new(),
    };

    if purr_cli::agent::structured::enabled() {
        say(&purr_cli::json::Json::compact(|j| {
            j.str("mode", opts.mode.as_str());
            j.strs(
                "written",
                written.iter().map(|p| p.to_string_lossy().into_owned()),
            );
            j.arr("files", |arr| {
                for f in &files {
                    arr.obj("", |o| {
                        o.str("name", f.name);
                        o.str("contents", &f.contents);
                    });
                }
            });
        }));
        return Ok(());
    }

    let mut out = String::new();
    if written.is_empty() {
        for (idx, f) in files.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            let _ = writeln!(out, "# --- {} ---", f.name);
            out.push_str(&f.contents);
        }
        out.push('\n');
        out.push_str(&next_steps);
    } else {
        for path in &written {
            let _ = writeln!(out, "wrote {}", path.display());
        }
        out.push('\n');
        out.push_str(&next_steps);
    }
    say(&out);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_and_writes_single_cluster_and_client_configs_safely() {
        let dir = tempfile::tempdir().unwrap();
        let cluster_args = vec![
            "--mode=cluster".to_owned(),
            "--cluster=prod".to_owned(),
            "--controller=ctl-a".to_owned(),
            "--backup=ctl-b".to_owned(),
            "--nodes=gpu[01-08]".to_owned(),
            format!("--write={}", dir.path().display()),
        ];
        let opts = parse_options(&cluster_args).unwrap();
        let (files, _) = generate(&opts);
        assert_eq!(files.len(), 2);
        assert!(files[0].contents.contains("ClusterName=prod"));
        assert!(files[0].contents.contains("SlurmctldHost=ctl-a"));
        assert!(files[0].contents.contains("SlurmctldHost=ctl-b"));
        assert!(files[0].contents.contains("NodeName=gpu[01-08]"));

        let written = write_files(dir.path(), &files, false).unwrap();
        assert_eq!(written.len(), 2);
        // Refuses overwrite without --force.
        assert!(write_files(dir.path(), &files, false).is_err());
        assert!(write_files(dir.path(), &files, true).is_ok());

        let client_opts = parse_options(&[
            "--mode=client".to_owned(),
            "--cluster=west".to_owned(),
            "--controller=west.example.org".to_owned(),
        ])
        .unwrap();
        let (cfiles, _) = generate(&client_opts);
        assert_eq!(cfiles.len(), 1);
        assert!(
            cfiles[0]
                .contents
                .contains("PeerCluster=west Controller=west.example.org:6817 KeyFile=west.key")
        );
    }
}
