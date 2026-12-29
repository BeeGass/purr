//! The subcommands an administrator uses now and then.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use purr_net::tunnel::Key;

use crate::{daemons, say};
#[cfg(target_os = "linux")]
use purr_node as node;

/// The names a command can be called by.
const LINKS: &[&str] = &[
    "purr",
    "sacct",
    "sacctmgr",
    "salloc",
    "sattach",
    "sbatch",
    "sbcast",
    "scancel",
    "scontrol",
    "scrontab",
    "sdebug",
    "sdiag",
    "sinfo",
    // For `slurmd -C` and `-G`, which say what a machine that runs jobs has.
    #[cfg(target_os = "linux")]
    "slurmd",
    #[cfg(target_os = "linux")]
    "slurmrestd",
    "sprio",
    "squeue",
    "sreport",
    "sshare",
    "srun",
    "sstat",
    "strigger",
];

/// Creates links to this binary in `dir`, one for each command. Files that are not links are
/// left alone and are an error: they may be another installation's commands.
pub(crate) fn link(dir: &Path) -> io::Result<()> {
    let target = std::env::current_exe()?;
    let own = std::fs::metadata(&target)?;
    std::fs::create_dir_all(dir)?;
    for name in LINKS {
        let link = dir.join(name);
        match std::fs::symlink_metadata(&link) {
            // The binary itself, where it was installed.
            Ok(meta) if (meta.dev(), meta.ino()) == (own.dev(), own.ino()) => continue,
            Ok(meta) if meta.is_symlink() => std::fs::remove_file(&link)?,
            Ok(_) => {
                let why = format!("{} exists and is not a link", link.display());
                return Err(io::Error::other(why));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        std::os::unix::fs::symlink(&target, &link)?;
    }
    Ok(())
}

pub(crate) const LINKS_HELP: &str = "\
usage: purr links DIR
Creates links to this binary in DIR for purr, sdebug and the Slurm commands.
Put DIR first in PATH to use them. Existing links are replaced. Other files stay in place.
";

pub(crate) fn links(args: &[String]) -> Result<(), String> {
    let [dir] = args else {
        return Err("usage: purr links DIR".into());
    };
    if dir.starts_with('-') {
        return Err(format!("unknown option {dir}"));
    }
    link(Path::new(dir)).map_err(|e| format!("{dir}: {e}"))
}

pub(crate) const CHECK_HELP: &str = "\
usage: purr check [--config FILE]
Reads a unified .toml document, slurm.conf and its companions, or a purr.conf that
stands alone. Reports unsupported settings. Without FILE it takes that of $SLURM_CONF, or
/etc/slurm/slurm.conf, and on a Mac also the purr.conf that `purr login` would take. Ends with 1
if one of them was to keep jobs or the machine from harm.
";

/// Says what of the configuration is not honoured. Fails if jobs could do, or the machine be
/// exposed to, something the configuration was meant to prevent.
pub(crate) fn check(args: &[String]) -> i32 {
    let path = match args {
        // A Mac has no cluster of its own that would do instead.
        [] if cfg!(target_os = "macos") => purr_conf::find_for_login(),
        [] => purr_conf::find(),
        [option, path] if option == "--config" => Some(path.into()),
        [path] => Some(path.strip_prefix("--config=").unwrap_or(path).into()),
        _ => {
            eprintln!("usage: purr check [--config FILE]");
            return 1;
        }
    };
    let mut loaded = match daemons::load(path.as_deref()) {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!("purr: error: {e}");
            return 1;
        }
    };
    let mut text = String::new();
    crate::plugin::check(&mut loaded, &mut text);
    for notice in &loaded.notices {
        let weight = if notice.severe { "severe" } else { "note" };
        let _ = writeln!(text, "{weight}: {notice}");
    }
    let severe = loaded.notices.iter().filter(|n| n.severe).count();
    let cluster = &loaded.cluster;
    let notices = loaded.notices.len();
    if purr_cli::agent::structured::enabled() {
        say(&purr_cli::json::Json::compact(|j| {
            j.str("cluster", &cluster.name);
            j.raw("nodes", cluster.nodes.len());
            j.strs("partitions", cluster.partitions.iter().map(|p| &p.name));
            j.raw("severe", severe);
            j.raw("notices", notices);
            j.str("diagnostics", &text);
        }));
        return i32::from(severe > 0);
    }
    if cluster.nodes.is_empty() {
        let peers = loaded.daemon.peers.iter().map(|peer| {
            let controller = peer.controller.as_deref();
            format!("{} ({})", peer.name, controller.unwrap_or("no Controller"))
        });
        let peers = peers.collect::<Vec<_>>().join(", ");
        let _ = writeln!(
            text,
            "no cluster of its own, others to use: {peers}; {notices} notice(s), {severe} severe"
        );
    } else {
        let _ = writeln!(
            text,
            "cluster {}: {} node(s), {} partition(s), {notices} notice(s), {severe} severe",
            cluster.name,
            cluster.nodes.len(),
            cluster.partitions.len(),
        );
    }
    say(&text);
    i32::from(severe > 0)
}

/// Writes a new cluster key that only its owner can read. An existing file is never
/// overwritten: every host of the cluster has a copy of it.
pub(crate) const KEYGEN_HELP: &str = "\
usage: purr keygen FILE
Writes a new key into FILE, and makes the directory if there is none. The hosts of a cluster share
one (KeyFile in purr.conf), and so do two clusters that may use each other (PeerCluster).
Whoever has the key of a cluster can act as any user there.
";

pub(crate) fn keygen(args: &[String]) -> Result<(), String> {
    let [file] = args else {
        return Err("usage: purr keygen FILE".into());
    };
    if file.starts_with('-') {
        return Err(format!("unknown option {file}"));
    }
    let key = Key::generate().map_err(|e| e.to_string())?;
    let write = || {
        if let Some(dir) = Path::new(file).parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut options = std::fs::OpenOptions::new();
        let mut f = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(file)?;
        writeln!(f, "{}", key.to_hex())
    };
    write().map_err(|e| format!("{file}: {e}"))
}

#[cfg(target_os = "linux")]
pub(crate) const HARDWARE_HELP: &str = "\
usage: purr hardware [-C | -G]
Prints what this machine is, as a line for slurm.conf, or with -G its GPUs.
";

/// `slurmd -C` prints the node's line for `slurm.conf`, `-G` its GPUs.
#[cfg(target_os = "linux")]
pub(crate) fn hardware(args: &[String]) -> i32 {
    let hw = node::hardware::detect();
    let gpus = node::hardware::gpus();
    let text = match args.first().map(String::as_str) {
        None | Some("-C") => {
            let cpus = u32::from(hw.sockets)
                * u32::from(hw.cores_per_socket)
                * u32::from(hw.threads_per_core);
            let gres = match gpus.len() {
                0 => String::new(),
                n => format!(" Gres=gpu:{n}"),
            };
            format!(
                "NodeName={} CPUs={cpus} Boards=1 SocketsPerBoard={} CoresPerSocket={} \
                 ThreadsPerCore={} RealMemory={}{gres}\n",
                daemons::hostname(),
                hw.sockets,
                hw.cores_per_socket,
                hw.threads_per_core,
                hw.mem_mb
            )
        }
        Some("-G") => {
            let mut lines = String::new();
            for (i, file) in gpus.iter().enumerate() {
                let file = file.display();
                let line = "Gres Name=gpu Type=(null) Count=1";
                let _ = writeln!(lines, "{line} Index={i} File={file}");
            }
            // For gres.conf, where MIG has divided a card.
            lines.push_str(&node::hardware::slice_lines());
            lines
        }
        Some(_) => {
            eprintln!("usage: purr hardware [-C | -G]");
            return 1;
        }
    };
    say(&text);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_made_beside_the_binary_and_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let own = std::env::current_exe().unwrap();
        let leads_here = |name: &str| std::fs::read_link(dir.path().join(name)).unwrap() == own;
        for _ in 0..2 {
            link(dir.path()).unwrap();
            assert!(LINKS.iter().all(|name| leads_here(name)));
        }
        // Where the binary was installed it stays what it is.
        let installed = dir.path().join("purr");
        std::fs::remove_file(&installed).unwrap();
        if std::fs::hard_link(&own, &installed).is_ok() {
            link(dir.path()).unwrap();
            assert!(!std::fs::symlink_metadata(&installed).unwrap().is_symlink());
        }
        // Commands of another installation are left alone.
        let foreign = dir.path().join("squeue");
        std::fs::remove_file(&foreign).unwrap();
        std::fs::write(&foreign, "another one").unwrap();
        assert!(link(dir.path()).is_err());
        assert_eq!(std::fs::read(&foreign).unwrap(), b"another one");
    }
}
